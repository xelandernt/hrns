"""Subagents: local delegation and disk-defined roles with a host-facing catalog.

The agent side is ``pydantic_ai_harness.sub_agents.SubAgents``. This module adds what
the local ``hrns`` runtime and ACP adapter need on top of it:

* **Project + user discovery.** Convention folders (``.agents/agents``, ``.claude/agents``,
  ``.codex/agents``) are scanned under the session working directory first, then under ``~``,
  with explicit ``[subagents] paths`` winning ahead of both.
* **Host-facing catalog.** :meth:`SubAgents.metadata` returns every available delegate
  (``self``, explicit programmatic delegates, and discovered disk definitions) outside a
  run, so an ACP adapter can advertise them on ``session/new`` and ``session/load`` for
  ``#agent`` completion and ``/subagents`` browsing.
* **Standard tool resolution.** Disk definitions naming ``tools`` / ``allowed-tools``
  (e.g. ``Read``, ``Grep``, ``Glob``, ``Edit``, ``Write``, ``Bash`` or harness tool names
  such as ``read_file``, ``list_files``, ``grep``, ``edit_file``, ``write_file``, ``shell``,
  ``apply_changes``) receive the matching local coding tools; definitions omitting ``tools``
  get the standard coding toolset.
* **Deferred approval & streaming bridge.** Every disk delegate accepts
  ``DeferredToolRequests`` and inherits the approval policy (when enabled), and a per-run
  event stream handler can be bound with :func:`bind_subagent_event_handler` so the ACP
  adapter streams child progress into standard ACP tool-call updates.
"""

from __future__ import annotations

import logging
import os
import tomllib
from collections.abc import AsyncIterable, Awaitable, Callable, Iterator, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from pathlib import Path

from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.agent import AbstractAgent
from pydantic_ai.capabilities import AbstractCapability, CombinedCapability
from pydantic_ai.messages import AgentStreamEvent, ToolCallPart
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai_harness.coder import FILE_TOOL_NAMES, MAX_IMAGE_SIDE
from pydantic_ai_harness.file_system import FileSystem
from pydantic_ai_harness.shell import MAX_FOREGROUND_WAIT, Shell
from pydantic_ai_harness.sub_agents import SELF_AGENT_NAME, SubAgent
from pydantic_ai_harness.sub_agents import SubAgents as _HarnessSubAgents
from pydantic_ai_harness.sub_agents._disk import ParsedAgent, parse_agent_markdown

from hrns.server.approvals import require_approval
from hrns.shared.config.settings import SubAgentsSettings

from .changes import ApplyChanges

__all__ = [
    "SubAgentEventHandler",
    "SubAgentInfo",
    "SubAgents",
    "bind_subagent_event_handler",
    "find_subagents",
]

_logger = logging.getLogger(__name__)

#: Conventional relative roots searched in precedence order under both project cwd and ``~``.
CONVENTION_DIRS: tuple[Path, ...] = (
    Path(".agents") / "agents",
    Path(".claude") / "agents",
    Path(".codex") / "agents",
)

_SELF_DESCRIPTION = (
    "A fresh run of this agent with all tools, instructions, and capabilities for a "
    "self-contained subtask."
)

#: Maps common Claude / Codex / OpenCode / harness tool names to canonical tool keys.
_TOOL_ALIASES: dict[str, str] = {
    "read": "read_file",
    "read_file": "read_file",
    "write": "write_file",
    "write_file": "write_file",
    "edit": "edit_file",
    "edit_file": "edit_file",
    "multiedit": "apply_changes",
    "apply_changes": "apply_changes",
    "list": "list_files",
    "list_files": "list_files",
    "list_directory": "list_files",
    "ls": "list_files",
    "glob": "list_files",
    "find_files": "list_files",
    "grep": "grep",
    "search": "grep",
    "search_files": "grep",
    "ripgrep": "grep",
    "bash": "shell",
    "shell": "shell",
    "terminal": "shell",
    "run_command": "shell",
}

_TOML_SUPPORTED_KEYS = frozenset(
    {"name", "description", "developer_instructions", "tools", "allowed-tools"}
)
_TOML_IGNORED_KEYS = frozenset({"model", "effort", "model_reasoning_effort", "color"})

SubAgentEventHandler = Callable[
    [str | None, tuple[str, ...], RunContext[object], AsyncIterable[AgentStreamEvent]],
    Awaitable[None],
]

