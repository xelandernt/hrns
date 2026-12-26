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
  :class:`~hrns.server.models.ModelResolver` with :func:`bind_subagent_model_context`,
  ``delegate_task`` accepts optional ``model`` (any configured ``provider:model``) and
  ``effort`` arguments, role files honor ``model`` and ``effort`` /
  ``model_reasoning_effort``, and a read-only ``list_models`` tool exposes configured
  models and their supported reasoning efforts on demand.
* **Child session lifecycle, approval & streaming bridge.** Every disk delegate accepts
  ``DeferredToolRequests`` and inherits the approval policy (when enabled), and per-run
  stream, deferral, and lifecycle handlers can be bound so the ACP adapter exposes each
  delegation as a restricted ACP child session with per-child cancellation.
* **Background delegation.** When a host binds a task owner with
  :func:`bind_subagent_tasks`, ``delegate_task`` returns a receipt by default and the child
  keeps running after the parent's turn. The owner reports its result to the parent.
* **Messages to subagents.** When a host also binds a :class:`SubAgentMessenger`, the parent gets
  ``message_subagent``. :meth:`SubAgents.resume` continues a finished child with its history.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterable, Awaitable, Callable, Generator, Mapping, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, replace
from functools import partial
from pathlib import Path
from typing import Protocol

from pydantic_ai import DeferredToolRequests, DeferredToolResults, ModelRetry
from pydantic_ai.agent import AbstractAgent
from pydantic_ai.capabilities import AbstractCapability, CombinedCapability, DynamicCapability
from pydantic_ai.exceptions import ToolFailed
from pydantic_ai.messages import AgentStreamEvent, ToolCallPart
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai.toolsets import AbstractToolset, FunctionToolset
from pydantic_ai.usage import RunUsage
from pydantic_ai.workspaces import LocalWorkspaceBackend, WindowsWorkspaceBackend, Workspace
from pydantic_ai_harness.sub_agents import (
    SELF_AGENT_NAME,
    DelegationTaskEvent,
    DelegationTasks,
    SubAgent,
)

from hrns.server._workspace import report_tool_errors
from hrns.shared.config.settings import SubAgentsSettings

from ..code_mode import code_mode_for_run, current_code_script
from .subagent_models import (
    _EFFORT_DEFAULT,
    LIST_MODELS_TOOL_NAME,
    SubAgentModelContext,
    _child_model_override,
    _ChildModelOverride,
    _ChildModelRoutingCapability,
    _current_effort,
    _format_available_models,
    _inherited_parent_settings,
    _model_context,
    _resolve_delegation_override,
    bind_subagent_model_context,
)
from .subagent_output import (
    StructuredSubAgents,
    background_usage,
    compile_output_schema,
    requested_output,
)
from .subagent_roles import CONVENTION_DIRS, _build_role_agent, _discover_roles, _LoadedRole

__all__ = [
    "CONVENTION_DIRS",
    "LIST_MODELS_TOOL_NAME",
    "MESSAGE_SUBAGENT_TOOL_NAME",
    "ResumeSubAgent",
    "SubAgentContinuation",
    "SubAgentDeferredHandler",
    "SubAgentEventHandler",
    "SubAgentInfo",
    "SubAgentLifecycle",
    "SubAgentMessenger",
    "SubAgentModelContext",
    "SubAgents",
    "bind_subagent_deferred_handler",
    "bind_subagent_event_handler",
    "bind_subagent_lifecycle",
    "bind_subagent_messenger",
    "bind_subagent_model_context",
    "bind_subagent_tasks",
    "find_subagents",
    "report_background_delegation",
]

# Top-level run = 1, its direct delegates = 2. Subagents never delegate further.
_SINGLE_LEVEL_MAX_DEPTH = 2
MESSAGE_SUBAGENT_TOOL_NAME = "message_subagent"
_DELEGATE_EXTRA_ARGS = frozenset({"model", "effort", "output_schema", "background"})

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


class SubAgentLifecycle(Protocol):
    """Per-delegation host hooks for child session lifecycle and cancellation."""

    async def on_start(
        self,
        *,
        call: ToolCallPart,
        agent_name: str,
        task: str,
        description: str | None,
        model_id: str | None,
        effort: str | None,
        cancel_task: asyncio.Task[object],
    ) -> None: ...

    async def on_background(self, *, tool_call_id: str, task_id: str) -> None: ...

    async def on_finish(
        self,
        *,
        tool_call_id: str,
        status: str,
        output: object | None,
        error: str | None,
        usage: RunUsage | None,
    ) -> None: ...


