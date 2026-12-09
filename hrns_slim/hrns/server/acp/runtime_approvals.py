"""Tool approval and ask_user elicitation bridging for SessionRuntime."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable, Hashable, Sequence
from typing import TYPE_CHECKING, Generic, TypeVar

import acp
from acp import schema
from acp.interfaces import Client
from pydantic_ai import DeferredToolRequests, DeferredToolResults, ToolDenied
from pydantic_ai.messages import ToolCallPart
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import (
    AbstractToolset,
    AgentToolset,
    FunctionToolset,
)
from pydantic_ai_harness.ask_user import AskUserRequest as HarnessAskUserRequest

from ..code_mode import current_code_script
from . import updates
from .code_display import script_call_details
from .elicitation import (
    ASK_USER_UNAVAILABLE,
    ask_user_message,
    ask_user_response,
    ask_user_tool_result,
    build_ask_user_schema,
)
from .permission import (
    READ_ONLY_TOOL_KINDS,
    PermissionPolicy,
    ToolCallPermission,
    default_permission_scope,
)
from .runtime_subagents import ActiveSubagentSession
from .runtime_types import _ASK_USER_TOOL, _ToolCallFields, _TurnCancelled, _TurnState
from .serialize import bounded_jsonable
from .session import AcpSessionConfig, SessionState

if TYPE_CHECKING:
    from .runtime import SessionRuntime

_logger = logging.getLogger(__name__)
_InteractionT = TypeVar("_InteractionT")


class SessionApprovalsController(Generic[AgentDepsT, OutputDataT]):
    """Resolves deferred tool approvals and ``ask_user_question`` elicitations."""

    def __init__(
        self,
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
        *,
        permission_policy: PermissionPolicy,
    ) -> None:
        self._runtime = runtime
        self._permission_policy = permission_policy

    async def _await_interaction(
        self,
        operation: Callable[[Client], Awaitable[_InteractionT]],
        *,
        child: ActiveSubagentSession | None = None,
    ) -> _InteractionT:
        """Mark the session (and optional child) as waiting while blocked on a human response."""
        async with self._runtime.interactions.lock:
            return await self._await_interaction_locked(operation, child=child)

    async def _await_interaction_locked(
        self,
        operation: Callable[[Client], Awaitable[_InteractionT]],
        *,
        child: ActiveSubagentSession | None = None,
    ) -> _InteractionT:
        registry = self._runtime.active_subagents if child is not None else None
        if self._runtime.interactions.begin_wait():
            self._runtime.on_state()
        if registry is not None and child is not None:
            await registry.set_waiting(child, True)
        try:
            return await self._runtime.interactions.request(operation)
        finally:
            if registry is not None and child is not None:
                await registry.set_waiting(child, False)
            if self._runtime.interactions.end_wait():
                self._runtime.on_state()

    @staticmethod
    def _auto_approved_by_mode(state: SessionState[AgentDepsT], fields: _ToolCallFields) -> bool:
        if state.permission_mode == "all":
            return True
        if state.permission_mode == "reads":
            return fields.kind in READ_ONLY_TOOL_KINDS
        return False

    async def resolve_approvals(
        self, turn: _TurnState, state: SessionState[AgentDepsT], requests: DeferredToolRequests
    ) -> DeferredToolResults:
        return await self._resolve_deferred_for_session(turn, state, requests, child=None)

    async def resolve_subagent_deferred(
        self,
        turn: _TurnState,
        state: SessionState[AgentDepsT],
        call_id_path: tuple[str, ...],
        requests: DeferredToolRequests,
    ) -> DeferredToolResults:
        """Resolve one child subagent's deferred tool calls on its own ACP child session."""
        root_call_id = call_id_path[0] if call_id_path else None
        registry = self._runtime.active_subagents
        child = (
            registry.by_tool_call(root_call_id)
            if registry is not None and root_call_id is not None
            else None
        )
        return await self._resolve_deferred_for_session(turn, state, requests, child=child)

    async def _resolve_deferred_for_session(
        self,
        turn: _TurnState,
        state: SessionState[AgentDepsT],
        requests: DeferredToolRequests,
        *,
        child: ActiveSubagentSession | None,
    ) -> DeferredToolResults:
        results = DeferredToolResults()
        target_session_id = child.session_id if child is not None else turn.session_id
        started = child.started if child is not None else turn.started
        denied = child.denied if child is not None else turn.denied
        announced_status = child.announced_status if child is not None else turn.announced_status
        target_cwd = child.cwd if child is not None else turn.cwd
        can_prompt_child = child is None or self._runtime.delivery.supports_subagent_sessions()

        if requests.calls:
            results.calls.update(
                await self._resolve_calls(
                    turn,
                    requests.calls,
                    target_session_id=target_session_id,
                    started=started,
                    child=child,
                    can_prompt=can_prompt_child,
                )
            )
        for call in requests.approvals:
            script = current_code_script()
            fields = self._runtime.events.tool_call_fields(call, target_cwd, default_kind="execute")
            script_meta: dict[str, object] | None = None
            if script is not None:
                excerpt, script_meta = script_call_details(script, call)
                if excerpt:
                    fields = _ToolCallFields(
                        title=fields.title,
                        name=fields.name,
                        kind=fields.kind,
                        content=[*(fields.content or ()), *excerpt],
                        locations=fields.locations,
                    )
                if call.tool_call_id not in started:
                    turn.code_calls.setdefault((target_session_id, script.tool_call_id), set()).add(
                        call.tool_call_id
                    )
                    update = updates.start_tool_call(
                        tool_call_id=call.tool_call_id,
                        title=fields.title,
                        name=fields.name,
                        kind=fields.kind,
                        status="pending",
                        content=fields.content,
                        locations=fields.locations,
                        raw_input=bounded_jsonable(call.args),
                        meta=script_meta,
                    )
                    started.add(call.tool_call_id)
                    announced_status[call.tool_call_id] = "pending"
                    if child is None:
                        await self._runtime.send_update(turn, update)
                    else:
                        await self._runtime.send_child_update(turn, child.session_id, update)
            scope = self._permission_policy(
                ToolCallPermission(
                    tool_name=call.tool_name,
                    tool_call_id=call.tool_call_id,
                    args=call.args_as_dict(),
                )
            )
            if scope in state.always_allow:
                results.approvals[call.tool_call_id] = True
                if (
                    call.tool_call_id in started
                    and announced_status.get(call.tool_call_id) != "in_progress"
                ):
                    await self._update_tool_status(
                        turn, call.tool_call_id, "in_progress", child=child
                    )
                continue
            if scope in state.always_reject:
                results.approvals[call.tool_call_id] = ToolDenied("Rejected by the client.")
                denied.add(call.tool_call_id)
                continue
            if self._auto_approved_by_mode(state, fields):
                results.approvals[call.tool_call_id] = True
                if (
                    call.tool_call_id in started
                    and announced_status.get(call.tool_call_id) != "in_progress"
                ):
                    await self._update_tool_status(
                        turn, call.tool_call_id, "in_progress", child=child
                    )
                continue
            if not can_prompt_child:
                results.approvals[call.tool_call_id] = ToolDenied(
                    "Client does not support ACP subagent sessions for interactive tool approval."
                )
                denied.add(call.tool_call_id)
                continue
            if (
                call.tool_call_id in started
                and announced_status.get(call.tool_call_id) == "in_progress"
                and (child is not None or call.tool_name not in turn.known_non_approval_names)
            ):
                await self._update_tool_status(turn, call.tool_call_id, "pending", child=child)
            decision = await self._request_permission(
                state,
                call,
                scope,
                fields,
                session_id=target_session_id,
                child=child,
                meta=script_meta,
            )
            results.approvals[call.tool_call_id] = decision
            if isinstance(decision, ToolDenied):
                denied.add(call.tool_call_id)
            elif call.tool_call_id in started:
                await self._update_tool_status(turn, call.tool_call_id, "in_progress", child=child)
        return results

    async def _update_tool_status(
        self,
        turn: _TurnState,
        tool_call_id: str,
        status: schema.ToolCallStatus,
        *,
        child: ActiveSubagentSession | None = None,
    ) -> None:
        update = updates.update_tool_call(tool_call_id=tool_call_id, status=status)
        if child is not None:
            child.announced_status[tool_call_id] = status
            await self._runtime.send_child_update(turn, child.session_id, update)
        else:
            turn.announced_status[tool_call_id] = status
            await self._runtime.send_update(turn, update)

    def _static_toolsets(
        self, config: AcpSessionConfig[AgentDepsT]
    ) -> list[AbstractToolset[AgentDepsT]]:
        toolsets: list[AbstractToolset[AgentDepsT]] = [
            *self._runtime.agent.toolsets,
            *(config.toolsets or []),
        ]
        for capability in config.capabilities or ():
            contributed: AgentToolset[AgentDepsT] | None = capability.get_toolset()
            if isinstance(contributed, AbstractToolset):
                toolsets.append(contributed)
        return toolsets

    def approval_tool_names(self, config: AcpSessionConfig[AgentDepsT]) -> frozenset[str]:
        names: set[str] = set()
        for toolset in self._static_toolsets(config):
            if isinstance(toolset, FunctionToolset):
                names.update(name for name, tool in toolset.tools.items() if tool.requires_approval)
        return frozenset(names)

    def known_non_approval_names(self, config: AcpSessionConfig[AgentDepsT]) -> frozenset[str]:
        names: set[str] = set()
        for toolset in self._static_toolsets(config):
            if isinstance(toolset, FunctionToolset):
                names.update(
                    name for name, tool in toolset.tools.items() if not tool.requires_approval
                )
        return frozenset(names)

    async def _resolve_calls(
        self,
        turn: _TurnState,
        calls: Sequence[ToolCallPart],
        *,
        target_session_id: str,
        started: set[str],
        child: ActiveSubagentSession | None,
        can_prompt: bool,
    ) -> dict[str, object]:
        """Answer deferred tool calls the adapter knows how to service."""
        resolved: dict[str, object] = {}
        for call in calls:
            if call.tool_name != _ASK_USER_TOOL:
                raise acp.RequestError.internal_error(
                    {
                        "reason": "external tool execution is not supported by the ACP adapter",
                        "tools": sorted({call.tool_name for call in calls}),
                    }
                )
            resolved[call.tool_call_id] = await self._ask_user(
                turn,
                call,
                target_session_id=target_session_id,
                announced=call.tool_call_id in started,
                child=child,
                can_prompt=can_prompt,
            )
        return resolved

    async def _ask_user(
        self,
        turn: _TurnState,
        call: ToolCallPart,
        *,
        target_session_id: str,
        announced: bool,
        child: ActiveSubagentSession | None,
        can_prompt: bool,
    ) -> object:
        """Put one ``ask_user_question`` call to the client as a form elicitation."""
        if not can_prompt:
            return ASK_USER_UNAVAILABLE
        request = HarnessAskUserRequest.from_tool_call(call)
        elicitation_tool_call_id: str | None = call.tool_call_id if announced else None
        message = ask_user_message(request.questions)

        if announced:
            await self._update_tool_status(turn, call.tool_call_id, "pending", child=child)
        try:

            async def ask(conn: Client) -> schema.CreateElicitationResponse:
                if not self._runtime.delivery.supports_form_elicitation():
                    raise acp.RequestError.method_not_found("elicitation/create")
                return await conn.create_elicitation(
                    message=message,
                    mode=schema.ElicitationFormSessionMode(
                        session_id=target_session_id,
                        tool_call_id=elicitation_tool_call_id,
                        requested_schema=build_ask_user_schema(request.questions),
                    ),
                )

            response = await self._await_interaction(ask, child=child)
        except acp.RequestError as exc:
            _logger.info("client rejected an ask-user elicitation: %s", exc)
            if announced:
                await self._update_tool_status(turn, call.tool_call_id, "in_progress", child=child)
            return ASK_USER_UNAVAILABLE
        return ask_user_tool_result(request, ask_user_response(response, request))

    async def _request_permission(
        self,
        state: SessionState[AgentDepsT],
        call: ToolCallPart,
        scope: Hashable,
        fields: _ToolCallFields,
        *,
        session_id: str,
        child: ActiveSubagentSession | None,
        meta: dict[str, object] | None = None,
    ) -> bool | ToolDenied:
        scope_label = (
            "this exact call"
            if self._permission_policy is default_permission_scope
            else "in this session"
        )

        async def ask(conn: Client) -> schema.RequestPermissionResponse:
            return await conn.request_permission(
                session_id=session_id,
                tool_call=schema.ToolCallUpdate(
                    tool_call_id=call.tool_call_id,
                    title=fields.title,
                    name=fields.name,
                    kind=fields.kind,
                    status="pending",
                    content=fields.content,
                    locations=fields.locations,
                    raw_input=bounded_jsonable(call.args),
                    field_meta=meta,
                ),
                options=[
                    schema.PermissionOption(
                        kind="allow_once", name="Allow", option_id="allow_once"
                    ),
                    schema.PermissionOption(
                        kind="allow_always",
                        name=f"Always allow {scope_label}",
                        option_id="allow_always",
                    ),
                    schema.PermissionOption(
                        kind="reject_once", name="Reject", option_id="reject_once"
                    ),
                    schema.PermissionOption(
                        kind="reject_always",
                        name=f"Always reject {scope_label}",
                        option_id="reject_always",
                    ),
                ],
            )

        async with self._runtime.interactions.lock:
            if scope in state.always_allow:
                return True
            if scope in state.always_reject:
                return ToolDenied("Rejected by the client.")
            if self._auto_approved_by_mode(state, fields):
                return True
            if meta is not None:
                # The client links this approval to the parent script's tool-call update.
                await self._runtime.delivery.flush()
            response = await self._await_interaction_locked(ask, child=child)
            outcome = response.outcome
            if isinstance(outcome, schema.DeniedOutcome):
                if child is not None:
                    return ToolDenied("Permission prompt cancelled by the client.")
                raise _TurnCancelled
            if outcome.option_id == "allow_always":
                state.always_allow.add(scope)
            elif outcome.option_id == "reject_always":
                state.always_reject.add(scope)
            if outcome.option_id in ("allow_once", "allow_always"):
                return True
            return ToolDenied("Rejected by the client.")
