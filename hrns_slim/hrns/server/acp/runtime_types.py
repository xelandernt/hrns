"""Shared helpers, protocols, and turn state types for ACP session execution."""

from __future__ import annotations

import asyncio
import re
from collections.abc import AsyncIterator, Awaitable, Callable, Sequence
from dataclasses import dataclass, field, replace
from typing import Protocol, TypeAlias, TypeVar

from acp import schema
from pydantic_ai import UsageLimitExceeded
from pydantic_ai.messages import (
    AgentStreamEvent,
    FinishReason,
    ModelMessage,
    ModelRequest,
    ModelResponse,
    ToolCallPart,
    ToolReturnPart,
    UserContent,
)
from pydantic_ai.models import Model
from pydantic_ai.run import AgentRunResult, AgentRunResultEvent
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.compaction import estimate_context_tokens

from . import updates
from .content import PromptContentBlock
from .presentation import ToolCallContent
from .serialize import bounded_shell_output
from .session import SessionUpdate, StoredCursor
from .store import StoredSession

_MODEL_CONFIG_ID = "model"
_CODE_MODE_CONFIG_ID = "code_mode"
_PERMISSIONS_CONFIG_ID = "permissions"
_ASK_USER_TOOL = "ask_user_question"

#: The ``session/new`` and ``session/load`` response ``_meta`` key carrying the skill catalog.
SKILLS_META_KEY = "hrns/skills"

#: The ``session/new`` and ``session/load`` response ``_meta`` key carrying the subagent catalog,
#: and the prompt text-block ``_meta`` key carrying user ``#agent`` references.
SUBAGENTS_META_KEY = "hrns/subagents"

#: Tool-call id prefix for the transcript marker of a skill the person invoked.
_SKILL_TOOL_PREFIX = "hrns-skill:"

#: One complete ACP config-option list, as ``session/new`` and ``session/set_config_option`` return it.
ConfigOptions: TypeAlias = list[
    schema.SessionConfigOptionSelect | schema.SessionConfigOptionBoolean
]


def _meta_references(prompt: Sequence[PromptContentBlock], key: str) -> tuple[str, ...]:
    """Reference ids a client attached to prompt text blocks under ``_meta[key]``."""
    ids: list[str] = []
    for block in prompt:
        meta = block.field_meta
        if not meta:
            continue
        payload = meta.get(key)
        if not isinstance(payload, list):
            continue
        for entry in payload:
            if not isinstance(entry, dict):
                continue
            item_id = entry.get("id")
            if isinstance(item_id, str) and item_id and item_id not in ids:
                ids.append(item_id)
    return tuple(ids)


def _skill_references(prompt: Sequence[PromptContentBlock]) -> tuple[str, ...]:
    """Skill ids a client attached to the prompt blocks, in first-seen order.

    A person's ``$skill`` reference travels in the text block's ``_meta`` under
    :data:`SKILLS_META_KEY`: a list of ``{"id": ..., "mention": {...}}`` objects. The
    mention is display information for the client; the server acts on the id and does
    not read the prompt text.
    """
    return _meta_references(prompt, SKILLS_META_KEY)


def _subagent_references(prompt: Sequence[PromptContentBlock]) -> tuple[str, ...]:
    """Subagent ids a client attached to prompt blocks under :data:`SUBAGENTS_META_KEY`."""
    return _meta_references(prompt, SUBAGENTS_META_KEY)


def _finish_reason_to_stop_reason(finish_reason: FinishReason | None) -> schema.StopReason:
    if finish_reason == "length":
        return "max_tokens"
    if finish_reason == "content_filter":
        return "refusal"
    return "end_turn"


_USAGE_LIMIT_STOP_REASONS: dict[str, schema.StopReason] = {
    "request_limit": "max_turn_requests",
    "tool_calls_limit": "max_turn_requests",
    "input_tokens_limit": "max_tokens",
    "output_tokens_limit": "max_tokens",
    "total_tokens_limit": "max_tokens",
    "per_request_input_tokens_limit": "max_tokens",
    "cost_limit": "max_turn_requests",
}

