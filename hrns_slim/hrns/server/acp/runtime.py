"""Session-owned native execution, transcript rendering, and model configuration."""

from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import AsyncIterable, Callable, Sequence
from dataclasses import replace
from decimal import Decimal
from typing import Generic
from uuid import uuid4

import anyio
from acp import schema
from acp.interfaces import Client
from pydantic_ai import (
    Agent,
    DeferredToolRequests,
    DeferredToolResults,
    RunCancelled,
    UsageLimitExceeded,
    capture_run_messages,
)
from pydantic_ai.agent import AbstractAgent, ModelRequestNode
from pydantic_ai.capabilities import AgentNode, Hooks
from pydantic_ai.exceptions import ModelConnectionError
from pydantic_ai.messages import (
    INTERRUPTED_TOOL_RETURN_CONTENT,
    AgentStreamEvent,
    FunctionToolCallEvent,
    FunctionToolResultEvent,
    ModelMessage,
    ModelRequest,
    ModelResponse,
    OutputToolCallEvent,
    ToolReturnPart,
    UserContent,
    UserPromptPart,
    repair_messages,
)
from pydantic_ai.output import OutputDataT, OutputSpec
from pydantic_ai.run import AgentRunResultEvent
from pydantic_ai.tools import AgentDepsT, RunContext
from pydantic_ai.toolsets import AbstractToolset, CombinedToolset, DynamicToolset
from pydantic_ai.usage import RunUsage, UsageLimits
from pydantic_ai_harness.sub_agents import DelegationReports

from hrns.server.capabilities import (
    CompactionLifecycleEvent,
    PlanStore,
    SubAgentModelContext,
    SubAgents,
    bind_invoked_skills,
    bind_plan_store,
    bind_session_title,
    bind_subagent_deferred_handler,
    bind_subagent_event_handler,
    bind_subagent_lifecycle,
    bind_subagent_model_context,
    bind_subagent_tasks,
    find_skills,
    find_subagents,
)
from hrns.shared.acp_mcp import AcpChannel, McpOverAcpCaller
from hrns.shared.config import PermissionMode

from ..code_mode import (
    RUN_WORKFLOW_TOOL_NAME,
    bind_code_mode,
    code_mode_for_run,
    code_script_tracking,
    current_code_script,
)
from ..models import ModelResolver, merge_settings
from . import updates
from .content import PromptContentBlock, prompt_blocks_to_user_content
from .interactions import Interactions
from .permission import (
    DEFAULT_PERMISSION_MODES,
    PermissionPolicy,
    default_permission_scope,
    validate_permission_modes,
)
from .presentation import ToolCallPresenter, default_coding_presenter
from .runtime_approvals import SessionApprovalsController
from .runtime_background import SessionSubagentsController
from .runtime_commands import SessionCommandsController
from .runtime_config import SessionConfigController
from .runtime_delivery import SessionDelivery
from .runtime_events import SessionEventEmitter
from .runtime_types import (
    _MODEL_CONFIG_ID,
    SKILLS_META_KEY,
    SUBAGENTS_META_KEY,
    ConfigOptions,
    RunObserver,
    SteeringPrompt,
    _accumulate_captured_usage,
    _committable_history,
    _finish_reason_to_stop_reason,
    _last_response,
    _slice_stored_session_at_cursor,
    _to_acp_usage,
    _trim_incomplete_tail,
    _TurnCancelled,
    _TurnState,
    _usage_limit_stop_reason,
)
from .serialize import jsonable
from .session import (
    AcpSessionConfig,
    AttachmentConfigFunc,
    McpServers,
    SessionState,
    SessionUpdate,
    StoredCursor,
)
from .store import (
    SessionPersistence,
    StoredSession,
    normalize_title,
    title_from_updates,
)

__all__ = [
    "_MODEL_CONFIG_ID",
    "ConfigOptions",
    "RunObserver",
    "SKILLS_META_KEY",
    "SUBAGENTS_META_KEY",
    "SessionRuntime",
    "SteeringPrompt",
]

_logger = logging.getLogger(__name__)


