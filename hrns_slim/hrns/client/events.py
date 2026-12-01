"""Typed events published by :class:`~hrns.client.client.HrnsAcpClient`.

Events are plain frozen dataclasses so the native UI and the headless runner
can consume them without depending on UI types or on live ACP schema
objects.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

from .constants import CLIENT_NAME

#: Rendered on the header, like ``{"kind": "local", "label": "/work/dir"}``.
LocationInfo = dict[str, str]


@dataclass(frozen=True, slots=True)
class ConnectionEvent:
    """Connection lifecycle: ``connecting`` -> ``ready`` -> ``lost``."""

    state: str
    detail: str = ""
    location: LocationInfo = field(default_factory=dict)
    agent_name: str = CLIENT_NAME
    exception: BaseException | None = None


@dataclass(frozen=True, slots=True)
class UserMessageReplayed:
    """A user prompt received through replay or delivered steering."""

    session_id: str
    text: str
    message_id: str | None = None


@dataclass(frozen=True, slots=True)
class AgentTextChunk:
    """Incremental assistant text for the current turn."""

    session_id: str
    text: str
    message_id: str | None = None
    thought: bool = False
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class ToolEvent:
    """A tool call starts or progresses; ``status`` is pending/in_progress/completed."""

    session_id: str
    tool_call_id: str
    title: str
    kind: str
    status: str
    is_new: bool
    name: str | None = None
    content: tuple[dict[str, Any], ...] = ()
    locations: tuple[dict[str, str], ...] = ()
    raw_input: Any = None
    raw_output: Any = None
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class CompactionEvent:
    """Context compaction lifecycle update (``compaction_update``)."""

    session_id: str
    compaction_id: str
    status: str
    summary: str | None = None
    error: str | None = None
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class CompactionSummaryChunk:
    """Streamed summary text chunk for an in-progress compaction."""

    session_id: str
    compaction_id: str
    text: str


@dataclass(frozen=True, slots=True)
class PlanChanged:
    """The agent's plan was updated or removed (``plan_update`` / ``plan_removed``)."""

    session_id: str
    plan_id: str = ""
    entries: tuple[tuple[str, str, str], ...] = ()  # (content, priority, status)
    markdown: str | None = None
    path: str | None = None
    cleared: bool = False


@dataclass(frozen=True, slots=True)
class CommandsUpdated:
    """Agent-advertised commands (``available_commands_update``)."""

    session_id: str
    commands: tuple[dict[str, Any], ...] = ()


@dataclass(frozen=True, slots=True)
class ModesUpdated:
    """Session mode state changed."""

    session_id: str
    current_mode_id: str
    available_modes: tuple[dict[str, str], ...] = ()


@dataclass(frozen=True, slots=True)
class ConfigOptionsUpdated:
    """The standard ACP configuration option list was replaced by the agent."""

    session_id: str
    options: tuple[dict[str, Any], ...] = ()


@dataclass(frozen=True, slots=True)
class UsageUpdated:
    """Usage numbers for the running or completed turn."""

    session_id: str
    summary: dict[str, Any]


@dataclass(frozen=True, slots=True)
class TurnStarted:
    """The user submitted a prompt and the agent began working."""

    session_id: str
    prompt_text: str


@dataclass(frozen=True, slots=True)
class TurnCompleted:
    """The prompt request returned with a stop reason."""

    session_id: str
    stop_reason: str
    usage: dict[str, Any] | None = None
    detail: str = ""


@dataclass(frozen=True, slots=True)
class SessionExecutionState:
    session_id: str
    status: str
    turn_id: str | None


@dataclass(frozen=True, slots=True)
class SessionsListed:
    """``session/list`` result used by the sessions panel."""

    sessions: tuple[dict[str, Any], ...] = ()
    next_cursor: str | None = None


@dataclass(frozen=True, slots=True)
class SessionInfoChanged:
    session_id: str
    title: str | None = None


@dataclass(frozen=True, slots=True)
class SubagentUpdated:
    """A child subagent session association or state update (``subagent_update``)."""

    session_id: str
    child_session_id: str
    title: str | None = None
    description: str | None = None
    can_cancel: bool | None = None
    state: str | None = None
    stop_reason: str | None = None
    error: str | None = None
    usage: dict[str, Any] | None = None
    cwd: str | None = None
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class SessionMessageReceived:
    """An inter-session message upsert (``session_message``)."""

    session_id: str
    message_id: str
    sender_session_id: str | None = None
    recipient_session_id: str | None = None
    text: str = ""
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class SessionMessageChunkReceived:
    """One streamed chunk of an inter-session message (``session_message_chunk``)."""

    session_id: str
    message_id: str
    text: str
    meta: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True, slots=True)
class NoticeReceived:
    """A live-only operational notice from the agent (``notice``)."""

    session_id: str
    severity: str
    title: str
    description: str | None = None
    meta: dict[str, Any] = field(default_factory=dict)