_USAGE_LIMIT_NAME = re.compile(rf"\b({'|'.join(_USAGE_LIMIT_STOP_REASONS)})\b")


def _usage_limit_stop_reason(exc: UsageLimitExceeded) -> schema.StopReason:
    match = _USAGE_LIMIT_NAME.search(str(exc))
    return _USAGE_LIMIT_STOP_REASONS[match.group(1)] if match else "max_turn_requests"


def _detach_message(message: ModelMessage) -> ModelMessage:
    """Return a shallow copy of ``message`` isolated from in-flight field/part mutations."""
    if isinstance(message, ModelRequest):
        return replace(message, parts=list(message.parts))
    return replace(message, parts=list(message.parts))


def _trim_incomplete_tail(messages: Sequence[ModelMessage]) -> list[ModelMessage]:
    """Trim an in-flight history back to the last provider-valid completed boundary.

    A fork taken mid-turn sees the current turn's user prompt plus every completed
    model step and tool-return round so far, while dropping any trailing unfinished
    step: a non-complete ``ModelResponse``, a ``ModelResponse`` with unanswered
    ``ToolCallPart``s (and any partial tool-return ``ModelRequest`` after it), or a
    trailing interrupted/empty ``ModelRequest``. Returned messages are detached copies
    so subsequent in-place mutations by the parent run cannot affect the fork.
    """
    trimmed = list(messages)
    while trimmed:
        last = trimmed[-1]
        if isinstance(last, ModelRequest):
            if last.state != "complete" or not last.parts:
                trimmed.pop()
                continue
        elif last.state != "complete":
            trimmed.pop()
            continue

        # Walk the current prefix to check whether any ModelResponse still has an
        # unanswered or shadowed ToolCallPart (matching pydantic_ai's call-pairing rules).
        open_calls: dict[str, list[int]] = {}
        cut_at: int | None = None
        for index, message in enumerate(trimmed):
            if isinstance(message, ModelResponse):
                for part in message.parts:
                    if not isinstance(part, ToolCallPart):
                        continue
                    pending = open_calls.get(part.tool_call_id)
                    if pending and pending[-1] != index:
                        # A later response reusing an open tool_call_id shadows the earlier call.
                        earlier = pending[0]
                        cut_at = earlier if cut_at is None else min(cut_at, earlier)
                        pending.clear()
                    open_calls.setdefault(part.tool_call_id, []).append(index)
            else:
                for part in message.parts:
                    if isinstance(part, ToolReturnPart):
                        pending = open_calls.get(part.tool_call_id)
                        if pending:
                            pending.pop(0)
                            if not pending:
                                del open_calls[part.tool_call_id]

        for indices in open_calls.values():
            earlier = indices[0]
            cut_at = earlier if cut_at is None else min(cut_at, earlier)

        if cut_at is None:
            return [_detach_message(message) for message in trimmed]

        trimmed = trimmed[:cut_at]

    return []


def _slice_stored_session_at_cursor(
    stored: StoredSession,
    cursor_id: str,
    *,
    messages: Sequence[ModelMessage] | None = None,
    updates_log: Sequence[SessionUpdate] | None = None,
    subagent_updates: dict[str, list[SessionUpdate]] | None = None,
    cursors: Sequence[StoredCursor] | None = None,
) -> StoredSession:
    """Slice ``stored`` (or overlaid live state) strictly before ``cursor_id``.

    Preserves chronological cursor order so a fork at an ``after agent_message``
    cursor never inherits a subsequent turn's ``before user_message`` cursor even
    when both share the same ``(history_len, transcript_len)``.
    Raises ``ValueError`` when ``cursor_id`` is unknown or not forkable.
    """
    source_cursors = stored.cursors if cursors is None else cursors
    cursor_match = next(
        ((idx, item) for idx, item in enumerate(source_cursors) if item.cursor_id == cursor_id),
        None,
    )
    if cursor_match is None or not cursor_match[1].forkable:
        raise ValueError(f"unknown or non-forkable cursor_id: {cursor_id}")
    cursor_index, cursor = cursor_match

    source_messages = stored.messages if messages is None else messages
    source_updates = stored.updates if updates_log is None else updates_log
    source_subagents = stored.subagent_updates if subagent_updates is None else subagent_updates

    history_slice = _trim_incomplete_tail(source_messages[: cursor.history_len])
    transcript_slice = list(source_updates[: cursor.transcript_len])
    referenced_children: set[str] = set()
    for update in transcript_slice:
        if isinstance(update, schema.SessionUpdateSubagentUpdate):
            referenced_children.add(update.session_id)
        elif isinstance(update, (schema.ToolCallStart, schema.ToolCallProgress)):
            for item in update.content or ():
                if isinstance(item, schema.ToolCallContentSession):
                    referenced_children.add(item.session_id)
    sliced_subagents = {
        child_id: list(items)
        for child_id, items in source_subagents.items()
        if child_id in referenced_children
    }
    kept_cursors = [
        item
        for item in source_cursors[:cursor_index]
        if item.transcript_len <= cursor.transcript_len and item.history_len <= len(history_slice)
    ]
    return replace(
        stored,
        messages=history_slice,
        updates=transcript_slice,
        subagent_updates=sliced_subagents,
        cursors=kept_cursors,
    )


