"""Restricted ACP child sessions for delegated subagent runs.

Each ``delegate_task`` invocation creates a restricted ACP child session linked to the
parent session via ``subagent_update`` and ``ToolCallContent(type="session")`` on the
parent's tool call. Child thoughts, messages, tool calls, diffs, approvals, and
elicitations flow on the child's own ``session_id`` so clients can render structured
activity inline or in a dedicated child view and cancel individual subagents via
``session/cancel``.

A background child outlives the turn that started it. Its turn's registry stays with it and
keeps sending its updates, which ACP allows while no prompt is pending. A message can continue a
finished background child, in the registry of whichever turn or command sent the message.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterable, Awaitable, Callable
from dataclasses import dataclass, field, replace
from typing import Literal
from uuid import uuid4

from acp import schema
from pydantic_ai.messages import (
    AgentStreamEvent,
    FunctionToolCallEvent,
    FunctionToolResultEvent,
    PartDeltaEvent,
    PartStartEvent,
    TextPart,
    TextPartDelta,
    ThinkingPart,
    ThinkingPartDelta,
    ToolCallPart,
)
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.shell import CommandBackgroundedEvent, CommandFinishedEvent

from ..code_mode import NestedToolCompleted, current_code_script
from . import updates
from .code_display import nested_tool_updates, script_call_details, settle_nested_tool, tool_input
from .runtime_shells import BackgroundShell
from .runtime_types import (
    _shell_tool_result,
    _ShellOutcome,
    _to_acp_usage,
    _ToolCallFields,
    _TurnState,
)
from .serialize import bounded_jsonable, bounded_shell_output, chunk_text
from .session import SessionUpdate


@dataclass(frozen=True)
class ChildMessage:
    """A message to a child that its transcript shows."""

    text: str
    from_user: bool


SendScopedUpdate = Callable[[_TurnState, str, SessionUpdate], Awaitable[None]]
SendParentUpdate = Callable[[_TurnState, SessionUpdate], Awaitable[None]]
FollowShell = Callable[
    [CommandBackgroundedEvent, _TurnState, str], Awaitable[BackgroundShell | None]
]
ToolFieldsBuilder = Callable[[ToolCallPart, str], _ToolCallFields]


@dataclass(kw_only=True)
class ActiveSubagentSession:
    """Live state of one restricted ACP child session."""

    session_id: str
    parent_session_id: str
    parent_tool_call_id: str
    agent_name: str
    title: str
    description: str | None
    cwd: str
    model_id: str | None
    effort: str | None
    #: What runs a child that the parent's turn waits for.
    cancel_task: asyncio.Task[object] | None = None
    started: set[str] = field(default_factory=set[str])
    denied: set[str] = field(default_factory=set[str])
    resulted: set[str] = field(default_factory=set[str])
    announced_status: dict[str, schema.ToolCallStatus] = field(
        default_factory=dict[str, schema.ToolCallStatus]
    )
    shell_outcomes: dict[str, _ShellOutcome] = field(default_factory=dict[str, _ShellOutcome])
    waiting_count: int = 0
    finished: bool = False
    #: The background task running this child, which the parent's turn does not wait for.
    task_id: str | None = None
    #: What a child that ran before continues with.
    continues_with: tuple[ChildMessage, ...] = ()


class SubagentSessionRegistry:
    """Tracks the restricted ACP child sessions that one parent turn started."""

    def __init__(
        self,
        *,
        turn: _TurnState,
        parent_session_id: str,
        cwd: str,
        send_parent: SendParentUpdate,
        send_child: SendScopedUpdate,
        build_tool_fields: ToolFieldsBuilder,
        cancel_background: Callable[[str], None],
        on_background_finished: Callable[[RunUsage | None], None],
    ) -> None:
        self._turn = turn
        self._parent_session_id = parent_session_id
        self._cwd = cwd
        self._send_parent = send_parent
        self._send_child = send_child
        self._build_tool_fields = build_tool_fields
        self._cancel_background = cancel_background
        self._on_background_finished = on_background_finished
        self._by_tool_call: dict[str, ActiveSubagentSession] = {}
        self._by_session_id: dict[str, ActiveSubagentSession] = {}

    def is_for(self, turn: _TurnState | None) -> bool:
        return self._turn is turn

    def by_tool_call(self, tool_call_id: str) -> ActiveSubagentSession | None:
        return self._by_tool_call.get(tool_call_id)

    def by_session_id(self, session_id: str) -> ActiveSubagentSession | None:
        return self._by_session_id.get(session_id)

    def background_child(self, task_id: str) -> ActiveSubagentSession | None:
        return next(
            (child for child in self._by_session_id.values() if child.task_id == task_id), None
        )

    def adopt(self, child: ActiveSubagentSession) -> None:
        """Let ``child``, which ran before, continue in this registry."""
        self._by_tool_call[child.parent_tool_call_id] = child
        self._by_session_id[child.session_id] = child

    def release(self, child_session_id: str) -> None:
        """Forget a finished child that continues in another registry."""
        child = self._by_session_id.pop(child_session_id, None)
        if child is not None:
            self._by_tool_call.pop(child.parent_tool_call_id, None)

    def active_sessions(self) -> tuple[ActiveSubagentSession, ...]:
        return tuple(session for session in self._by_session_id.values() if not session.finished)

    def _foreground_sessions(self) -> tuple[ActiveSubagentSession, ...]:
        return tuple(child for child in self.active_sessions() if child.task_id is None)

    def background_task_ids(self) -> tuple[str, ...]:
        """The running background tasks this turn started."""
        return tuple(child.task_id for child in self.active_sessions() if child.task_id is not None)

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
    ) -> None:
        tool_call_id = call.tool_call_id
        known = self._by_tool_call.get(tool_call_id)
        if known is not None:
            known.cancel_task = cancel_task
            await self._continue(known)
            return
        script = current_code_script()
        if script is not None and tool_call_id not in self._turn.started:
            fields = self._build_tool_fields(call, self._cwd)
            excerpt, script_meta = script_call_details(script, call)
            self._turn.started.add(tool_call_id)
            self._turn.code_calls.setdefault(
                (self._parent_session_id, script.tool_call_id), set()
            ).add(tool_call_id)
            await self._send_parent(
                self._turn,
                updates.start_tool_call(
                    tool_call_id=tool_call_id,
                    title=fields.title,
                    name=fields.name,
                    kind=fields.kind,
                    status="in_progress",
                    content=[*(fields.content or ()), *excerpt] or None,
                    locations=fields.locations,
                    raw_input=tool_input(call),
                    meta=script_meta,
                ),
            )
        child_session_id = f"{self._parent_session_id}:sub:{uuid4().hex[:12]}"
        title = agent_name or "subagent"
        child = ActiveSubagentSession(
            session_id=child_session_id,
            parent_session_id=self._parent_session_id,
            parent_tool_call_id=tool_call_id,
            agent_name=title,
            title=title,
            description=description,
            cwd=self._cwd,
            model_id=model_id,
            effort=effort,
            cancel_task=cancel_task,
        )
        self._by_tool_call[tool_call_id] = child
        self._by_session_id[child_session_id] = child
        self._turn.tool_call_subagents[tool_call_id] = child_session_id

        meta: dict[str, object] = {}
        if model_id:
            meta["model"] = model_id
        if effort:
            meta["effort"] = effort
        subagent_meta: dict[str, object] | None = {"hrns/subagent": meta} if meta else None

        await self._send_parent(
            self._turn,
            updates.update_subagent(
                child_session_id,
                title=title,
                description=description,
                capabilities=schema.SubagentSessionCapabilities(
                    cancel=schema.SessionCancelCapabilities()
                ),
                state=updates.subagent_state_running(),
                cwd=self._cwd,
                meta=subagent_meta,
            ),
        )
        await self._send_parent(
            self._turn,
            updates.update_tool_call(
                tool_call_id=tool_call_id,
                status="in_progress",
                content=[updates.tool_session_content(child_session_id)],
            ),
        )
        if task:
            await self.show_message(child, ChildMessage(task, from_user=False))

    async def _continue(self, child: ActiveSubagentSession) -> None:
        await self._send_parent(
            self._turn,
            updates.update_subagent(
                child.session_id,
                capabilities=schema.SubagentSessionCapabilities(
                    cancel=schema.SessionCancelCapabilities()
                ),
                state=updates.subagent_state_running(),
            ),
        )
        for message in child.continues_with:
            await self.show_message(child, message)

    async def show_message(self, child: ActiveSubagentSession, message: ChildMessage) -> None:
        """Add a message to ``child``'s transcript. ACP leaves the sender out unless it is a session."""
        message_id = f"msg-in-{uuid4().hex[:10]}"
        chunks = chunk_text(message.text)
        await self._send_child(
            self._turn,
            child.session_id,
            updates.update_session_message(
                message_id,
                sender_session_id=None if message.from_user else self._parent_session_id,
                recipient_session_id=child.session_id,
                content=[updates.text_block(next(chunks))],
            ),
        )
        for chunk in chunks:
            await self._send_child(
                self._turn,
                child.session_id,
                schema.SessionUpdateSessionMessageChunk(
                    message_id=message_id, content=updates.text_block(chunk)
                ),
            )

    async def on_background(self, *, tool_call_id: str, task_id: str) -> None:
        self._by_tool_call[tool_call_id].task_id = task_id

    async def on_finish(
        self,
        *,
        tool_call_id: str,
        status: str,
        output: object | None,
        error: str | None,
        usage: RunUsage | None,
    ) -> None:
        child = self._by_tool_call.get(tool_call_id)
        if child is None or child.finished:
            return
        child.finished = True
        if child.task_id is not None:
            # First, so a client that waits for the session already sees it busy with the result
            # when this child turns idle.
            self._on_background_finished(usage)
        for child_call_id in child.started - child.resulted:
            await self._send_child(
                self._turn,
                child.session_id,
                updates.update_tool_call(
                    tool_call_id=child_call_id,
                    status="failed",
                    raw_output="Interrupted.",
                ),
            )
        reply = ""
        if status == "completed":
            if isinstance(output, str):
                reply = output.strip()
            elif isinstance(output, dict):
                reply = json.dumps(output, ensure_ascii=False, indent=2)
        if reply:
            reply_msg_id = f"msg-reply-{uuid4().hex[:10]}"
            chunks = chunk_text(reply)
            await self._send_child(
                self._turn,
                child.session_id,
                updates.update_session_message(
                    reply_msg_id,
                    sender_session_id=child.session_id,
                    recipient_session_id=self._parent_session_id,
                    content=[updates.text_block(next(chunks))],
                ),
            )
            for chunk in chunks:
                await self._send_child(
                    self._turn,
                    child.session_id,
                    schema.SessionUpdateSessionMessageChunk(
                        message_id=reply_msg_id,
                        content=updates.text_block(chunk),
                    ),
                )
        stop_reason: Literal["end_turn", "cancelled", "error"] = (
            "cancelled" if status == "cancelled" else "error" if status == "error" else "end_turn"
        )
        acp_usage = _to_acp_usage(usage) if usage is not None else None
        await self._send_parent(
            self._turn,
            updates.update_subagent(
                child.session_id,
                capabilities=schema.SubagentSessionCapabilities(),
                state=updates.subagent_state_idle(
                    stop_reason=stop_reason,
                    usage=acp_usage,
                    error=error,
                ),
            ),
        )

    async def set_waiting(self, child: ActiveSubagentSession, waiting: bool) -> None:
        if child.finished:
            return
        if waiting:
            child.waiting_count += 1
            if child.waiting_count == 1:
                await self._send_parent(
                    self._turn,
                    updates.update_subagent(
                        child.session_id,
                        state=updates.subagent_state_requires_action(),
                    ),
                )
        else:
            child.waiting_count = max(0, child.waiting_count - 1)
            if child.waiting_count == 0 and not child.finished:
                await self._send_parent(
                    self._turn,
                    updates.update_subagent(
                        child.session_id,
                        state=updates.subagent_state_running(),
                    ),
                )

    def cancel_child(self, child_session_id: str) -> bool:
        """Cancel one active child session without cancelling the parent or sibling children."""
        child = self._by_session_id.get(child_session_id)
        if child is None or child.finished:
            return False
        if child.task_id is not None:
            self._cancel_background(child.task_id)
        elif child.cancel_task is not None:
            child.cancel_task.cancel()
        return True

    def cancel_all(self) -> None:
        """Cancel the children the parent turn waits for (used when it is cancelled)."""
        for child in self._foreground_sessions():
            if child.cancel_task is not None:
                child.cancel_task.cancel()

    async def cancel_and_drain(self) -> None:
        """Cancel the children the parent turn waits for, and wait for them to unwind."""
        tasks = [
            child.cancel_task
            for child in self._foreground_sessions()
            if child.cancel_task is not None and not child.cancel_task.done()
        ]
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def finish_active(self, *, status: str, error: str | None = None) -> None:
        """Finalize any foreground child sessions still active with a terminal state."""
        for child in self._foreground_sessions():
            await self.on_finish(
                tool_call_id=child.parent_tool_call_id,
                status=status,
                output=None,
                error=error,
                usage=None,
            )

    async def stream_events(
        self,
        call_id_path: tuple[str, ...],
        events: AsyncIterable[AgentStreamEvent],
        follow_shell: FollowShell,
    ) -> None:
        """Stream structured child events onto the child's own ACP ``session_id``."""
        root_call_id = call_id_path[0] if call_id_path else None
        child = self._by_tool_call.get(root_call_id) if root_call_id is not None else None
        if child is None:
            async for _ in events:
                pass
            return

        async for event in events:
            if isinstance(event, NestedToolCompleted):
                shell_outcome = child.shell_outcomes.pop(event.call.tool_call_id, None)
                for update in settle_nested_tool(
                    event.call,
                    event.script_id,
                    "completed",
                    event.output,
                    lambda call: self._build_tool_fields(call, child.cwd),
                    started=child.started,
                    resulted=child.resulted,
                    shell_outcome=shell_outcome,
                ):
                    await self._send_child(self._turn, child.session_id, update)
                if shell_outcome is not None:
                    shell_outcome.mark_shown()
            elif isinstance(event, CommandFinishedEvent):
                if event.tool_call_id is not None:
                    child.shell_outcomes[event.tool_call_id] = _ShellOutcome(
                        pid=event.pid, exit_code=event.exit_code
                    )
            elif isinstance(event, CommandBackgroundedEvent):
                shell = await follow_shell(event, self._turn, child.session_id)
                if shell is not None and shell.tool_call_id in child.shell_outcomes:
                    child.shell_outcomes[shell.tool_call_id] = replace(
                        child.shell_outcomes[shell.tool_call_id], followed=shell.shown
                    )
            elif isinstance(event, PartStartEvent):
                part = event.part
                if isinstance(part, TextPart) and part.content:
                    await self._emit_child_text(child, part.content, thought=False)
                elif isinstance(part, ThinkingPart) and part.content:
                    await self._emit_child_text(child, part.content, thought=True)
            elif isinstance(event, PartDeltaEvent):
                delta = event.delta
                if isinstance(delta, TextPartDelta) and delta.content_delta:
                    await self._emit_child_text(child, delta.content_delta, thought=False)
                elif isinstance(delta, ThinkingPartDelta) and delta.content_delta:
                    await self._emit_child_text(child, delta.content_delta, thought=True)
            elif isinstance(event, FunctionToolCallEvent):
                call = event.part
                if call.tool_call_id in child.started:
                    continue
                child.started.add(call.tool_call_id)
                fields = self._build_tool_fields(call, child.cwd)
                status: schema.ToolCallStatus = "in_progress"
                child.announced_status[call.tool_call_id] = status
                await self._send_child(
                    self._turn,
                    child.session_id,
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
                    lambda call: self._build_tool_fields(call, child.cwd),
                    started=child.started,
                    resulted=child.resulted,
                    denied=child.denied,
                    pending=self._turn.code_calls.pop((child.session_id, part.tool_call_id), set()),
                ):
                    await self._send_child(self._turn, child.session_id, update)
                shell_outcome = child.shell_outcomes.pop(part.tool_call_id, None)
                content: list[updates.ToolCallContent] | None = None
                meta: dict[str, object] | None = None
                if part.tool_call_id in child.denied or part.outcome != "success":
                    result_status: schema.ToolCallStatus = "failed"
                    raw_output = part.content
                elif shell_outcome is not None:
                    raw_output = part.content
                    result_status, content, meta = _shell_tool_result(shell_outcome, raw_output)
                else:
                    result_status, raw_output = "completed", part.content
                child.resulted.add(part.tool_call_id)
                await self._send_child(
                    self._turn,
                    child.session_id,
                    updates.update_tool_call(
                        tool_call_id=part.tool_call_id,
                        status=result_status,
                        content=content,
                        raw_output=(
                            bounded_shell_output(raw_output)
                            if part.tool_name == "shell" and isinstance(raw_output, str)
                            else bounded_jsonable(raw_output)
                        ),
                        meta=meta,
                    ),
                )
                if shell_outcome is not None:
                    shell_outcome.mark_shown()

    async def _emit_child_text(
        self, child: ActiveSubagentSession, text: str, *, thought: bool
    ) -> None:
        for chunk in chunk_text(text):
            update: SessionUpdate = (
                updates.update_agent_thought_text(chunk)
                if thought
                else updates.update_agent_message_text(chunk)
            )
            await self._send_child(self._turn, child.session_id, update)
