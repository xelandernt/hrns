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
* **Dynamic model & reasoning effort routing.** When a session binds its
  :class:`~hrns.server.acp.models.ModelResolver` with :func:`bind_subagent_model_context`,
  ``delegate_task`` accepts optional ``model`` (any configured ``provider:model``) and
  ``effort`` arguments, role files honor ``model`` and ``effort`` /
  ``model_reasoning_effort``, and a read-only ``list_models`` tool exposes configured
  models and their supported reasoning efforts on demand.
* **Deferred approval & streaming bridge.** Every disk delegate accepts
  ``DeferredToolRequests`` and inherits the approval policy (when enabled), and a per-run
  event stream handler can be bound with :func:`bind_subagent_event_handler` so the ACP
  adapter streams child progress into standard ACP tool-call updates.
"""

from __future__ import annotations

import json
from collections.abc import AsyncIterable, Awaitable, Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, replace
from pathlib import Path

from pydantic_ai import DeferredToolRequests, DeferredToolResults, ModelRetry
from pydantic_ai.agent import AbstractAgent
from pydantic_ai.capabilities import AbstractCapability, CombinedCapability
from pydantic_ai.messages import AgentStreamEvent, ToolCallPart
from pydantic_ai.models import Model, ModelRequestContext, infer_model
from pydantic_ai.output import OutputDataT
from pydantic_ai.settings import ModelSettings
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai.toolsets import AbstractToolset, FunctionToolset
from pydantic_ai_harness.sub_agents import SELF_AGENT_NAME, SubAgent
from pydantic_ai_harness.sub_agents import SubAgents as _HarnessSubAgents

from hrns.server.acp.models import ModelResolver, ModelSetupError, SettingOption, merge_settings
from hrns.server.acp.providers import ProviderDisabled
from hrns.shared.config.settings import SubAgentsSettings

from .subagent_roles import CONVENTION_DIRS, _build_role_agent, _discover_roles, _LoadedRole

__all__ = [
    "CONVENTION_DIRS",
    "LIST_MODELS_TOOL_NAME",
    "SubAgentDeferredHandler",
    "SubAgentEventHandler",
    "SubAgentInfo",
    "SubAgentModelContext",
    "SubAgents",
    "bind_subagent_deferred_handler",
    "bind_subagent_event_handler",
    "bind_subagent_model_context",
    "find_subagents",
]

LIST_MODELS_TOOL_NAME = "list_models"
_EFFORT_OPTION_ID = "effort"
_EFFORT_DEFAULT = "default"
# Top-level run = 1, its direct delegates = 2. Subagents never delegate further.
_SINGLE_LEVEL_MAX_DEPTH = 2

_SELF_DESCRIPTION = (
    "A fresh run of this agent with all tools, instructions, and capabilities for a "
    "self-contained subtask."
)

SubAgentEventHandler = Callable[
    [tuple[str, ...], tuple[str, ...], RunContext[object], AsyncIterable[AgentStreamEvent]],
    Awaitable[None],
]

SubAgentDeferredHandler = Callable[
    [tuple[str, ...], tuple[str, ...], DeferredToolRequests],
    Awaitable[DeferredToolResults | None],
]


@dataclass(frozen=True, kw_only=True)
class SubAgentModelContext:
    """Session-scoped model resolver and active parent model/settings for child delegations."""

    resolver: ModelResolver
    current_model_id: str | None
    current_setting_selections: Mapping[str, str]
    base_model_settings: ModelSettings | None = None
    current_model_settings: ModelSettings | None = None
    resolved_model_settings: Callable[[], ModelSettings | None] | None = None


@dataclass(frozen=True, kw_only=True)
class _ActiveDelegation:
    call_id_path: tuple[str, ...]
    agent_path: tuple[str, ...]


@dataclass(frozen=True, kw_only=True)
class _ChildModelOverride:
    model: Model | None
    model_id: str | None
    settings: ModelSettings | None
    effort_option_id: str = _EFFORT_OPTION_ID
    effective_effort: str | None = None


_event_handler: ContextVar[SubAgentEventHandler | None] = ContextVar(
    "hrns_subagent_event_handler", default=None
)
_deferred_handler: ContextVar[SubAgentDeferredHandler | None] = ContextVar(
    "hrns_subagent_deferred_handler", default=None
)
_active_delegation: ContextVar[_ActiveDelegation | None] = ContextVar(
    "hrns_active_delegation", default=None
)
_model_context: ContextVar[SubAgentModelContext | None] = ContextVar(
    "hrns_subagent_model_context", default=None
)
_child_model_override: ContextVar[_ChildModelOverride | None] = ContextVar(
    "hrns_subagent_model_override", default=None
)


@contextmanager
def bind_subagent_event_handler(handler: SubAgentEventHandler | None) -> Iterator[None]:
    """Route child subagent stream events to ``handler`` for the current async context."""
    token = _event_handler.set(handler)
    try:
        yield
    finally:
        _event_handler.reset(token)


@contextmanager
def bind_subagent_deferred_handler(handler: SubAgentDeferredHandler | None) -> Iterator[None]:
    """Resolve child subagent deferred tool calls inline via ``handler`` for this async context.

    When bound (e.g. during an ACP turn), each child resolves its own approvals and
    ``ask_user_question`` calls independently without pausing sibling subagents at a
    parent step barrier. When unbound, child deferrals still bubble up as
    ``DeferredToolRequests`` for non-ACP callers.
    """
    token = _deferred_handler.set(handler)
    try:
        yield
    finally:
        _deferred_handler.reset(token)


@contextmanager
def bind_subagent_model_context(context: SubAgentModelContext | None) -> Iterator[None]:
    """Expose the session's :class:`ModelResolver` and parent selection to ``delegate_task``."""
    token = _model_context.set(context)
    try:
        yield
    finally:
        _model_context.reset(token)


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

    model: str | None = None
    """Optional default ``provider:model`` declared by a disk role."""

    effort: str | None = None
    """Optional default reasoning effort declared by a disk role."""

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
        if self.model:
            payload["model"] = self.model
        if self.effort:
            payload["effort"] = self.effort
        return payload