_event_handler: ContextVar[SubAgentEventHandler | None] = ContextVar(
    "hrns_subagent_event_handler", default=None
)
_active_delegation: ContextVar[tuple[str | None, tuple[str, ...]] | None] = ContextVar(
    "hrns_active_delegation", default=None
)


@contextmanager
def bind_subagent_event_handler(handler: SubAgentEventHandler | None) -> Iterator[None]:
    """Route child subagent stream events to ``handler`` for the current async context."""
    token = _event_handler.set(handler)
    try:
        yield
    finally:
        _event_handler.reset(token)


@dataclass(frozen=True, kw_only=True)
class SubAgentInfo:
    """One subagent role as a host needs it for ``#agent`` completion and pickers."""

    id: str
    """Subagent name passed to ``delegate_task`` and written after ``#``."""

    name: str
    """Display name (equal to ``id`` for discovered roles)."""

    description: str
    """Short description shown in pickers and completion popups."""

    path: str = ""
    """Absolute path of the definition file, or empty for ``self`` / programmatic roles."""

    tools: tuple[str, ...] = ()
    """Explicitly scoped tool names declared by a disk role; empty means default toolset."""

    def to_meta(self) -> dict[str, object]:
        """The JSON object carried in ACP ``_meta["hrns/subagents"]``."""
        payload: dict[str, object] = {
            "id": self.id,
            "name": self.name,
            "description": self.description,
        }
        if self.path:
            payload["path"] = self.path
        if self.tools:
            payload["tools"] = list(self.tools)
        return payload


@dataclass(frozen=True, kw_only=True)
class _LoadedRole:
    name: str
    description: str
    instructions: str
    tools: tuple[str, ...]
    path: str


def _parse_toml_role(text: str, path: Path) -> ParsedAgent:
    fields: dict[str, object] = tomllib.loads(text)
    unsupported = fields.keys() - _TOML_SUPPORTED_KEYS - _TOML_IGNORED_KEYS
    if unsupported:
        raise ValueError(
            f"unsupported TOML settings {sorted(unsupported)!r}; permission/sandbox "
            "configuration is not supported"
        )
    required: list[str] = []
    for key in ("name", "description", "developer_instructions"):
        value = fields.get(key)
        if not isinstance(value, str) or not value.strip():
            raise ValueError(f"`{key}` must be a nonempty string")
        required.append(value.strip())
    if "tools" in fields and "allowed-tools" in fields:
        raise ValueError("use only one of `tools` and `allowed-tools`")
    raw_tools = fields.get("tools", fields.get("allowed-tools"))
    tools: list[str] = []
    if raw_tools is None:
        pass
    elif isinstance(raw_tools, str):
        tools = [item.strip() for item in raw_tools.split(",") if item.strip()]
    elif isinstance(raw_tools, list):
        for item in raw_tools:
            if not isinstance(item, str) or not item.strip():
                raise ValueError("tool names must be nonempty strings")
            tools.append(item.strip())
    else:
        raise ValueError("`tools` / `allowed-tools` must be a string or list of strings")
    ignored = fields.keys() & _TOML_IGNORED_KEYS
    if ignored:
        _logger.debug(
            "Ignoring TOML subagent settings %s in %s; subagent inherits session model",
            sorted(ignored),
            path,
        )
    return ParsedAgent(
        name=required[0], description=required[1], tools=tuple(tools), body=required[2]
    )


def _canonical_tool_name(raw: str) -> str | None:
    """Normalize a tool name from frontmatter/TOML (including ``Bash(...)`` style prefixes)."""
    cleaned = raw.strip()
    if not cleaned:
        return None
    head = cleaned.split("(", 1)[0].strip().lower()
    return _TOOL_ALIASES.get(head)


def _discover_roles(folders: Sequence[Path]) -> tuple[_LoadedRole, ...]:
    """Load Markdown and TOML subagent definitions from ``folders``, first folder wins."""
    seen_dirs: set[Path] = set()
    seen_names: set[str] = set()
    roles: list[_LoadedRole] = []
    for folder in folders:
        if not folder.is_dir():
            continue
        real_dir = folder.resolve()
        if real_dir in seen_dirs:
            continue
        seen_dirs.add(real_dir)
        try:
            entries = sorted(real_dir.iterdir(), key=lambda entry: entry.name)
        except OSError as exc:
            _logger.warning("Skipping unreadable subagent directory %s: %s", real_dir, exc)
            continue
        for entry in entries:
            if entry.is_dir() or entry.suffix not in {".md", ".toml"}:
                continue
            try:
                text = entry.read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError) as exc:
                _logger.warning("Skipping unreadable subagent definition %s: %s", entry, exc)
                continue
            try:
                parsed = (
                    _parse_toml_role(text, entry)
                    if entry.suffix == ".toml"
                    else parse_agent_markdown(text)
                )
            except (ValueError, tomllib.TOMLDecodeError) as exc:
                _logger.warning("Skipping invalid subagent definition %s: %s", entry, exc)
                continue
            name = (parsed.name or entry.stem).strip()
            if not name or name == SELF_AGENT_NAME or name in seen_names:
                continue
            seen_names.add(name)
            roles.append(
                _LoadedRole(
                    name=name,
                    description=(parsed.description or "").strip(),
                    instructions=parsed.body,
                    tools=parsed.tools,
                    path=str(entry),
                )
            )
    return tuple(roles)