def _committable_history(messages: list[ModelMessage], ran_calls: set[str]) -> list[ModelMessage]:
    committed = list(messages)
    while committed:
        last = committed[-1]
        if isinstance(last, ModelResponse):
            if last.tool_calls and not any(
                call.tool_call_id in ran_calls for call in last.tool_calls
            ):
                committed.pop()
                continue
            break
        if any(isinstance(part, ToolReturnPart) and part.tool_name for part in last.parts):
            break
        previous = committed[-2] if len(committed) > 1 else None
        if (
            last.state == "interrupted"
            and isinstance(previous, ModelResponse)
            and any(call.tool_call_id in ran_calls for call in previous.tool_calls)
        ):
            break
        committed.pop()
    return committed


def _to_acp_usage(usage: RunUsage) -> schema.Usage:
    return schema.Usage(
        input_tokens=usage.input_tokens,
        output_tokens=usage.output_tokens,
        total_tokens=usage.total_tokens,
        cached_read_tokens=usage.cache_read_tokens,
        cached_write_tokens=usage.cache_write_tokens,
    )


def _context_window(model: Model | str | None) -> int | None:
    """The model's context window, when its profile knows one."""
    if isinstance(model, Model):
        window = model.profile.get("context_window")
        return window if window else None
    return None


def _last_response(messages: Sequence[ModelMessage]) -> ModelResponse | None:
    """The newest model response among a run's messages."""
    return next(
        (message for message in reversed(messages) if isinstance(message, ModelResponse)), None
    )


def _context_tokens(response: ModelResponse) -> int:
    """The latest request's input and output, matching compaction's usage anchor."""
    if not response.usage.input_tokens:
        return response.usage.output_tokens
    return estimate_context_tokens([response])


def _accumulate_captured_usage(
    usage: RunUsage,
    captured: Sequence[ModelMessage],
    history: Sequence[ModelMessage],
) -> ModelResponse | None:
    """Add usage from responses in ``captured`` that were not already in ``history``."""
    earlier_runs = {message.run_id for message in history}
    last_response: ModelResponse | None = None
    for message in captured:
        if isinstance(message, ModelResponse) and message.run_id not in earlier_runs:
            usage.incr(message.usage)
            last_response = message
    return last_response


ObservedOutputT = TypeVar("ObservedOutputT")


class RunObserver(Protocol):
    async def consume(
        self,
        stream: AsyncIterator[AgentStreamEvent | AgentRunResultEvent[ObservedOutputT]],
        history: list[ModelMessage],
        user_content: list[UserContent] | None,
        emit: Callable[[AgentStreamEvent], Awaitable[None]],
        run_id: str,
    ) -> AgentRunResult[ObservedOutputT]: ...

    def state_changed(self, state: dict[str, object]) -> None: ...

    def close(self) -> None: ...

    def interrupted(self, messages: list[ModelMessage]) -> None: ...


