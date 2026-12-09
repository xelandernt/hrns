"""Stream-event translation and usage/tool-call emission for SessionRuntime."""

from __future__ import annotations

import contextlib
from decimal import Decimal
from typing import TYPE_CHECKING, Generic
from uuid import uuid4

from acp import schema
from pydantic_ai.messages import (
    AgentStreamEvent,
    FunctionToolCallEvent,
    FunctionToolResultEvent,
    ModelResponse,
    PartDeltaEvent,
    PartStartEvent,
    TextPart,
    TextPartDelta,
    ThinkingPart,
    ThinkingPartDelta,
    ToolCallPart,
)
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT
from pydantic_ai_harness.compaction import resolve_context_window
from pydantic_ai_harness.shell import CommandFinishedEvent

from hrns.server.capabilities import (
    CompactionCancelled,
    CompactionCompleted,
    CompactionFailed,
    CompactionStarted,
    CompactionSummaryChunkEvent,
    PlanUpdated,
)

from ..code_mode import NestedToolCompleted
from . import updates
from .code_display import nested_tool_updates, settle_nested_tool, tool_input
from .presentation import ToolCallPresentation, ToolCallPresenter, absolutize
from .runtime_types import (
    _context_tokens,
    _context_window,
    _last_response,
    _LiveUsage,
    _shell_tool_result,
    _ShellOutcome,
    _ToolCallFields,
    _TurnState,
)
from .serialize import bounded_jsonable, bounded_shell_output, chunk_text
from .session import SessionState, SessionUpdate

if TYPE_CHECKING:
    from .runtime import SessionRuntime

_DEFAULT_PLAN_ID = "plan"