def _effort_option(resolver: ModelResolver, model_id: str) -> SettingOption | None:
    return next(
        (
            option
            for option in resolver.list_options(model_id)
            if option.id == _EFFORT_OPTION_ID or option.category == "thought_level"
        ),
        None,
    )


def _effort_choices(resolver: ModelResolver, model_id: str) -> tuple[str, ...]:
    option = _effort_option(resolver, model_id)
    if option is None:
        return ()
    return tuple(choice.value for choice in option.choices)


def _inherited_parent_settings(context: SubAgentModelContext) -> ModelSettings | None:
    if context.resolved_model_settings is not None:
        return context.resolved_model_settings()
    return context.current_model_settings


def _current_effort(context: SubAgentModelContext) -> str:
    if context.current_model_id is not None:
        option = _effort_option(context.resolver, context.current_model_id)
        if option is not None:
            return context.current_setting_selections.get(option.id, option.default)
    return context.current_setting_selections.get(_EFFORT_OPTION_ID, _EFFORT_DEFAULT)


def _format_available_models(
    context: SubAgentModelContext,
    *,
    provider: str | None = None,
    query: str | None = None,
) -> str:
    """Format configured models and their supported reasoning efforts for ``list_models``."""
    provider_filter = (
        provider.strip().lower() if isinstance(provider, str) and provider.strip() else None
    )
    query_filter = query.strip().lower() if isinstance(query, str) and query.strip() else None
    rows: list[dict[str, object]] = []
    for choice in context.resolver.list_models():
        if choice.setup_message is not None:
            continue
        if provider_filter and choice.provider_id.lower() != provider_filter:
            continue
        haystack = f"{choice.model_id} {choice.name or ''} {choice.provider_id}".lower()
        if query_filter and query_filter not in haystack:
            continue
        efforts = list(_effort_choices(context.resolver, choice.model_id))
        entry: dict[str, object] = {
            "id": choice.model_id,
            "provider": choice.provider_id,
            "efforts": efforts,
        }
        if choice.name and choice.name != choice.model_id:
            entry["name"] = choice.name
        if choice.model_id == context.current_model_id:
            entry["current"] = True
        rows.append(entry)

    payload: dict[str, object] = {
        "current_model": context.current_model_id,
        "current_effort": _current_effort(context),
        "models": rows,
    }
    return json.dumps(payload, indent=2)