class _LiveUsage(Protocol):
    """A run handle's usage and messages while it is still streaming."""

    @property
    def usage(self) -> RunUsage: ...

    def all_messages(self) -> list[ModelMessage]: ...


class _TurnCancelled(BaseException):
    """Raised internally to unwind a turn the client cancelled mid-flight.

    Subclasses ``BaseException`` so an inline cancellation raised inside a child
    subagent's deferred-tool handler propagates cleanly through ``SubAgents``
    without being caught as a recoverable child crash.
    """


@dataclass(frozen=True, kw_only=True)
class _ShellOutcome:
    """Exit metadata captured from ``CommandFinishedEvent`` for a ``shell`` tool call."""

    pid: int
    exit_code: int | None
    #: Set for a command that is followed in the background. Its own updates wait for this event.
    followed: asyncio.Event | None = None

    def mark_shown(self) -> None:
        """Let the command's own updates follow the tool result, which the client now has."""
        if self.followed is not None:
            self.followed.set()


def _shell_tool_result(
    outcome: _ShellOutcome,
    raw_output: object,
) -> tuple[schema.ToolCallStatus, list[updates.ToolCallContent] | None, dict[str, object] | None]:
    """Derive ACP status, display content, and exit-code metadata for a ``shell`` result."""
    status: schema.ToolCallStatus = "failed" if outcome.exit_code not in (None, 0) else "completed"
    if not isinstance(raw_output, str):
        meta: dict[str, object] | None = (
            {"hrns/shell/exit_code": outcome.exit_code} if outcome.exit_code is not None else None
        )
        return status, None, meta
    if outcome.followed is not None:
        status = "in_progress"
    elif outcome.exit_code is None:
        # Background or timed-out command: keep the supervisor handles so PID/log paths stay visible.
        return status, [updates.tool_text_content(bounded_shell_output(raw_output))], None
    cleaned, marker, _ = raw_output.rpartition(f"PID: {outcome.pid} (")
    if marker:
        cleaned = cleaned.rstrip("\n")
        content: list[updates.ToolCallContent] | None = (
            [updates.tool_text_content(bounded_shell_output(cleaned))] if cleaned else []
        )
    else:
        content = None
    if outcome.exit_code is None:
        return status, content, None
    return status, content, {"hrns/shell/exit_code": outcome.exit_code}


@dataclass(kw_only=True)
class _TurnState:
    """Per-turn state shared by the stream handlers."""

    session_id: str
    cwd: str
    approval_names: frozenset[str]
    known_non_approval_names: frozenset[str] = frozenset()
    started: set[str] = field(default_factory=set[str])
    denied: set[str] = field(default_factory=set[str])
    resulted: set[str] = field(default_factory=set[str])
    code_calls: dict[tuple[str, str], set[str]] = field(default_factory=dict)
    announced_status: dict[str, schema.ToolCallStatus] = field(
        default_factory=dict[str, schema.ToolCallStatus]
    )
    shell_outcomes: dict[str, _ShellOutcome] = field(default_factory=dict[str, _ShellOutcome])
    active_compactions: set[str] = field(default_factory=set[str])
    updates: list[SessionUpdate] = field(default_factory=list[SessionUpdate])
    subagent_updates: dict[str, list[SessionUpdate]] = field(
        default_factory=dict[str, list[SessionUpdate]]
    )
    tool_call_subagents: dict[str, str] = field(default_factory=dict[str, str])
    cursors: list[StoredCursor] = field(default_factory=list[StoredCursor])
    current_agent_message_id: str | None = None
    last_agent_message_id: str | None = None
    current_thought_message_id: str | None = None
    last_completed_tool_call_id: str | None = None
    emitted_step_tool_cursors: set[str] = field(default_factory=set[str])
    #: Set once the turn's updates are committed. Background subagents still send theirs after.
    committed: bool = False


@dataclass(frozen=True, kw_only=True)
class _ToolCallFields:
    title: str
    name: str
    kind: schema.ToolKind | None
    content: list[ToolCallContent] | None
    locations: list[schema.ToolCallLocation] | None


@dataclass(frozen=True)
class SteeringPrompt:
    prompt: tuple[PromptContentBlock, ...]
    message_id: str | None = None