class SessionEventEmitter(Generic[AgentDepsT, OutputDataT]):
    """Translates Pydantic AI stream events and usage snapshots into ACP session updates."""

    def __init__(
        self,
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
        *,
        tool_presenter: ToolCallPresenter,
    ) -> None:
        self._runtime = runtime
        self._tool_presenter = tool_presenter
        #: The last usage gauge sent to the current attachment, so a turn that changes
        #: nothing does not repeat it.
        self._usage_update: schema.UsageUpdate | None = None
        #: The most recent post-compaction token estimate, cleared once a real response lands
        #: or the model changes.
        self._compacted_tokens: int | None = None

    def reset_usage_cache(self) -> None:
        self._usage_update = None

    def clear_usage_estimate(self) -> None:
        self._usage_update = None
        self._compacted_tokens = None

    def tool_call_fields(
        self, call: ToolCallPart, cwd: str, *, default_kind: schema.ToolKind | None
    ) -> _ToolCallFields:
        presentation = self._tool_presenter(call)
        presentation = (
            absolutize(presentation, cwd) if presentation is not None else ToolCallPresentation()
        )
        return _ToolCallFields(
            title=presentation.title or call.tool_name,
            name=call.tool_name,
            kind=presentation.kind or default_kind,
            content=list(presentation.content) or None,
            locations=list(presentation.locations) or None,
        )

    async def emit_text(self, turn: _TurnState, text: str, *, thought: bool) -> None:
        if thought:
            turn.current_agent_message_id = None
            if turn.current_thought_message_id is None:
                turn.current_thought_message_id = f"msg_{uuid4().hex}"
            message_id = turn.current_thought_message_id
        else:
            turn.current_thought_message_id = None
            if turn.current_agent_message_id is None:
                turn.current_agent_message_id = f"msg_{uuid4().hex}"
            message_id = turn.current_agent_message_id
            turn.last_agent_message_id = message_id
        for chunk in chunk_text(text):
            update = (
                updates.update_agent_thought_text(chunk, message_id=message_id)
                if thought
                else updates.update_agent_message_text(chunk, message_id=message_id)
            )
            await self._runtime.send_update(turn, update)

    def _resolve_context_window(self, state: SessionState[AgentDepsT]) -> int | None:
        resolved = self._runtime.config.resolve_run_model(state)
        model = resolved.model if resolved is not None else self._runtime.agent.model
        size = _context_window(model)
        if size is None and model is not None:
            size = resolve_context_window(model)
        return size

    def _build_usage_update(
        self,
        state: SessionState[AgentDepsT],
        *,
        used_tokens: int | None,
        spent: Decimal | None = None,
        allow_zero_context: bool = False,
    ) -> schema.UsageUpdate | None:
        size = self._resolve_context_window(state)
        total = state.cost if spent is None else spent
        amount = float(total) if total is not None else None
        has_context = (
            size is not None
            and used_tokens is not None
            and (used_tokens >= 0 if allow_zero_context else used_tokens > 0)
        )
        if not has_context and amount is None:
            return None
        return schema.UsageUpdate(
            used=used_tokens if has_context and used_tokens is not None else 0,
            size=size if has_context and size is not None else 0,
            cost=schema.Cost(amount=amount, currency="USD") if amount is not None else None,
        )

    def record_usage_sent(self, update: schema.UsageUpdate) -> None:
        self._usage_update = update

    async def emit_context_usage_estimate(
        self,
        state: SessionState[AgentDepsT],
        *,
        used_tokens: int,
        spent: Decimal | None = None,
    ) -> None:
        """Publish an estimated context-usage gauge immediately after compaction."""
        clamped = max(used_tokens, 0)
        self._compacted_tokens = clamped
        update = self._build_usage_update(
            state,
            used_tokens=clamped,
            spent=spent,
            allow_zero_context=True,
        )
        if update is None or update.size <= 0 or update == self._usage_update:
            return
        self._usage_update = update
        await self._runtime.deliver_update(update)

    def current_usage_update(
        self,
        state: SessionState[AgentDepsT],
    ) -> schema.UsageUpdate | None:
        """Build the current context-usage and cost gauge for replay on attach/load."""
        if self._usage_update is not None:
            return self._usage_update
        if self._compacted_tokens is not None:
            update = self._build_usage_update(
                state,
                used_tokens=self._compacted_tokens,
                allow_zero_context=True,
            )
            if update is not None and update.size > 0:
                return update
        response = _last_response(state.history)
        return self._build_usage_update(
            state,
            used_tokens=_context_tokens(response) if response is not None else None,
        )

    async def emit_usage(
        self,
        state: SessionState[AgentDepsT],
        *,
        response: ModelResponse | None,
        spent: Decimal | None = None,
    ) -> None:
        """Publish context usage and estimated session cost when available.

        An ACP usage update carries context usage when the model's context window is
        known, and estimated USD cost whenever priced requests are available. During a
        turn, ``spent`` includes the committed session cost and completed requests in
        the run.
        """
        total = state.cost if spent is None else spent
        if response is None and total is None:
            return
        self._compacted_tokens = None
        update = self._build_usage_update(
            state,
            used_tokens=_context_tokens(response) if response is not None else None,
            spent=spent,
        )
        if update is None or update == self._usage_update:
            return
        self._usage_update = update
        await self._runtime.deliver_update(update)

    async def emit_live_usage(
        self,
        state: SessionState[AgentDepsT],
        run: _LiveUsage,
        *,
        turn_cost: Decimal | None = None,
    ) -> None:
        """Follow a running turn with the gauge as soon as a request has completed.

        Waiting for the prompt to return leaves the readout empty or stuck on the previous
        turn for the whole run, which is the longest stretch a person watches it. The run
        handle reports the requests finished so far; a custom ``AbstractAgent`` need not
        support that live view, and the end of the turn still reports the gauge then.
        ``turn_cost`` carries spend already accumulated by earlier sub-runs in the same
        turn (e.g. before a deferred tool-approval pause) so resuming does not drop it.
        """
        try:
            usage = run.usage
            response = _last_response(run.all_messages())
        except Exception:
            return
        spent = state.cost
        if turn_cost is not None:
            spent = (spent or Decimal(0)) + turn_cost
        if usage.cost is not None:
            spent = (spent or Decimal(0)) + usage.cost
        await self.emit_usage(state, response=response, spent=spent)

    async def fail_outstanding_tool_calls(
        self, turn: _TurnState, *, record: bool = False, raw_output: str | None = None
    ) -> None:
        for tool_call_id in turn.started - turn.resulted:
            child_id = turn.tool_call_subagents.get(tool_call_id)
            update = updates.update_tool_call(
                tool_call_id=tool_call_id,
                status="failed",
                content=[updates.tool_session_content(child_id)] if child_id is not None else None,
                raw_output=raw_output,
            )
            if record:
                turn.updates.append(update)
            translated = self._runtime.delivery.replayable_update(update)
            if translated is not None:
                with contextlib.suppress(Exception):
                    await self._runtime.deliver_update(translated)

    async def finish_outstanding_compactions(
        self,
        turn: _TurnState,
        *,
        status: updates.CompactionStatus,
        error: str | None = None,
        record: bool = False,
    ) -> None:
        """Close any ``in_progress`` compaction entities that lost their terminal event."""
        for compaction_id, meta in list(turn.active_compactions.items()):
            turn.active_compactions.pop(compaction_id, None)
            update = updates.update_compaction(compaction_id, status, error=error, meta=meta)
            if record:
                turn.updates.append(update)
            translated = self._runtime.delivery.replayable_update(update)
            if translated is not None:
                with contextlib.suppress(Exception):
                    await self._runtime.deliver_update(translated)

    async def emit_event(self, turn: _TurnState, event: AgentStreamEvent) -> None:
        if isinstance(event, CompactionStarted):
            meta = updates.compaction_meta(
                mode=event.mode,
                tokens_before=event.tokens_before,
                messages_before=event.messages_before,
                focus=event.focus,
            )
            turn.active_compactions[event.compaction_id] = meta
            await self._runtime.send_update(
                turn,
                updates.update_compaction(event.compaction_id, "in_progress", meta=meta),
            )
        elif isinstance(event, CompactionSummaryChunkEvent):
            await self._runtime.send_update(
                turn,
                updates.update_compaction_summary_chunk(event.compaction_id, event.delta),
            )
        elif isinstance(event, CompactionCompleted):
            turn.active_compactions.pop(event.compaction_id, None)
            state = self._runtime.state
            spent = state.cost
            if event.cost is not None:
                spent = (spent or Decimal(0)) + event.cost
            await self._runtime.send_update(
                turn,
                updates.update_compaction(
                    event.compaction_id,
                    "completed",
                    summary=event.summary,
                    meta=updates.compaction_meta(
                        mode=event.mode,
                        tokens_before=event.tokens_before,
                        tokens_after=event.tokens_after,
                        messages_before=event.messages_before,
                        messages_after=event.messages_after,
                        focus=event.focus,
                    ),
                ),
            )
            await self._runtime.invalidate_cursors(turn)
            await self.emit_context_usage_estimate(
                state, used_tokens=event.tokens_after, spent=spent
            )
        elif isinstance(event, CompactionFailed):
            turn.active_compactions.pop(event.compaction_id, None)
            await self._runtime.send_update(
                turn,
                updates.update_compaction(
                    event.compaction_id,
                    "failed",
                    error=event.error,
                    meta=updates.compaction_meta(
                        mode=event.mode,
                        tokens_before=event.tokens_before,
                        messages_before=event.messages_before,
                        focus=event.focus,
                    ),
                ),
            )
        elif isinstance(event, CompactionCancelled):
            turn.active_compactions.pop(event.compaction_id, None)
            await self._runtime.send_update(
                turn,
                updates.update_compaction(
                    event.compaction_id,
                    "cancelled",
                    meta=updates.compaction_meta(
                        mode=event.mode,
                        tokens_before=event.tokens_before,
                        messages_before=event.messages_before,
                        focus=event.focus,
                    ),
                ),
            )
        elif isinstance(event, PlanUpdated):
            plan_update: SessionUpdate = (
                updates.update_plan_items(
                    _DEFAULT_PLAN_ID,
                    [
                        schema.PlanEntry(
                            content=item.content, priority=item.priority, status=item.status
                        )
                        for item in event.items
                    ],
                )
                if event.items
                else updates.update_plan_removed(_DEFAULT_PLAN_ID)
            )
            await self._runtime.send_update(turn, plan_update)
        elif isinstance(event, NestedToolCompleted):
            for update in settle_nested_tool(
                event.call,
                event.script_id,
                "completed",
                event.output,
                lambda call: self.tool_call_fields(call, turn.cwd, default_kind=None),
                started=turn.started,
                resulted=turn.resulted,
                shell_outcome=turn.shell_outcomes.pop(event.call.tool_call_id, None),
            ):
                await self._runtime.send_update(turn, update)
        elif isinstance(event, CommandFinishedEvent):
            if event.tool_call_id is not None:
                turn.shell_outcomes[event.tool_call_id] = _ShellOutcome(
                    pid=event.pid, exit_code=event.exit_code
                )
        elif isinstance(event, PartStartEvent):
            part = event.part
            if isinstance(part, TextPart) and part.content:
                await self.emit_text(turn, part.content, thought=False)
            elif isinstance(part, ThinkingPart) and part.content:
                await self.emit_text(turn, part.content, thought=True)
        elif isinstance(event, PartDeltaEvent):
            delta = event.delta
            if isinstance(delta, TextPartDelta) and delta.content_delta:
                await self.emit_text(turn, delta.content_delta, thought=False)
            elif isinstance(delta, ThinkingPartDelta) and delta.content_delta:
                await self.emit_text(turn, delta.content_delta, thought=True)
        elif isinstance(event, FunctionToolCallEvent):
            turn.current_agent_message_id = None
            turn.current_thought_message_id = None
            call = event.part
            if call.tool_call_id in turn.started:
                return
            turn.started.add(call.tool_call_id)
            fields = self.tool_call_fields(call, turn.cwd, default_kind=None)
            status: schema.ToolCallStatus = (
                "pending" if call.tool_name in turn.approval_names else "in_progress"
            )
            turn.announced_status[call.tool_call_id] = status
            await self._runtime.send_update(
                turn,
                updates.start_tool_call(
                    tool_call_id=call.tool_call_id,
                    title=fields.title,
                    name=fields.name,
                    kind=fields.kind,
                    status=status,
                    content=fields.content,
                    locations=fields.locations,
                    raw_input=tool_input(call),
                ),
            )
        elif isinstance(event, FunctionToolResultEvent):
            part = event.part
            for update in nested_tool_updates(
                part,
                lambda call: self.tool_call_fields(call, turn.cwd, default_kind=None),
                started=turn.started,
                resulted=turn.resulted,
                denied=turn.denied,
                pending=turn.code_calls.pop((turn.session_id, part.tool_call_id), set()),
            ):
                await self._runtime.send_update(turn, update)
            shell_outcome = turn.shell_outcomes.pop(part.tool_call_id, None)
            content: list[updates.ToolCallContent] | None = None
            meta: dict[str, object] | None = None
            if part.tool_call_id in turn.denied or part.outcome != "success":
                status, raw_output = "failed", part.content
            elif shell_outcome is not None:
                raw_output = part.content
                status, content, meta = _shell_tool_result(shell_outcome, raw_output)
            else:
                status, raw_output = "completed", part.content
            child_id = turn.tool_call_subagents.get(part.tool_call_id)
            if child_id is not None and content is None:
                content = [updates.tool_session_content(child_id)]
            turn.resulted.add(part.tool_call_id)
            turn.last_completed_tool_call_id = part.tool_call_id
            await self._runtime.send_update(
                turn,
                updates.update_tool_call(
                    tool_call_id=part.tool_call_id,
                    status=status,
                    content=content,
                    raw_output=(
                        bounded_shell_output(raw_output)
                        if part.tool_name == "shell" and isinstance(raw_output, str)
                        else bounded_jsonable(raw_output)
                    ),
                    meta=meta,
                ),
            )