def _build_role_agent(
    role: _LoadedRole,
    *,
    approval: bool,
) -> SubAgent[None]:
    """Build one local subagent from a disk definition."""
    selected_tools: set[str] = set()
    if role.tools:
        for raw_tool in role.tools:
            canonical = _canonical_tool_name(raw_tool)
            if canonical is None:
                _logger.warning(
                    "Unknown tool %r in subagent definition %s; skipping it", raw_tool, role.path
                )
                continue
            selected_tools.add(canonical)
    else:
        selected_tools = {*FILE_TOOL_NAMES, "shell", "apply_changes"}

    fs_tools = tuple(tool for tool in FILE_TOOL_NAMES if tool in selected_tools)
    capabilities: list[AbstractCapability[None]] = []
    if fs_tools:
        capabilities.append(
            FileSystem[None](
                content_hashes=False,
                tools=fs_tools,
                max_image_side=MAX_IMAGE_SIDE,
            )
        )
    if "shell" in selected_tools:
        capabilities.append(
            Shell[None](
                denied_commands=[],
                default_timeout=MAX_FOREGROUND_WAIT,
                allow_interactive=True,
                tools=["shell"],
            )
        )
    if "apply_changes" in selected_tools:
        capabilities.append(ApplyChanges[None]())
    if approval:
        capabilities.append(require_approval())

    agent = Agent[None, str | DeferredToolRequests](
        None,
        deps_type=type(None),
        output_type=[str, DeferredToolRequests],
        name=role.name,
        description=role.description or None,
        instructions=role.instructions or None,
        capabilities=capabilities,
    )
    return SubAgent[None](
        agent,
        name=role.name,
        description=role.description or None,
        read_only=bool(role.tools)
        and not (selected_tools & {"write_file", "edit_file", "apply_changes", "shell"}),
    )


async def _dispatch_child_stream(
    child_ctx: RunContext[object], events: AsyncIterable[AgentStreamEvent]
) -> None:
    """Forward child stream events to the runtime-bound handler, if any."""
    handler = _event_handler.get()
    if handler is None:
        async for _ in events:
            pass
        return
    active = _active_delegation.get()
    root_call_id, agent_path = active if active is not None else (None, ())
    await handler(root_call_id, agent_path, child_ctx, events)


class _DelegationContextTracker(AbstractCapability[AgentDepsT]):
    """Bind the root ``delegate_task`` call id and nested agent path around execution."""

    def __init__(self, owner: SubAgents, tool_name: str = "delegate_task") -> None:
        self.owner = owner
        self._tool_name = tool_name

    async def wrap_tool_execute(
        self,
        ctx: RunContext[AgentDepsT],
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: dict[str, object],
        handler: Callable[[dict[str, object]], Awaitable[object]],
    ) -> object:
        if call.tool_name != self._tool_name:
            return await handler(args)
        raw_agent = args.get("agent_name")
        agent_name = raw_agent if isinstance(raw_agent, str) and raw_agent else ""
        current = _active_delegation.get()
        if current is None:
            next_state: tuple[str | None, tuple[str, ...]] = (
                call.tool_call_id,
                (agent_name,) if agent_name else (),
            )
        else:
            root_call_id, path = current
            next_state = (root_call_id, (*path, agent_name) if agent_name else path)
        token = _active_delegation.set(next_state)
        try:
            return await handler(args)
        finally:
            _active_delegation.reset(token)