def _resolve_delegation_override(
    context: SubAgentModelContext,
    *,
    role: _LoadedRole | None,
    requested_model: str | None,
    requested_effort: str | None,
) -> _ChildModelOverride | None:
    """Resolve and validate ``model`` and ``effort`` for one ``delegate_task`` call.

    Precedence:
    1. Explicit ``delegate_task(model=..., effort=...)`` arguments.
    2. Role file ``model`` / ``effort`` (``model_reasoning_effort``).
    3. Parent session model and effort.

    When the effective model differs from the parent session's model and no explicit or
    role-level effort was specified, the target model uses ``default`` effort rather than
    inheriting the parent's effort. When neither model nor effort changes, returns ``None``
    so the child inherits the parent run's model and settings unchanged.
    """
    model_source = "argument" if requested_model is not None else "role"
    effective_model_id = (
        requested_model if requested_model is not None else (role.model if role else None)
    )
    effort_source = "argument" if requested_effort is not None else "role"
    effective_effort = (
        requested_effort if requested_effort is not None else (role.effort if role else None)
    )

    model_changed = (
        effective_model_id is not None and effective_model_id != context.current_model_id
    )
    if effective_model_id is None and effective_effort is None:
        return None

    target_model_id = effective_model_id or context.current_model_id
    if target_model_id is None:
        raise ModelRetry(
            f"Cannot apply `effort={effective_effort!r}` without a configured session model. "
            f"Call `{LIST_MODELS_TOOL_NAME}` to inspect available models and pass `model` explicitly."
        )

    by_id = {choice.model_id: choice for choice in context.resolver.list_models()}
    choice = by_id.get(target_model_id)
    if choice is None:
        origin = (
            f"role {role.name!r} ({role.path})"
            if model_source == "role" and role is not None
            else "`model` argument"
        )
        raise ModelRetry(
            f"Model {target_model_id!r} (from {origin}) is not configured. "
            f"Call `{LIST_MODELS_TOOL_NAME}` to see available `provider:model` ids, "
            "or pass a configured `model` to override it."
        )
    if choice.setup_message is not None:
        raise ModelRetry(
            f"Model {target_model_id!r} is not ready: {choice.setup_message} "
            f"Call `{LIST_MODELS_TOOL_NAME}` to pick a configured model."
        )

    effort_option = _effort_option(context.resolver, target_model_id)
    effort_option_id = effort_option.id if effort_option is not None else _EFFORT_OPTION_ID
    child_selections: dict[str, str] = (
        {} if model_changed else dict(context.current_setting_selections)
    )

    if effective_effort is not None:
        if effort_option is None:
            if effective_effort != _EFFORT_DEFAULT:
                origin = (
                    f"role {role.name!r}"
                    if effort_source == "role" and role is not None
                    else "`effort` argument"
                )
                raise ModelRetry(
                    f"Model {target_model_id!r} does not support configurable reasoning effort "
                    f"(requested {effective_effort!r} from {origin}). "
                    f"Omit `effort` or pass `effort='default'`, or call `{LIST_MODELS_TOOL_NAME}`."
                )
            effort_settings = (
                context.resolver.resolve_settings(target_model_id, child_selections)
                if child_selections
                else ModelSettings()
            )
        else:
            allowed_values = [item.value for item in effort_option.choices]
            if effective_effort not in allowed_values:
                origin = (
                    f"role {role.name!r}"
                    if effort_source == "role" and role is not None
                    else "`effort` argument"
                )
                choices_text = ", ".join(allowed_values)
                raise ModelRetry(
                    f"Reasoning effort {effective_effort!r} (from {origin}) is unsupported for "
                    f"{target_model_id!r}. Valid choices: {choices_text}."
                )
            child_selections[effort_option.id] = effective_effort
            try:
                effort_settings = context.resolver.resolve_settings(
                    target_model_id, child_selections
                )
            except ValueError as exc:
                raise ModelRetry(str(exc)) from exc
    elif model_changed:
        # Target model changed without an explicit effort -> use target model's default effort.
        if effort_option is not None:
            child_selections[effort_option.id] = _EFFORT_DEFAULT
        effort_settings = (
            context.resolver.resolve_settings(target_model_id, child_selections)
            if effort_option is not None
            else ModelSettings()
        )
    else:
        return None

    try:
        resolved = context.resolver.resolve(target_model_id, child_selections)
    except (ModelSetupError, ProviderDisabled, ValueError) as exc:
        raise ModelRetry(
            f"Cannot use model {target_model_id!r}: {exc} "
            f"Call `{LIST_MODELS_TOOL_NAME}` to choose another model."
        ) from exc

    resolved_model = (
        resolved.model if isinstance(resolved.model, Model) else infer_model(resolved.model)
    )
    combined_settings = merge_settings(
        merge_settings(context.base_model_settings, resolved.settings),
        effort_settings,
    )
    return _ChildModelOverride(
        model=resolved_model,
        model_id=target_model_id,
        settings=combined_settings,
        effort_option_id=effort_option_id,
        effective_effort=effective_effort if effective_effort is not None else _EFFORT_DEFAULT,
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
    call_id_path = active.call_id_path if active is not None else ()
    agent_path = active.agent_path if active is not None else ()
    await handler(call_id_path, agent_path, child_ctx, events)


class _ChildDeferredResolutionCapability(AbstractCapability[None]):
    """Resolve a child subagent's deferred approvals/questions inline when a host handler is bound.

    Attached via ``shared_capabilities`` on the harness ``SubAgents`` capability so
    parallel subagents never wait at a parent deferral barrier when running under ACP,
    while preserving standard ``DeferredToolRequests`` bubbling when no handler is bound.
    """

    async def handle_deferred_tool_calls(
        self,
        ctx: RunContext[None],
        *,
        requests: DeferredToolRequests,
    ) -> DeferredToolResults | None:
        handler = _deferred_handler.get()
        if handler is None:
            return None
        active = _active_delegation.get()
        call_id_path = active.call_id_path if active is not None else ()
        agent_path = active.agent_path if active is not None else ()
        return await handler(call_id_path, agent_path, requests)


class _ChildModelRoutingCapability(AbstractCapability[None]):
    """Apply the active delegation's resolved model and settings to child model requests.

    Attached via ``shared_capabilities`` on the harness ``SubAgents`` capability so both
    disk roles and ``self`` delegations pick up the override for their own requests without
    affecting the parent run.
    """

    async def before_model_request(
        self,
        ctx: RunContext[None],
        request_context: ModelRequestContext,
    ) -> ModelRequestContext:
        override = _child_model_override.get()
        if override is None:
            return request_context
        next_model = override.model if override.model is not None else request_context.model
        next_model_id = (
            override.model_id if override.model_id is not None else request_context.model_id
        )
        return replace(
            request_context,
            model=next_model,
            model_id=next_model_id,
            model_settings=override.settings,
        )


def _strip_optional_arg(args: dict[str, object], key: str) -> str | None:
    raw = args.get(key)
    if raw is None:
        return None
    if not isinstance(raw, str):
        raise ModelRetry(f"`{key}` must be a string.")
    cleaned = raw.strip()
    return cleaned or None


class _DelegationController(AbstractCapability[None]):
    """Manage ``delegate_task`` schema extension, model/effort routing, and call-stack tracking."""

    def __init__(
        self,
        owner: SubAgents,
        roles_by_name: Mapping[str, _LoadedRole],
        *,
        tool_name: str = "delegate_task",
    ) -> None:
        self.owner = owner
        self._roles_by_name = dict(roles_by_name)
        self._tool_name = tool_name
        self._lookup_toolset = self._build_lookup_toolset()

    def _build_lookup_toolset(self) -> FunctionToolset[None]:
        toolset = FunctionToolset[None](id="hrns.subagents.models")

        def list_models(
            provider: str | None = None,
            query: str | None = None,
        ) -> str:
            """List configured `provider:model` ids and their supported reasoning `effort` levels.

            Call this before passing `model` or `effort` to `delegate_task` whenever you are
            unsure which models or reasoning efforts are available in this session.

            Args:
                provider: Optional provider name filter (e.g. `openai`, `anthropic`).
                query: Optional case-insensitive substring filter over model id or name.
            """
            context = _model_context.get()
            if context is None:
                return json.dumps(
                    {
                        "current_model": None,
                        "current_effort": _EFFORT_DEFAULT,
                        "models": [],
                    },
                    indent=2,
                )
            return _format_available_models(context, provider=provider, query=query)

        toolset.add_function(list_models, name=LIST_MODELS_TOOL_NAME)
        return toolset

    def get_toolset(self) -> AbstractToolset[None]:
        return self._lookup_toolset

    def get_instructions(self) -> Callable[[RunContext[None]], str | None]:
        def instructions(_ctx: RunContext[None]) -> str | None:
            if _active_delegation.get() is not None or _model_context.get() is None:
                return None
            return (
                f"To run a sub-agent on a different model or reasoning effort, pass optional "
                f"`model` (a configured `provider:model` id) and/or `effort` to "
                f"`{self._tool_name}`. Call `{LIST_MODELS_TOOL_NAME}` first if you need to check "
                "which models and effort levels are configured. Omit both to inherit your "
                "current model and effort (or the role's configured default)."
            )

        return instructions

    async def prepare_tools(
        self,
        ctx: RunContext[None],
        tool_defs: list[ToolDefinition],
    ) -> list[ToolDefinition]:
        in_child = _active_delegation.get() is not None
        has_model_context = not in_child and _model_context.get() is not None
        updated: list[ToolDefinition] = []
        for tool_def in tool_defs:
            if tool_def.name == LIST_MODELS_TOOL_NAME:
                if has_model_context:
                    updated.append(tool_def)
                continue
            if tool_def.name == self._tool_name:
                if in_child:
                    continue
                if has_model_context:
                    schema = {**tool_def.parameters_json_schema}
                    properties: dict[str, object] = {**schema.get("properties", {})}
                    properties["model"] = {
                        "anyOf": [{"type": "string"}, {"type": "null"}],
                        "default": None,
                        "description": (
                            "Optional `provider:model` id to run the sub-agent on (overrides any "
                            f"role default). Use `{LIST_MODELS_TOOL_NAME}` to inspect available models."
                        ),
                    }
                    properties["effort"] = {
                        "anyOf": [{"type": "string"}, {"type": "null"}],
                        "default": None,
                        "description": (
                            "Optional reasoning effort level for the sub-agent (overrides any role "
                            f"default; e.g. `default`, `low`, `medium`, `high`). Use "
                            f"`{LIST_MODELS_TOOL_NAME}` to check supported efforts per model."
                        ),
                    }
                    schema["properties"] = properties
                    updated.append(replace(tool_def, parameters_json_schema=schema))
                    continue
            updated.append(tool_def)
        return updated

    async def before_tool_validate(
        self,
        ctx: RunContext[None],
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: str | dict[str, object],
    ) -> str | dict[str, object]:
        if call.tool_name != self._tool_name:
            return args
        # Strip hrns-owned routing fields so the harness tool's strict schema validator
        # accepts the call; wrap_tool_execute reads the raw fields back from `call.args_as_dict()`.
        raw_dict = (
            args
            if isinstance(args, dict)
            else call.args_as_dict()
            if isinstance(args, str)
            else None
        )
        if raw_dict is None or not ({"model", "effort"} & raw_dict.keys()):
            return args
        return {key: value for key, value in raw_dict.items() if key not in {"model", "effort"}}

    async def wrap_tool_execute(
        self,
        ctx: RunContext[None],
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
        raw_call_args = call.args_as_dict()
        requested_model = _strip_optional_arg(raw_call_args, "model")
        requested_effort = _strip_optional_arg(raw_call_args, "effort")

        role = self._roles_by_name.get(agent_name)
        model_ctx = _model_context.get()
        child_override: _ChildModelOverride | None = None
        next_model_ctx = model_ctx
        if model_ctx is not None:
            child_override = _resolve_delegation_override(
                model_ctx,
                role=role,
                requested_model=requested_model,
                requested_effort=requested_effort,
            )
            if child_override is None:
                inherited_settings = _inherited_parent_settings(model_ctx)
                if inherited_settings is not None:
                    # Inherit the parent's active model_settings (including session effort and
                    # provider headers) when the child keeps the parent's model and effort.
                    child_override = _ChildModelOverride(
                        model=None,
                        model_id=model_ctx.current_model_id,
                        settings=inherited_settings,
                    )
            elif child_override is not None:
                next_selections = dict(model_ctx.current_setting_selections)
                if child_override.effective_effort is not None:
                    next_selections[child_override.effort_option_id] = (
                        child_override.effective_effort
                    )
                next_model_ctx = SubAgentModelContext(
                    resolver=model_ctx.resolver,
                    current_model_id=child_override.model_id or model_ctx.current_model_id,
                    current_setting_selections=next_selections,
                    base_model_settings=model_ctx.base_model_settings,
                    current_model_settings=child_override.settings,
                )
        elif requested_model is not None or requested_effort is not None:
            raise ModelRetry(
                "Model and effort overrides are not available in this session; omit `model` and `effort`."
            )

        current = _active_delegation.get()
        if current is None:
            next_state = _ActiveDelegation(
                call_id_path=(call.tool_call_id,),
                agent_path=(agent_name,) if agent_name else (),
            )
        else:
            next_state = _ActiveDelegation(
                call_id_path=(*current.call_id_path, call.tool_call_id),
                agent_path=(*current.agent_path, agent_name) if agent_name else current.agent_path,
            )

        delegation_token = _active_delegation.set(next_state)
        override_token = _child_model_override.set(child_override)
        model_ctx_token = (
            _model_context.set(next_model_ctx) if next_model_ctx is not model_ctx else None
        )
        try:
            return await handler(args)
        finally:
            if model_ctx_token is not None:
                _model_context.reset(model_ctx_token)
            _child_model_override.reset(override_token)
            _active_delegation.reset(delegation_token)


class SubAgents(CombinedCapability[None]):
    """Subagent delegation with project/user discovery and a host-facing catalog."""

    folders: tuple[Path, ...]
    cwd: Path
    include_self: bool

    def __init__(
        self,
        folders: Sequence[str | Path] = (),
        *,
        cwd: str | Path = ".",
        agents: Sequence[SubAgent[None]] = (),
        include_self: bool = True,
        approval: bool = True,
        tool_name: str = "delegate_task",
    ) -> None:
        self.cwd = Path(cwd).expanduser().absolute()
        self.folders = tuple(Path(folder) for folder in folders)
        self.include_self = include_self
        self._tool_name = tool_name
        self._roles = _discover_roles(self.folders)

        explicit_names = {name for item in agents if (name := item.resolved_name) is not None}
        disk_agents = [
            _build_role_agent(role, approval=approval)
            for role in self._roles
            if role.name not in explicit_names
        ]
        all_agents = [*agents, *disk_agents]
        roles_by_name = {role.name: role for role in self._roles if role.name not in explicit_names}
        self._catalog: tuple[SubAgentInfo, ...] = self._build_catalog(agents, self._roles)
        self._inner = _HarnessSubAgents[None](
            agents=all_agents,
            include_self=include_self,
            max_depth=_SINGLE_LEVEL_MAX_DEPTH,
            tool_name=tool_name,
            forward_deferred_calls=True,
            event_stream_handler=_dispatch_child_stream,
            shared_capabilities=[
                _ChildModelRoutingCapability(),
                _ChildDeferredResolutionCapability(),
            ],
        )
        super().__init__(
            [
                _DelegationController(owner=self, roles_by_name=roles_by_name, tool_name=tool_name),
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
                model=role.model,
                effort=role.effort,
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
        home = Path.home().absolute()
        project_dirs = [base / rel for rel in CONVENTION_DIRS]
        user_dirs = [home / rel for rel in CONVENTION_DIRS]
        folders = tuple(dict.fromkeys([*explicit, *project_dirs, *user_dirs]))
        return cls(
            folders,
            cwd=base,
            include_self=True,
            approval=approval,
        )


def find_subagents(agent: AbstractAgent[AgentDepsT, OutputDataT]) -> SubAgents | None:
    """The first :class:`SubAgents` capability on an agent, if it has one."""
    pending: list[AbstractCapability[AgentDepsT]] = [agent.root_capability]
    while pending:
        capability = pending.pop()
        if isinstance(capability, SubAgents):
            return capability
        if isinstance(capability, _DelegationController):
            return capability.owner
        if isinstance(capability, CombinedCapability):
            pending.extend(capability.capabilities)
    return None