@dataclass(frozen=True, kw_only=True)
class SubAgentContinuation:
    """A finished background child and what it continues with."""

    task_id: str
    agent_name: str
    #: The ``delegate_task`` call that first started the child.
    tool_call_id: str
    prompt: str
    model_id: str | None
    effort: str | None


ResumeSubAgent = Callable[[SubAgentContinuation], Awaitable[None]]


class SubAgentMessenger(Protocol):
    """Send the parent's message to one of its background children."""

    async def __call__(self, task_id: str, message: str, resume: ResumeSubAgent) -> str:
        """Return what to tell the parent. ``resume`` continues a child that has finished."""
        ...


@dataclass(frozen=True, kw_only=True)
class _ActiveDelegation:
    call_id_path: tuple[str, ...]
    agent_path: tuple[str, ...]


_event_handler: ContextVar[SubAgentEventHandler | None] = ContextVar(
    "hrns_subagent_event_handler", default=None
)
_deferred_handler: ContextVar[SubAgentDeferredHandler | None] = ContextVar(
    "hrns_subagent_deferred_handler", default=None
)
_lifecycle_handler: ContextVar[SubAgentLifecycle | None] = ContextVar(
    "hrns_subagent_lifecycle_handler", default=None
)
_active_delegation: ContextVar[_ActiveDelegation | None] = ContextVar(
    "hrns_active_delegation", default=None
)

_background_tasks: ContextVar[DelegationTasks | None] = ContextVar(
    "hrns_subagent_background_tasks", default=None
)

_messenger: ContextVar[SubAgentMessenger | None] = ContextVar(
    "hrns_subagent_messenger", default=None
)


@contextmanager
def bind_subagent_messenger(messenger: SubAgentMessenger | None) -> Generator[None, None, None]:
    """Let the agent message its background children in the current async context."""
    token = _messenger.set(messenger)
    try:
        yield
    finally:
        _messenger.reset(token)


@contextmanager
def bind_subagent_tasks(tasks: DelegationTasks | None) -> Generator[None, None, None]:
    """Let delegations in the current async context run in the background, owned by ``tasks``."""
    token = _background_tasks.set(tasks)
    try:
        yield
    finally:
        _background_tasks.reset(token)


async def report_background_delegation(event: DelegationTaskEvent) -> None:
    """Forward a background child's start and end to the lifecycle of the turn that started it.

    The task owner calls this in the child's own context, which still carries that turn's
    handlers after the turn has ended.
    """
    lifecycle = _lifecycle_handler.get()
    active = _active_delegation.get()
    if event.event is not None or lifecycle is None or active is None:
        return
    task = event.task
    tool_call_id = active.call_id_path[0]
    if task.status == "running":
        await lifecycle.on_background(tool_call_id=tool_call_id, task_id=task.id)
        return
    status = {"ok": "completed", "cancelled": "cancelled"}.get(task.outcome or "", "error")
    await lifecycle.on_finish(
        tool_call_id=tool_call_id,
        status=status,
        output=task.output if status == "completed" else None,
        error=task.output if status == "error" else None,
        usage=background_usage.get(),
    )


def outlives_run(workspace: Workspace) -> bool:
    """Whether work may keep using ``workspace`` after the run that started it has ended."""
    return not workspace.attached or isinstance(
        workspace.backend, (LocalWorkspaceBackend, WindowsWorkspaceBackend)
    )


@contextmanager
def bind_subagent_lifecycle(lifecycle: SubAgentLifecycle | None) -> Generator[None, None, None]:
    """Bind per-delegation child session lifecycle callbacks for the current async context."""
    token = _lifecycle_handler.set(lifecycle)
    try:
        yield
    finally:
        _lifecycle_handler.reset(token)


@contextmanager
def bind_subagent_event_handler(
    handler: SubAgentEventHandler | None,
) -> Generator[None, None, None]:
    """Route child subagent stream events to ``handler`` for the current async context."""
    token = _event_handler.set(handler)
    try:
        yield
    finally:
        _event_handler.reset(token)


