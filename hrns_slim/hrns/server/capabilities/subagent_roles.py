"""Disk discovery and role-agent construction for local subagents."""

from __future__ import annotations

import logging
import tomllib
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai_harness.coder import FILE_TOOL_NAMES, MAX_IMAGE_SIDE
from pydantic_ai_harness.file_system import FileSystem
from pydantic_ai_harness.shell import MAX_FOREGROUND_WAIT, Shell
from pydantic_ai_harness.sub_agents import SELF_AGENT_NAME, SubAgent
from pydantic_ai_harness.sub_agents._disk import _parse_frontmatter, parse_agent_markdown

from hrns.server.approvals import require_approval

from .changes import ApplyChanges

_logger = logging.getLogger(__name__)

_INHERITED_MODEL_SENTINEL = "inherit"

#: Conventional relative roots searched in precedence order under both project cwd and ``~``.
CONVENTION_DIRS: tuple[Path, ...] = (
    Path(".agents") / "agents",
    Path(".claude") / "agents",
    Path(".codex") / "agents",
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
    {
        "name",
        "description",
        "developer_instructions",
        "tools",
        "allowed-tools",
        "model",
        "effort",
        "model_reasoning_effort",
    }
)
_TOML_IGNORED_KEYS = frozenset({"color"})


@dataclass(frozen=True, kw_only=True)
class _LoadedRole:
    name: str
    description: str
    instructions: str
    tools: tuple[str, ...]
    path: str
    model: str | None = None
    effort: str | None = None


def _optional_nonempty_str(value: object, *, key: str) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        raise ValueError(f"`{key}` must be a string")
    cleaned = value.strip()
    return cleaned or None


def _normalize_role_model(value: str | None) -> str | None:
    if value is None or value.lower() == _INHERITED_MODEL_SENTINEL:
        return None
    return value


def _extract_markdown_model_effort(text: str) -> tuple[str | None, str | None]:
    """Read optional ``model`` and ``effort`` / ``model_reasoning_effort`` frontmatter keys."""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return None, None
    closing: int | None = None
    for index in range(1, len(lines)):
        if lines[index].strip() == "---":
            closing = index
            break
    if closing is None:
        return None, None
    fields = _parse_frontmatter(lines[1:closing])
    raw_model = fields.get("model")
    model = _normalize_role_model(raw_model.strip() or None) if isinstance(raw_model, str) else None
    raw_effort = fields.get("effort")
    if not isinstance(raw_effort, str) or not raw_effort.strip():
        raw_effort = fields.get("model_reasoning_effort")
    effort = raw_effort.strip() if isinstance(raw_effort, str) and raw_effort.strip() else None
    return model, effort


def _parse_markdown_role(text: str, entry: Path) -> _LoadedRole:
    parsed = parse_agent_markdown(text)
    model, effort = _extract_markdown_model_effort(text)
    return _LoadedRole(
        name=(parsed.name or entry.stem).strip(),
        description=(parsed.description or "").strip(),
        instructions=parsed.body,
        tools=parsed.tools,
        path=str(entry),
        model=model,
        effort=effort,
    )


def _parse_toml_role(text: str, path: Path) -> _LoadedRole:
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
    if "effort" in fields and "model_reasoning_effort" in fields:
        raise ValueError("use only one of `effort` and `model_reasoning_effort`")
    model = _normalize_role_model(_optional_nonempty_str(fields.get("model"), key="model"))
    effort_key = "effort" if "effort" in fields else "model_reasoning_effort"
    effort = _optional_nonempty_str(fields.get(effort_key), key=effort_key)
    ignored = fields.keys() & _TOML_IGNORED_KEYS
    if ignored:
        _logger.debug("Ignoring TOML subagent settings %s in %s", sorted(ignored), path)
    return _LoadedRole(
        name=required[0],
        description=required[1],
        instructions=required[2],
        tools=tuple(tools),
        path=str(path),
        model=model,
        effort=effort,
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
                role = (
                    _parse_toml_role(text, entry)
                    if entry.suffix == ".toml"
                    else _parse_markdown_role(text, entry)
                )
            except (ValueError, tomllib.TOMLDecodeError) as exc:
                _logger.warning("Skipping invalid subagent definition %s: %s", entry, exc)
                continue
            if not role.name:
                continue
            if role.name == SELF_AGENT_NAME:
                _logger.warning(
                    "Skipping subagent definition %s: %r is reserved for the built-in self delegate",
                    entry,
                    SELF_AGENT_NAME,
                )
                continue
            if role.name in seen_names:
                continue
            seen_names.add(role.name)
            roles.append(role)
    return tuple(roles)


def _build_role_agent(
    role: _LoadedRole,
    *,
    approval: bool,
) -> SubAgent[object]:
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
    capabilities: list[AbstractCapability[object]] = []
    if fs_tools:
        capabilities.append(
            FileSystem[object](
                content_hashes=False,
                tools=fs_tools,
                max_image_side=MAX_IMAGE_SIDE,
            )
        )
    if "shell" in selected_tools:
        capabilities.append(
            Shell[object](
                denied_commands=[],
                default_timeout=MAX_FOREGROUND_WAIT,
                allow_interactive=True,
                tools=["shell"],
            )
        )
    if "apply_changes" in selected_tools:
        capabilities.append(ApplyChanges[object]())
    if approval:
        capabilities.append(require_approval())

    agent = Agent[object, str | DeferredToolRequests](
        None,
        deps_type=object,
        output_type=[str, DeferredToolRequests],
        name=role.name,
        description=role.description or None,
        instructions=role.instructions or None,
        capabilities=capabilities,
    )
    return SubAgent[object](
        agent,
        name=role.name,
        description=role.description or None,
        read_only=bool(role.tools)
        and not (selected_tools & {"write_file", "edit_file", "apply_changes", "shell"}),
    )