class SubAgents(CombinedCapability[None]):
    """Subagent delegation with project/user discovery and a host-facing catalog."""

    folders: tuple[Path, ...]
    cwd: Path
    include_self: bool
    max_depth: int

    def __init__(
        self,
        folders: Sequence[str | Path] = (),
        *,
        cwd: str | Path = ".",
        agents: Sequence[SubAgent[None]] = (),
        include_self: bool = True,
        max_depth: int = 3,
        approval: bool = True,
        tool_name: str = "delegate_task",
    ) -> None:
        self.cwd = Path(cwd).expanduser().absolute()
        self.folders = tuple(Path(folder) for folder in folders)
        self.include_self = include_self
        self.max_depth = max_depth
        self._tool_name = tool_name
        self._roles = _discover_roles(self.folders)

        explicit_names = {name for item in agents if (name := item.resolved_name) is not None}
        disk_agents = [
            _build_role_agent(role, approval=approval)
            for role in self._roles
            if role.name not in explicit_names
        ]
        all_agents = [*agents, *disk_agents]
        self._catalog: tuple[SubAgentInfo, ...] = self._build_catalog(agents, self._roles)
        self._inner = _HarnessSubAgents[None](
            agents=all_agents,
            include_self=include_self,
            max_depth=max_depth,
            tool_name=tool_name,
            forward_deferred_calls=True,
            event_stream_handler=_dispatch_child_stream,
        )
        super().__init__(
            [
                _DelegationContextTracker[None](owner=self, tool_name=tool_name),
                self._inner,
            ]
        )

    @staticmethod
    def _build_catalog(
        explicit: Sequence[SubAgent[None]], roles: Sequence[_LoadedRole]
    ) -> tuple[SubAgentInfo, ...]:
        entries: dict[str, SubAgentInfo] = {}
        for item in explicit:
            name = item.resolved_name
            if not name:
                continue
            description = item.description or item.agent.description or ""
            entries[name] = SubAgentInfo(id=name, name=name, description=description)
        for role in roles:
            if role.name in entries:
                continue
            entries[role.name] = SubAgentInfo(
                id=role.name,
                name=role.name,
                description=role.description,
                path=role.path,
                tools=role.tools,
            )
        ordered = [entries[name] for name in sorted(entries)]
        return tuple(ordered)

    @property
    def tool_name(self) -> str:
        """The tool name used to delegate tasks."""
        return self._tool_name

    def metadata(self) -> tuple[SubAgentInfo, ...]:
        """Available subagents for host pickers and ``#agent`` mentions.

        Includes discovered project/user roles, explicit programmatic subagents, and
        ``self`` when ``include_self`` is enabled.
        """
        items = list(self._catalog)
        if self.include_self:
            items.append(
                SubAgentInfo(
                    id=SELF_AGENT_NAME,
                    name=SELF_AGENT_NAME,
                    description=_SELF_DESCRIPTION,
                )
            )
        return tuple(items)

    @classmethod
    def from_settings(
        cls,
        settings: SubAgentsSettings,
        *,
        cwd: str | Path = ".",
        approval: bool = True,
    ) -> SubAgents | None:
        """Build from ``[subagents]``, or return ``None`` when disabled.

        Explicit ``paths`` come first (and must exist); project convention folders
        (``.agents/agents``, ``.claude/agents``, ``.codex/agents`` under ``cwd``) come next;
        user-wide folders under ``~`` come last.
        """
        if not settings.enabled:
            return None
        base = Path(cwd).expanduser().absolute()
        explicit: list[Path] = []
        for raw in settings.paths:
            path = Path(raw).expanduser()
            if not path.is_absolute():
                path = base / path
            path = path.resolve()
            if not path.is_dir():
                raise ValueError(f"Subagent directory does not exist or is not a directory: {path}")
            explicit.append(path)
        home = Path(os.path.expanduser("~")).absolute()
        project_dirs = [base / rel for rel in CONVENTION_DIRS]
        user_dirs = [home / rel for rel in CONVENTION_DIRS]
        folders = tuple(dict.fromkeys([*explicit, *project_dirs, *user_dirs]))
        return cls(
            folders,
            cwd=base,
            include_self=True,
            max_depth=settings.max_depth,
            approval=approval,
        )


def find_subagents(agent: AbstractAgent[AgentDepsT, OutputDataT]) -> SubAgents | None:
    """The first :class:`SubAgents` capability on an agent, if it has one."""
    pending: list[AbstractCapability[AgentDepsT]] = [agent.root_capability]
    while pending:
        capability = pending.pop()
        if isinstance(capability, SubAgents):
            return capability
        if isinstance(capability, _DelegationContextTracker):
            return capability.owner
        if isinstance(capability, CombinedCapability):
            pending.extend(capability.capabilities)
    return None