@contextmanager
def bind_subagent_deferred_handler(
    handler: SubAgentDeferredHandler | None,
) -> Generator[None, None, None]:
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


class _ChildDeferredResolutionCapability(AbstractCapability[AgentDepsT]):
    """Resolve a child subagent's deferred approvals/questions inline when a host handler is bound.

    Attached via ``shared_capabilities`` on the harness ``SubAgents`` capability so
    parallel subagents never wait at a parent deferral barrier when running under ACP,
    while preserving standard ``DeferredToolRequests`` bubbling when no handler is bound.
    """

    async def handle_deferred_tool_calls(
        self,
        ctx: RunContext[AgentDepsT],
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


def _strip_optional_arg(args: dict[str, object], key: str) -> str | None:
    raw = args.get(key)
    if raw is None:
        return None
    if not isinstance(raw, str):
        raise ModelRetry(f"`{key}` must be a string.")
    cleaned = raw.strip()
    return cleaned or None


def _usage_delta(after: RunUsage, before: RunUsage) -> RunUsage | None:
    delta = RunUsage(
        requests=max(0, after.requests - before.requests),
        tool_calls=max(0, after.tool_calls - before.tool_calls),
        input_tokens=max(0, after.input_tokens - before.input_tokens),
        cache_write_tokens=max(0, after.cache_write_tokens - before.cache_write_tokens),
        cache_read_tokens=max(0, after.cache_read_tokens - before.cache_read_tokens),
        input_audio_tokens=max(0, after.input_audio_tokens - before.input_audio_tokens),
        cache_audio_read_tokens=max(
            0, after.cache_audio_read_tokens - before.cache_audio_read_tokens
        ),
        output_tokens=max(0, after.output_tokens - before.output_tokens),
        output_audio_tokens=max(0, after.output_audio_tokens - before.output_audio_tokens),
    )
    if delta.requests == 0 and delta.input_tokens == 0 and delta.output_tokens == 0:
        return None
    return delta


class _DelegationController(AbstractCapability[AgentDepsT]):
    """Manage ``delegate_task`` schema extension, model/effort routing, and call-stack tracking."""

    def __init__(
        self,
        owner: SubAgents[AgentDepsT],
        roles_by_name: Mapping[str, _LoadedRole],
        *,
        tool_name: str = "delegate_task",
    ) -> None:
        self.owner = owner
        self._roles_by_name = dict(roles_by_name)
        self._tool_name = tool_name
        self._toolset = self._build_toolset()

    def _build_toolset(self) -> FunctionToolset[AgentDepsT]:
        toolset = FunctionToolset[AgentDepsT](id="hrns.subagents.models")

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

        async def message_subagent(ctx: RunContext[AgentDepsT], task_id: str, message: str) -> str:
            """Send a message to a background sub-agent you started.

            A running sub-agent reads it before its next step. A finished one continues in the
            background with everything it already knows, and its new result reaches you as a
            `<task_output>` message.

            Args:
                task_id: The task id from the sub-agent's receipt or `<task_output>` message.
                message: What to tell the sub-agent. It does not see your conversation.
            """
            messenger = _messenger.get()
            if messenger is None:
                raise ModelRetry("Sub-agents cannot be messaged in this session.")
            return await messenger(task_id, message, partial(self.resume, ctx))

        toolset.add_function(list_models, name=LIST_MODELS_TOOL_NAME)
        toolset.add_function(message_subagent, name=MESSAGE_SUBAGENT_TOOL_NAME)
        return toolset

    def get_toolset(self) -> AbstractToolset[AgentDepsT]:
        return self._toolset

    def get_instructions(self) -> Callable[[RunContext[AgentDepsT]], str | None]:
        def instructions(ctx: RunContext[AgentDepsT]) -> str | None:
            if _active_delegation.get() is not None:
                return None
            parts = [
                f"Do not spawn sub-agents with `{self._tool_name}` unless the user, AGENTS.md, "
                "or a skill explicitly asks for delegation, or the work genuinely needs isolated "
                "parallel investigation; a sub-agent starts from a fresh context and re-explores "
                "the repository, multiplying latency and cost."
            ]
            if _background_tasks.get() is not None and outlives_run(ctx.workspace):
                parts.append(
                    f"`{self._tool_name}` runs the sub-agent in the background by default: it "
                    "returns a receipt at once and you can continue with other work. The result "
                    "reaches you by itself as a `<task_output>` message, even after you have "
                    "ended your turn, so do not poll or sleep. When nothing else is left to do, "
                    "tell the user what is running and end your turn. Pass `background: false` "
                    "when your next step needs the result. Sub-agents share your working tree: "
                    "do not edit files that a running sub-agent was asked to change."
                )
                if _messenger.get() is not None:
                    parts.append(
                        f"Use `{MESSAGE_SUBAGENT_TOOL_NAME}` to correct a running background "
                        "sub-agent or to continue a finished one; it keeps its context, so prefer "
                        "this over a new sub-agent for follow-up work. The user can message "
                        "sub-agents too, and their messages are quoted with the result."
                    )
            if _model_context.get() is not None:
                parts.append(
                    f"When delegating on a different model or reasoning effort, pass optional "
                    f"`model` (a configured `provider:model` id) and/or `effort` to "
                    f"`{self._tool_name}`. Call `{LIST_MODELS_TOOL_NAME}` first if you need to "
                    "check which models and effort levels are configured. Omit both to inherit "
                    "your current model and effort (or the role's configured default)."
                )
            return " ".join(parts)

        return instructions

    async def prepare_tools(
        self,
        ctx: RunContext[AgentDepsT],
        tool_defs: list[ToolDefinition],
    ) -> list[ToolDefinition]:
        in_child = _active_delegation.get() is not None
        has_model_context = not in_child and _model_context.get() is not None
        can_background = _background_tasks.get() is not None and outlives_run(ctx.workspace)
        updated: list[ToolDefinition] = []
        for tool_def in tool_defs:
            if tool_def.name == LIST_MODELS_TOOL_NAME:
                if has_model_context:
                    updated.append(tool_def)
                continue
            if tool_def.name == MESSAGE_SUBAGENT_TOOL_NAME:
                if can_background and not in_child and _messenger.get() is not None:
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
                    tool_def = replace(tool_def, parameters_json_schema=schema)
                if can_background:
                    schema = {**tool_def.parameters_json_schema}
                    schema["properties"] = {
                        **schema.get("properties", {}),
                        "background": {
                            "type": "boolean",
                            "default": True,
                            "description": (
                                "Whether to return a receipt at once and deliver the result later "
                                "as a message. Pass false to wait for the result. Calls from a "
                                "script and calls with `output_schema` always wait."
                            ),
                        },
                    }
                    tool_def = replace(tool_def, parameters_json_schema=schema)
            updated.append(tool_def)
        return updated

    async def before_tool_validate(
        self,
        ctx: RunContext[AgentDepsT],
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: str | dict[str, object],
    ) -> str | dict[str, object]:
        if call.tool_name != self._tool_name:
            return args
        # Strip HRNS-owned arguments so the Harness tool's strict schema validator
        # accepts the call; wrap_tool_execute reads the raw fields back from `call.args_as_dict()`.
        raw_dict = (
            args
            if isinstance(args, dict)
            else call.args_as_dict()
            if isinstance(args, str)
            else None
        )
        if raw_dict is None or not (_DELEGATE_EXTRA_ARGS & raw_dict.keys()):
            return args
        return {key: value for key, value in raw_dict.items() if key not in _DELEGATE_EXTRA_ARGS}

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
        return await self._delegate(ctx, call=call, args=args, handler=handler)

    async def resume(self, ctx: RunContext[AgentDepsT], continuation: SubAgentContinuation) -> None:
        """Continue a finished background child of the session that ``ctx`` runs for."""
        args: dict[str, object] = {
            "agent_name": continuation.agent_name,
            "task": continuation.prompt,
        }
        call = ToolCallPart(
            self._tool_name,
            {**args, "model": continuation.model_id, "effort": continuation.effort},
            tool_call_id=continuation.tool_call_id,
        )
        # No tool name: with one, Harness would record its telemetry as the capability of `ctx`,
        # which is not the one that owns the delegation tool.
        call_ctx = replace(ctx, tool_name=None, tool_call_id=call.tool_call_id)

        async def delegate(args: dict[str, object]) -> object:
            return await self.owner.call_delegate(call_ctx, args)

        await self._delegate(
            call_ctx, call=call, args=args, handler=delegate, resume=continuation.task_id
        )

    async def _delegate(
        self,
        ctx: RunContext[AgentDepsT],
        *,
        call: ToolCallPart,
        args: dict[str, object],
        handler: Callable[[dict[str, object]], Awaitable[object]],
        resume: str | None = None,
    ) -> object:
        """Run a delegation, or continue the background task ``resume``."""
        raw_agent = args.get("agent_name")
        agent_name = raw_agent if isinstance(raw_agent, str) and raw_agent else ""
        raw_task = args.get("task")
        task_text = raw_task if isinstance(raw_task, str) else ""
        raw_call_args = call.args_as_dict()
        output = compile_output_schema(
            raw_call_args.get("output_schema"), ctx.run_id, call.tool_call_id
        )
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
        requested_background = raw_call_args.get("background", True)
        if not isinstance(requested_background, bool):
            raise ModelRetry("`background` must be a boolean.")
        tasks = (
            _background_tasks.get()
            if requested_background
            and current is None
            and output is None
            and current_code_script() is None
            and outlives_run(ctx.workspace)
            else None
        )
        if resume is not None and tasks is None:
            raise ModelRetry("Sub-agents cannot run in the background in this session.")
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
        output_token = requested_output.set(output)
        usage_token = background_usage.set(RunUsage() if tasks is not None else None)
        model_ctx_token = (
            _model_context.set(next_model_ctx) if next_model_ctx is not model_ctx else None
        )
        lifecycle = _lifecycle_handler.get()
        info = next((item for item in self.owner.metadata() if item.id == agent_name), None)
        effective_model_id = (
            child_override.model_id
            if child_override is not None and child_override.model_id is not None
            else (model_ctx.current_model_id if model_ctx is not None else None)
        )
        effective_effort = (
            child_override.effective_effort
            if child_override is not None and child_override.effective_effort is not None
            else (_current_effort(model_ctx) if model_ctx is not None else None)
        )

        try:
            if lifecycle is None or current is not None:
                return await handler(args)
            usage_before = RunUsage(
                requests=ctx.usage.requests,
                tool_calls=ctx.usage.tool_calls,
                input_tokens=ctx.usage.input_tokens,
                cache_write_tokens=ctx.usage.cache_write_tokens,
                cache_read_tokens=ctx.usage.cache_read_tokens,
                input_audio_tokens=ctx.usage.input_audio_tokens,
                cache_audio_read_tokens=ctx.usage.cache_audio_read_tokens,
                output_tokens=ctx.usage.output_tokens,
                output_audio_tokens=ctx.usage.output_audio_tokens,
            )

            # Hold child execution until `lifecycle.on_start` finishes emitting
            # `subagent_update`, `ToolCallContentSession`, and the initial `session_message`.
            ready = asyncio.Event()

            async def run_child() -> object:
                await ready.wait()
                if tasks is None:
                    return await handler(args)
                with tasks.bind():
                    return await handler({**args, "background": True, "resume": resume})

            child_task: asyncio.Task[object] = asyncio.create_task(run_child())
            try:
                await lifecycle.on_start(
                    call=call,
                    agent_name=agent_name,
                    task=task_text,
                    description=info.description if info is not None and info.description else None,
                    model_id=effective_model_id,
                    effort=effective_effort,
                    cancel_task=child_task,
                )
            except BaseException:
                child_task.cancel()
                await asyncio.gather(child_task, return_exceptions=True)
                raise
            ready.set()

            try:
                result = await child_task
            except asyncio.CancelledError:
                if tasks is not None and child_task.done() and not child_task.cancelled():
                    # The child was handed over before this call was cancelled, and reports its
                    # own end.
                    raise
                current_task = asyncio.current_task()
                parent_cancelling = current_task is not None and current_task.cancelling() > 0
                if parent_cancelling:
                    child_task.cancel()
                    await asyncio.gather(child_task, return_exceptions=True)
                    await lifecycle.on_finish(
                        tool_call_id=call.tool_call_id,
                        status="cancelled",
                        output=None,
                        error=None,
                        usage=_usage_delta(ctx.usage, usage_before),
                    )
                    raise
                await lifecycle.on_finish(
                    tool_call_id=call.tool_call_id,
                    status="cancelled",
                    output=None,
                    error=None,
                    usage=_usage_delta(ctx.usage, usage_before),
                )
                message = f"Subagent '{agent_name or 'subagent'}' was cancelled by the user."
                if output is not None:
                    raise ToolFailed(message) from None
                return message
            except BaseException as exc:
                await lifecycle.on_finish(
                    tool_call_id=call.tool_call_id,
                    status="error",
                    output=None,
                    error=str(exc) or type(exc).__name__,
                    usage=_usage_delta(ctx.usage, usage_before),
                )
                raise
            else:
                if tasks is not None:
                    # The receipt. `report_background_delegation` finishes the child.
                    return result
                await lifecycle.on_finish(
                    tool_call_id=call.tool_call_id,
                    status="completed",
                    output=result,
                    error=None,
                    usage=_usage_delta(ctx.usage, usage_before),
                )
                return result
        finally:
            if model_ctx_token is not None:
                _model_context.reset(model_ctx_token)
            _child_model_override.reset(override_token)
            requested_output.reset(output_token)
            background_usage.reset(usage_token)
            _active_delegation.reset(delegation_token)


class SubAgents(CombinedCapability[AgentDepsT]):
    """Subagent delegation with project/user discovery and a host-facing catalog."""

    folders: tuple[Path, ...]
    cwd: Path
    include_self: bool

    def __init__(
        self,
        folders: Sequence[str | Path] = (),
        *,
        cwd: str | Path = ".",
        agents: Sequence[SubAgent[AgentDepsT]] = (),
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
        disk_agents: list[SubAgent[AgentDepsT]] = [
            _build_role_agent(role, approval=approval)
            for role in self._roles
            if role.name not in explicit_names
        ]
        all_agents = [*agents, *disk_agents]
        roles_by_name = {role.name: role for role in self._roles if role.name not in explicit_names}
        self._catalog: tuple[SubAgentInfo, ...] = self._build_catalog(agents, self._roles)
        self._inner = StructuredSubAgents[AgentDepsT](
            agents=all_agents,
            include_self=include_self,
            max_depth=_SINGLE_LEVEL_MAX_DEPTH,
            tool_name=tool_name,
            forward_deferred_calls=True,
            event_stream_handler=_dispatch_child_stream,
            shared_capabilities=[
                report_tool_errors(),
                _ChildModelRoutingCapability[AgentDepsT](),
                _ChildDeferredResolutionCapability[AgentDepsT](),
                DynamicCapability[AgentDepsT](code_mode_for_run, id="hrns.child_code_mode"),
            ],
        )
        self._controller = _DelegationController[AgentDepsT](
            owner=self, roles_by_name=roles_by_name, tool_name=tool_name
        )
        super().__init__([self._controller, self._inner])

    @staticmethod
    def _build_catalog(
        explicit: Sequence[SubAgent[AgentDepsT]], roles: Sequence[_LoadedRole]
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

    async def resume(self, ctx: RunContext[AgentDepsT], continuation: SubAgentContinuation) -> None:
        """Continue a finished background child, which keeps its history, with a new prompt.

        ``ctx`` belongs to a run of the main agent. Raises ``ModelRetry`` if the child cannot
        continue.
        """
        await self._controller.resume(ctx, continuation)

    async def call_delegate(self, ctx: RunContext[AgentDepsT], args: dict[str, object]) -> object:
        """Call the Harness delegation tool, also when Code Mode hides it from the model."""
        return await self._inner.call_delegate(ctx, args)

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
    ) -> SubAgents[AgentDepsT] | None:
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


def find_subagents(
    agent: AbstractAgent[AgentDepsT, OutputDataT],
    extra_capabilities: Sequence[AbstractCapability[AgentDepsT]] = (),
) -> SubAgents[AgentDepsT] | None:
    """The first :class:`SubAgents` capability on an agent or its session capabilities."""
    pending: list[AbstractCapability[AgentDepsT]] = [agent.root_capability, *extra_capabilities]
    while pending:
        capability = pending.pop()
        if isinstance(capability, SubAgents):
            return capability
        if isinstance(capability, _DelegationController):
            return capability.owner
        if isinstance(capability, CombinedCapability):
            pending.extend(capability.capabilities)
    return None