class SessionRuntime(Generic[AgentDepsT, OutputDataT]):
    """Execute one conversation independently of transport request tasks."""

    def __init__(
        self,
        agent: AbstractAgent[AgentDepsT, OutputDataT],
        *,
        attachment_config: AttachmentConfigFunc[AgentDepsT] | None = None,
        agent_id: str = "agent",
        permission_policy: PermissionPolicy | None = None,
        permission_modes: Sequence[PermissionMode] | None = None,
        tool_presenter: ToolCallPresenter | None = None,
        session_store: SessionPersistence,
        model_resolver: ModelResolver | None = None,
        usage_limits: UsageLimits | None = None,
    ) -> None:
        self._agent = agent
        self.last_output: OutputDataT | None = None
        self.workflow_invoked = False
        self.agent_id = agent_id
        self.observer: RunObserver | None = None
        self.on_state: Callable[[], None] = lambda: None
        self.take_steering: Callable[[], tuple[SteeringPrompt, ...]] = lambda: ()
        self.live_updates: list[SessionUpdate] = []
        self.live_subagent_updates: dict[str, list[SessionUpdate]] = {}
        self.live_cursors: list[StoredCursor] = []
        self._live_history: list[ModelMessage] | None = None
        self._live_history_fallback: list[ModelMessage] | None = None
        self.interactions = Interactions()
        self._session_store = session_store
        self._persist_lock = asyncio.Lock()
        self._state: SessionState[AgentDepsT] | None = None
        #: The session title the attached client has been told (explicit or derived).
        self._title: str | None = None

        resolved_permission_modes = (
            DEFAULT_PERMISSION_MODES
            if permission_modes is None
            else validate_permission_modes(permission_modes)
        )
        self.delivery = SessionDelivery(self, attachment_config=attachment_config)
        self.events = SessionEventEmitter(
            self,
            tool_presenter=tool_presenter or default_coding_presenter,
        )
        self.config = SessionConfigController(
            self,
            model_resolver=model_resolver,
            permission_modes=resolved_permission_modes,
            skills=find_skills(agent),
        )
        self.approvals = SessionApprovalsController(
            self,
            permission_policy=permission_policy or default_permission_scope,
        )
        self.commands = SessionCommandsController(self)
        self.subagents = SessionSubagentsController(
            self,
            usage_limits=(
                usage_limits if usage_limits is not None else UsageLimits(request_limit=None)
            ),
        )

    @property
    def agent(self) -> AbstractAgent[AgentDepsT, OutputDataT]:
        return self._agent

    @property
    def attached_client(self) -> Client | None:
        return self.delivery.conn

    @property
    def title(self) -> str | None:
        return self._title

    @property
    def maybe_state(self) -> SessionState[AgentDepsT] | None:
        return self._state

    def active_subagents_capability(self) -> SubAgents[AgentDepsT] | None:
        extra = (
            self._state.config.capabilities
            if self._state is not None and self._state.config.capabilities
            else ()
        )
        return find_subagents(self._agent, extra)

    async def create(self, session_id: str, cwd: str, config: AcpSessionConfig[AgentDepsT]) -> None:
        choices = self.config.model_choices()
        self._state = SessionState(
            session_id=session_id,
            config=config,
            cwd=cwd,
            model=choices[0].model_id if choices else None,
            code_mode=bool(config.code_mode_default),
        )
        await self.persist(self.state)

    async def restore(
        self,
        session_id: str,
        stored: StoredSession,
        config: AcpSessionConfig[AgentDepsT],
        *,
        persist: bool = False,
    ) -> None:
        self._state = SessionState(
            session_id=session_id,
            config=config,
            cwd=stored.cwd,
            history=list(stored.messages),
            transcript=list(stored.updates),
            subagent_updates={
                child_id: list(items) for child_id, items in stored.subagent_updates.items()
            },
            cursors=list(stored.cursors),
            model=stored.model,
            setting_selections=dict(stored.setting_selections),
            permission_mode=stored.permission_mode,
            code_mode=stored.code_mode,
            plan=PlanStore(items=stored.plan),
            invoked_skills=set(stored.skills),
            title=stored.title,
            cost=stored.cost,
        )
        self._title = self.state.title or title_from_updates(self.state.transcript)
        model_changed = self.config.reconcile_model(self.state)
        settings_changed = self.config.reconcile_setting_selections(self.state)
        permissions_changed = self.config.reconcile_permission_mode(self.state)
        subagents_lost = self.subagents.finish_lost(self.state)
        if persist:
            await self._save(self.state)
        elif model_changed or settings_changed or permissions_changed or subagents_lost:
            await self.persist(self.state)

    @staticmethod
    def _snapshot(state: SessionState[AgentDepsT]) -> StoredSession:
        return StoredSession(
            cwd=state.cwd,
            messages=list(state.history),
            updates=list(state.transcript),
            subagent_updates={
                child_id: list(items) for child_id, items in state.subagent_updates.items()
            },
            cursors=list(state.cursors),
            model=state.model,
            setting_selections=dict(state.setting_selections),
            permission_mode=state.permission_mode,
            code_mode=state.code_mode,
            plan=state.plan.items,
            skills=tuple(sorted(state.invoked_skills)),
            title=state.title,
            cost=state.cost,
        )

    def snapshot(self) -> StoredSession:
        """Return a detached copy of this session's committed state."""
        return self._snapshot(self.state)

    def _clear_live_history(self) -> None:
        self._live_history = None
        self._live_history_fallback = None
        self.live_cursors = []

    def _live_turn_messages(self) -> list[ModelMessage] | None:
        """Return the active turn's live message buffer, or ``None`` when idle.

        ``capture_run_messages()`` starts as an empty list until the run records its
        first message; while it is empty, fall back to ``_live_history_fallback``
        (which holds the prompt or previous deferred-pause history).
        """
        if self._live_history:
            return self._live_history
        return self._live_history_fallback

    async def _emit_cursor(
        self,
        turn: _TurnState,
        *,
        anchor: updates.CursorAnchor,
        history_len: int,
        transcript_len: int,
        forkable: bool = True,
    ) -> StoredCursor:
        cursor = StoredCursor(
            cursor_id=f"cur_{uuid4().hex}",
            anchor=anchor,
            history_len=history_len,
            transcript_len=transcript_len,
            forkable=forkable,
        )
        turn.cursors.append(cursor)
        if self.delivery.supports_cursors():
            await self.deliver_update(
                updates.update_cursor(
                    cursor.cursor_id,
                    anchor=cursor.anchor,
                    forkable=cursor.forkable,
                )
            )
        return cursor

    async def invalidate_cursors(self, turn: _TurnState | None = None) -> None:
        """Mark all existing cursors non-forkable after history rewriting (e.g. compaction)."""
        state = self.state
        invalidated: list[str] = []
        updated_state: list[StoredCursor] = []
        for cursor in state.cursors:
            if cursor.forkable:
                invalidated.append(cursor.cursor_id)
                updated_state.append(replace(cursor, forkable=False))
            else:
                updated_state.append(cursor)
        state.cursors = updated_state
        if turn is not None:
            updated_turn: list[StoredCursor] = []
            for cursor in turn.cursors:
                if cursor.forkable:
                    invalidated.append(cursor.cursor_id)
                    updated_turn.append(replace(cursor, forkable=False))
                else:
                    updated_turn.append(cursor)
            turn.cursors[:] = updated_turn
        if self.delivery.supports_cursors():
            for cursor_id in invalidated:
                await self.deliver_update(
                    updates.update_cursor(cursor_id, anchor=None, forkable=False)
                )

    def fork_snapshot(self, *, cursor_id: str | None = None) -> StoredSession:
        """Return a detached copy of this session's state for ``session/fork``.

        When ``cursor_id`` is ``None``, forks the whole session (including completed
        provider-valid steps of any in-flight turn while keeping transcript updates
        at committed turns). When ``cursor_id`` is provided, slices history,
        transcript, subagent updates, and cursors strictly before that announced
        forkable cursor; raises ``ValueError`` if ``cursor_id`` is unknown or not
        forkable.
        """
        state = self.state
        snapshot = self._snapshot(state)
        live = self._live_turn_messages()
        if cursor_id is None:
            if live is None:
                return snapshot
            return replace(snapshot, messages=_trim_incomplete_tail(live))

        all_subagents: dict[str, list[SessionUpdate]] = {
            child_id: list(items) for child_id, items in state.subagent_updates.items()
        }
        for child_id, items in self.live_subagent_updates.items():
            all_subagents.setdefault(child_id, []).extend(items)

        return _slice_stored_session_at_cursor(
            snapshot,
            cursor_id,
            messages=live if live is not None else state.history,
            updates_log=[*state.transcript, *self.live_updates],
            subagent_updates=all_subagents,
            cursors=[*state.cursors, *self.live_cursors],
        )

    async def _save(self, state: SessionState[AgentDepsT]) -> None:
        """Persist committed state, propagating store errors to callers."""
        async with self._persist_lock:
            await self._session_store.save(state.session_id, self._snapshot(state))

    async def persist(self, state: SessionState[AgentDepsT]) -> None:
        """Save a session's committed state, if a store is configured."""
        try:
            await self._save(state)
        except Exception:
            _logger.exception(
                "failed to persist ACP session %s; durable state is now behind",
                state.session_id,
            )

    async def flush_persistence(self) -> None:
        """Wait for any in-flight store write to finish."""
        async with self._persist_lock:
            pass

    @property
    def state(self) -> SessionState[AgentDepsT]:
        if self._state is None:
            raise RuntimeError("session has not been configured")
        return self._state

    async def attach(
        self,
        conn: Client,
        capabilities: schema.ClientCapabilities | None,
        mcp_servers: McpServers,
        caller: McpOverAcpCaller,
        channel: AcpChannel | None,
        *,
        replay: bool = True,
    ) -> None:
        await self.delivery.attach(
            conn,
            capabilities,
            mcp_servers,
            caller,
            channel,
            replay=replay,
            on_reconnect=self.events.reset_usage_cache,
        )

    def detach(self) -> None:
        self.delivery.detach()

    async def close_delivery(self) -> None:
        delivery = self.delivery.delivery_task
        self.delivery.detach()
        if delivery is not None:
            await asyncio.gather(delivery, return_exceptions=True)

    def publish_state(self, state: dict[str, object]) -> None:
        self.delivery.enqueue(state)
        if self.observer is not None:
            self.observer.state_changed(state)

    async def deliver_update(self, update: SessionUpdate, *, session_id: str | None = None) -> None:
        target = session_id or self.state.session_id
        self.delivery.enqueue((target, update))

    def _client_toolset(self, ctx: RunContext[AgentDepsT]) -> AbstractToolset[AgentDepsT] | None:
        toolsets = self.delivery.attachment_toolsets
        return CombinedToolset(list(toolsets)) if toolsets else None

    async def record_user_blocks(
        self,
        turn: _TurnState,
        prompt: Sequence[PromptContentBlock],
        *,
        message_id: str | None = None,
    ) -> str | None:
        if not prompt:
            return None
        state = self.state
        message_id = message_id or f"msg_{uuid4().hex}"
        transcript_len_before = len(state.transcript) + len(turn.updates)
        history_len_before = len(state.history)
        for block in prompt:
            update = updates.update_user_message(block, message_id=message_id)
            await self.send_update(turn, update)
        await self._emit_cursor(
            turn,
            anchor=updates.cursor_anchor_user_message(message_id, "before"),
            history_len=history_len_before,
            transcript_len=transcript_len_before,
        )
        return message_id

    async def execute(
        self,
        prompt: list[PromptContentBlock],
        *,
        message_id: str | None = None,
    ) -> schema.PromptResponse:
        await self.delivery.flush_post_attach()
        builtin = self.commands.match_builtin_command(prompt)
        if builtin is not None:
            try:
                if builtin[0] == "btw":
                    response = await self.commands.handle_btw_command(
                        self.state, prompt, builtin[1], message_id=message_id
                    )
                    await self.delivery.flush()
                    return response
            except (asyncio.CancelledError, _TurnCancelled):
                return schema.PromptResponse(stop_reason="cancelled")
        try:
            response = await self._run_turn(
                self.state,
                prompt,
                prompt_blocks_to_user_content(prompt),
                message_id=message_id,
            )
            await self.delivery.flush()
            return response
        except _TurnCancelled:
            return schema.PromptResponse(stop_reason="cancelled")
        finally:
            self._clear_live_history()
            self.live_updates = []
            self.live_subagent_updates = {}
            self.subagents.end_turn()

    async def _run_turn(
        self,
        state: SessionState[AgentDepsT],
        prompt: list[PromptContentBlock],
        user_content: list[UserContent],
        *,
        message_id: str | None = None,
    ) -> schema.PromptResponse:
        config = state.config
        code_mode = config.code_mode_default is not None and state.code_mode
        turn = _TurnState(
            session_id=state.session_id,
            cwd=state.cwd,
            approval_names=self.approvals.approval_tool_names(config),
            known_non_approval_names=self.approvals.known_non_approval_names(config),
        )
        self.live_updates = turn.updates
        self.live_subagent_updates = turn.subagent_updates
        self.live_cursors = turn.cursors
        subagent_registry, usage_limits = await self.subagents.begin_turn(
            turn, prompted=bool(prompt)
        )
        show_subagents = self.subagents.client_shows_subagents()

        history = state.history
        usage = RunUsage()
        stop_reason: schema.StopReason = "end_turn"
        deferred_results: DeferredToolResults | None = None
        # A turn that a background result started has no prompt of its own.
        run_input: list[UserContent] | None = user_content or None
        output_type: OutputSpec[OutputDataT | DeferredToolRequests] = [
            self._agent.output_type,
            DeferredToolRequests,
        ]
        captured: list[ModelMessage] = []
        last_response: ModelResponse | None = None
        connection_error: ModelConnectionError | None = None

        async def inject_steering(
            ctx: RunContext[AgentDepsT], *, node: AgentNode[AgentDepsT]
        ) -> AgentNode[AgentDepsT]:
            # Keep messages in the session queue while tools are running, so a
            # cancellation before the next request leaves them available to resume.
            if not isinstance(node, ModelRequestNode):
                return node
            # If the preceding tool-execution step finished cleanly, announce a forkable
            # cursor right after its last completed tool call so clients (and /btw) can
            # target the exact completed step boundary. ``node.request`` holds the
            # freshly collected ``ToolReturnPart``s and is appended to ``message_history``
            # as soon as this node starts preparing its request.
            if (
                turn.last_completed_tool_call_id is not None
                and turn.last_completed_tool_call_id not in turn.emitted_step_tool_cursors
            ):
                step_messages = [*ctx.messages, node.request]
                trimmed = _trim_incomplete_tail(step_messages)
                if trimmed and len(trimmed) == len(step_messages):
                    tool_call_id = turn.last_completed_tool_call_id
                    turn.emitted_step_tool_cursors.add(tool_call_id)
                    await self._emit_cursor(
                        turn,
                        anchor=updates.cursor_anchor_tool_call(tool_call_id, "after"),
                        history_len=len(trimmed),
                        transcript_len=len(state.transcript) + len(turn.updates),
                    )
            for pending in self.take_steering():
                invoked = await self.config.resolve_skills(pending.prompt)
                requested_subagents = self.config.resolve_subagents(pending.prompt)
                content = await self.config.with_skill_instructions(
                    state, prompt_blocks_to_user_content(pending.prompt), invoked
                )
                content = self.config.with_subagent_requests(content, requested_subagents)
                ctx.enqueue(*content)
                steer_message_id = pending.message_id or f"msg_{uuid4().hex}"
                for block in pending.prompt:
                    update = updates.update_user_message(block, message_id=steer_message_id)
                    await self.send_update(turn, update)
                await self.config.announce_skills(turn, invoked)
            return node

        steering = Hooks[AgentDepsT](before_node_run=inject_steering)

        @steering.on.event(CompactionLifecycleEvent)
        async def deliver_compaction(
            _ctx: RunContext[AgentDepsT], event: CompactionLifecycleEvent
        ) -> None:
            # Dispatched immediately, so the client sees compaction while it runs; the same
            # event is skipped when it later reaches its position in the run's stream.
            await self.events.emit_event(turn, event)

        try:
            matched_command = self.commands.match_handled_command(prompt)
            if matched_command is not None:
                command, arguments = matched_command
                handled_response, rewritten_text = await self.commands.dispatch_slash_command(
                    state, turn, prompt, command, arguments, message_id=message_id
                )
                if handled_response is not None:
                    return handled_response
                await self.record_user_blocks(turn, prompt, message_id=message_id)
                if rewritten_text is not None:
                    user_content = [rewritten_text]
                # A command that declared ``requires_model=False`` skipped model validation at
                # admission; validate setup now before announcing skills or starting the agent.
                await self.config.ensure_model_ready(state.model)
                self.config.check_prompt_setup()
                skills = await self.config.resolve_skills(prompt)
                requested_subagents = self.config.resolve_subagents(prompt)
            else:
                skills = await self.config.resolve_skills(prompt)
                requested_subagents = self.config.resolve_subagents(prompt)
                await self.record_user_blocks(turn, prompt, message_id=message_id)
            if user_content:
                run_input = await self.config.with_skill_instructions(state, user_content, skills)
                run_input = self.config.with_subagent_requests(run_input, requested_subagents)
                await self.config.announce_skills(turn, skills)
                self._live_history_fallback = [
                    *history,
                    ModelRequest(parts=[UserPromptPart(run_input)]),
                ]

            async def handle_subagent_stream(
                call_id_path: tuple[str, ...],
                _agent_path: tuple[str, ...],
                _child_ctx: RunContext[object],
                events: AsyncIterable[AgentStreamEvent],
            ) -> None:
                await subagent_registry.stream_events(call_id_path, events)

            async def handle_subagent_deferred(
                call_id_path: tuple[str, ...],
                _agent_path: tuple[str, ...],
                requests: DeferredToolRequests,
            ) -> DeferredToolResults:
                child = subagent_registry.by_tool_call(call_id_path[0]) if call_id_path else None
                return await self.approvals.resolve_subagent_deferred(turn, state, child, requests)

            async def handle_code_approval(
                _ctx: RunContext[AgentDepsT], /, *, requests: DeferredToolRequests
            ) -> DeferredToolResults | None:
                if current_code_script() is None:
                    return None
                return await self.approvals.resolve_approvals(turn, state, requests)

            code_approval = Hooks[AgentDepsT](deferred_tool_calls=handle_code_approval)
            while True:
                result = None
                native_run_id = uuid4().hex
                await self.config.ensure_model_ready(state.model)
                resolved_model = self.config.resolve_run_model(state)
                raw_agent_settings = (
                    self._agent.model_settings if isinstance(self._agent, Agent) else None
                )
                agent_base_settings = (
                    raw_agent_settings if not callable(raw_agent_settings) else None
                )
                resolved_base_settings = (
                    resolved_model.settings if resolved_model is not None else None
                )
                resolver = self.config.resolver
                subagent_models = (
                    SubAgentModelContext(
                        resolver=resolver,
                        current_model_id=state.model,
                        current_setting_selections=state.setting_selections,
                        base_model_settings=agent_base_settings,
                        resolved_model_settings=lambda: merge_settings(
                            agent_base_settings,
                            merge_settings(
                                resolved_base_settings,
                                self.config.resolver_settings(state),
                            ),
                        ),
                    )
                    if resolver is not None
                    else None
                )
                with (
                    bind_plan_store(state.plan),
                    bind_session_title(self.rename),
                    bind_invoked_skills(state.invoked_skills),
                    bind_subagent_event_handler(handle_subagent_stream),
                    bind_subagent_deferred_handler(handle_subagent_deferred),
                    bind_subagent_lifecycle(subagent_registry),
                    bind_subagent_tasks(self.subagents.tasks if show_subagents else None),
                    bind_subagent_model_context(subagent_models),
                    bind_code_mode(code_mode),
                    capture_run_messages() as captured,
                ):
                    self._live_history = captured
                    async with self._agent.run_stream_events(
                        run_input,
                        message_history=history,
                        conversation_id=state.session_id,
                        run_id=native_run_id,
                        deferred_tool_results=deferred_results,
                        output_type=output_type,
                        deps=config.deps,
                        capabilities=[
                            *(config.capabilities or ()),
                            code_mode_for_run if code_mode else code_script_tracking,
                            code_approval,
                            steering,
                            DelegationReports(
                                self.subagents.tasks,
                                conversation_id=state.session_id,
                                priority="asap",
                            ),
                        ],
                        toolsets=[
                            *(config.toolsets or ()),
                            DynamicToolset(self._client_toolset, per_run_step=True),
                        ],
                        workspace=config.workspace,
                        model=resolved_model.model if resolved_model is not None else None,
                        model_settings=self.config.run_settings(state, resolved_model),
                        usage=usage_limits.track(RunUsage()),
                        usage_limits=usage_limits,
                    ) as stream:

                        async def emit(event: AgentStreamEvent) -> None:
                            if isinstance(event, CompactionLifecycleEvent):
                                return
                            if (
                                isinstance(event, FunctionToolCallEvent)
                                and event.part.tool_name == RUN_WORKFLOW_TOOL_NAME
                            ):
                                self.workflow_invoked = True
                            await self.events.emit_event(turn, event)
                            # A tool call means its request completed, so the gauge can
                            # follow the turn instead of waiting for it to end.
                            if isinstance(event, (FunctionToolCallEvent, OutputToolCallEvent)):
                                await self.events.emit_live_usage(
                                    state, stream, turn_cost=usage.cost
                                )

                        if self.observer is not None:
                            result = await self.observer.consume(
                                stream, history, run_input, emit, native_run_id
                            )
                        else:
                            async for event in stream:
                                if isinstance(event, AgentRunResultEvent):
                                    result = event.result
                                else:
                                    await emit(event)

                assert result is not None, "run_stream_events always yields a final result event"
                history = result.all_messages()
                self._live_history = None
                self._live_history_fallback = history
                usage += result.usage
                last_response = result.response
                output = result.output
                if isinstance(output, DeferredToolRequests):
                    if not output.approvals and not output.calls:  # pragma: no cover
                        break
                    run_input = None
                    deferred_results = await self.approvals.resolve_approvals(turn, state, output)
                    continue
                if output is not None and not isinstance(output, str):
                    await self.events.emit_text(turn, json.dumps(jsonable(output)), thought=False)
                self.last_output = output
                stop_reason = _finish_reason_to_stop_reason(result.response.finish_reason)
                break
        except (asyncio.CancelledError, _TurnCancelled) as exc:
            subagent_registry.cancel_all()
            interrupted = RunCancelled.from_cancellation(exc)
            if interrupted is not None:
                usage += interrupted.usage
            elif captured:
                _accumulate_captured_usage(usage, captured, history)
            partial_history = (
                (interrupted.all_messages() if interrupted is not None else [])
                or captured
                or history
            )
            if run_input is not None and partial_history == history:
                # Cancellation can arrive before the run records its first request.
                partial_history = [*history, ModelRequest(parts=[UserPromptPart(run_input)])]
            if partial_history and isinstance(tail := partial_history[-1], ModelResponse):
                if tail.state == "interrupted" and not tail.parts:
                    partial_history = partial_history[:-1]
            history = repair_messages(partial_history)
            last_response = _last_response(history)
            # Providers don't receive the lifecycle state of a partial response.
            history.append(
                ModelRequest(parts=[UserPromptPart("[hrns] The preceding turn was interrupted.")])
            )
            if self.observer is not None:
                self.observer.interrupted(history)
            with anyio.CancelScope(shield=True):
                if not turn.updates:
                    await self.record_user_blocks(turn, prompt, message_id=message_id)
                # A result may have been captured before its stream event was delivered.
                new_messages = interrupted.new_messages() if interrupted is not None else ()
                for message in new_messages:
                    if not isinstance(message, ModelRequest):
                        continue
                    for part in message.parts:
                        if (
                            isinstance(part, ToolReturnPart)
                            and part.tool_call_id in turn.started
                            and part.tool_call_id not in turn.resulted
                        ):
                            await self.events.emit_event(turn, FunctionToolResultEvent(part))
                await subagent_registry.cancel_and_drain()
                await self.events.fail_outstanding_tool_calls(
                    turn, record=True, raw_output=INTERRUPTED_TOOL_RETURN_CONTENT
                )
                await subagent_registry.finish_active(status="cancelled")
                await self.events.finish_outstanding_compactions(
                    turn, status="cancelled", record=True
                )
                if usage.cost is not None:
                    state.cost = (state.cost or Decimal(0)) + usage.cost
                await self.events.emit_usage(state, response=last_response)
                state.history = history
                await self.commit_turn(state, turn)
                await self.delivery.flush()
            raise
        except (ModelConnectionError, UsageLimitExceeded) as exc:
            await subagent_registry.cancel_and_drain()
            await self.events.fail_outstanding_tool_calls(turn, record=True)
            await subagent_registry.finish_active(
                status="error", error=str(exc) or type(exc).__name__
            )
            await self.events.finish_outstanding_compactions(
                turn, status="failed", error=str(exc) or type(exc).__name__, record=True
            )
            if captured:
                _accumulate_captured_usage(usage, captured, history)
            if isinstance(exc, ModelConnectionError):
                connection_error = exc
                history = captured or history
                # A connection failure can leave an empty response in the capture.
                if history and isinstance(tail := history[-1], ModelResponse):
                    if tail.state == "interrupted" and not tail.parts:
                        history = history[:-1]
                history = repair_messages(history)
                last_response = _last_response(history)
                if self.observer is not None:
                    self.observer.interrupted(history)
            else:
                if self.observer is not None:
                    self.observer.interrupted(captured)
                if captured:
                    history = _committable_history(captured, turn.started)
                    self.subagents.keep_dropped_results(captured, history)
                stop_reason = _usage_limit_stop_reason(exc)
        except Exception as exc:
            self._clear_live_history()
            if self.observer is not None:
                self.observer.interrupted(captured)
            await subagent_registry.cancel_and_drain()
            await self.subagents.abandon_turn()
            await self.events.fail_outstanding_tool_calls(turn)
            await subagent_registry.finish_active(
                status="error", error=str(exc) or type(exc).__name__
            )
            await self.events.finish_outstanding_compactions(
                turn, status="failed", error=str(exc) or type(exc).__name__
            )
            await self._persist_interrupted_plan(state, turn)
            raise

        if usage.cost is not None:
            state.cost = (state.cost or Decimal(0)) + usage.cost
        await self.events.emit_usage(state, response=last_response)

        state.history = history
        await self.commit_turn(state, turn)
        if connection_error is not None:
            raise connection_error
        return schema.PromptResponse(stop_reason=stop_reason, usage=_to_acp_usage(usage))

    async def commit_turn(self, state: SessionState[AgentDepsT], turn: _TurnState) -> None:
        state.transcript.extend(turn.updates)
        for child_id, child_items in turn.subagent_updates.items():
            state.subagent_updates.setdefault(child_id, []).extend(child_items)
        turn.committed = True
        if turn.last_agent_message_id is not None:
            await self._emit_cursor(
                turn,
                anchor=updates.cursor_anchor_agent_message(turn.last_agent_message_id, "after"),
                history_len=len(state.history),
                transcript_len=len(state.transcript),
            )
        state.cursors.extend(turn.cursors)
        self._clear_live_history()
        self.live_updates = []
        self.live_subagent_updates = {}
        await self._announce_title(state)
        save = asyncio.create_task(self.persist(state))
        try:
            await asyncio.shield(save)
        except asyncio.CancelledError:
            # A cancellation during the save must settle before the next turn starts.
            await save
            raise

    async def set_title(self, title: str) -> None:
        """Persist an explicit session title and notify the attached client."""
        state = self.state
        async with self._persist_lock:
            await self._session_store.save(
                state.session_id, replace(self._snapshot(state), title=title)
            )
            state.title = title
        if self._title != title:
            self._title = title
            await self.deliver_update(schema.SessionInfoUpdate(title=title))

    async def rename(self, title: str) -> str | None:
        """Normalize and persist an agent-chosen title, returning what was stored."""
        normalized = normalize_title(title)
        if normalized is not None:
            await self.set_title(normalized)
        return normalized

    async def _announce_title(self, state: SessionState[AgentDepsT]) -> None:
        """Name the session from its explicit title or first user text, matching ``session/list``.

        A client that only sees ``session/list`` for stored sessions would otherwise keep
        showing the session id in its status band while the list shows a title. The update
        is not recorded in the transcript: the title is stored on the session (or derived
        from the transcript), so a fresh runtime restores and announces it on attach.
        """
        title = state.title or title_from_updates(state.transcript)
        if title is None or title == self._title:
            return
        self._title = title
        await self.deliver_update(schema.SessionInfoUpdate(title=title))

    async def _persist_interrupted_plan(
        self, state: SessionState[AgentDepsT], turn: _TurnState
    ) -> None:
        """Retain published plan changes even when the turn does not commit history."""
        plans = [
            update
            for update in turn.updates
            if isinstance(update, (schema.AgentPlanContentUpdate, schema.AgentPlanRemovedUpdate))
        ]
        if plans:
            state.transcript.append(plans[-1])
            self.live_updates = []
            await self.persist(state)

    def _record_late_update(self, update: SessionUpdate) -> None:
        """Record an update of a committed turn, ahead of the running turn's own updates."""
        self.state.transcript.append(update)
        # Positions in the running turn count from the end of the committed transcript.
        self.live_cursors[:] = [
            replace(cursor, transcript_len=cursor.transcript_len + 1)
            for cursor in self.live_cursors
        ]

    async def send_update(self, turn: _TurnState, update: SessionUpdate) -> None:
        if turn.committed:
            self._record_late_update(update)
        else:
            turn.updates.append(update)
        translated = self.delivery.replayable_update(update)
        if translated is not None:
            await self.deliver_update(translated)

    async def send_child_update(
        self, turn: _TurnState, child_session_id: str, update: SessionUpdate
    ) -> None:
        recorded = self.state.subagent_updates if turn.committed else turn.subagent_updates
        recorded.setdefault(child_session_id, []).append(update)
        if not self.delivery.supports_subagent_sessions():
            return
        translated = self.delivery.replayable_update(update)
        if translated is not None:
            await self.deliver_update(translated, session_id=child_session_id)
