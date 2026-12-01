"""Map ACP session updates onto client events."""

from __future__ import annotations

from typing import Any

from acp.schema import (
    AgentMessageChunk,
    AgentPlanContentUpdate,
    AgentPlanRemovedUpdate,
    AgentThoughtChunk,
    AvailableCommandsUpdate,
    ConfigOptionUpdate,
    CurrentModeUpdate,
    PlanUpdateItems,
    PlanUpdateMarkdown,
    SessionInfoUpdate,
    SessionUpdateCompactionSummaryChunk,
    SessionUpdateCompactionUpdate,
    SessionUpdateNotice,
    SessionUpdateSessionMessage,
    SessionUpdateSessionMessageChunk,
    SessionUpdateSubagentUpdate,
    ToolCallProgress,
    ToolCallStart,
    UsageUpdate,
    UserMessageChunk,
)

from .bus import EventBus
from .events import (
    AgentTextChunk,
    CommandsUpdated,
    CompactionEvent,
    CompactionSummaryChunk,
    ConfigOptionsUpdated,
    ModesUpdated,
    NoticeReceived,
    PlanChanged,
    SessionInfoChanged,
    SessionMessageChunkReceived,
    SessionMessageReceived,
    SubagentUpdated,
    ToolEvent,
    UsageUpdated,
    UserMessageReplayed,
)
from .payloads import _raw_arguments, text_of


def tool_event(
    session_id: str,
    update: Any,
    *,
    is_new: bool,
) -> ToolEvent:
    content: list[dict[str, Any]] = []
    for block in getattr(update, "content", None) or []:
        try:
            content.append(block.model_dump(mode="json", by_alias=True, exclude_none=True))
        except Exception:
            content.append({"type": "content", "content": {"type": "text", "text": str(block)}})
    locations = tuple(
        {
            "path": getattr(location, "path", "") or "",
            "line": str(getattr(location, "line", "") or ""),
        }
        for location in (getattr(update, "locations", None) or [])
    )
    title = getattr(update, "title", "") or ""
    if is_new and not title:
        title = getattr(update, "tool_call_id", "") or "tool"
    raw_name = getattr(update, "name", None)
    name = raw_name if isinstance(raw_name, str) and raw_name else None
    return ToolEvent(
        session_id=session_id,
        tool_call_id=getattr(update, "tool_call_id", "") or "",
        title=title,
        kind=str(getattr(update, "kind", "") or ""),
        status=str(getattr(update, "status", "") or ""),
        is_new=is_new,
        name=name,
        content=tuple(content),
        locations=locations,
        raw_input=_raw_arguments(getattr(update, "raw_input", None)),
        raw_output=getattr(update, "raw_output", None),
        meta=dict(getattr(update, "field_meta", None) or {}),
    )


def dispatch_update(bus: EventBus, session_id: str, update: Any) -> None:
    raw_meta = dict(getattr(update, "field_meta", None) or {})
    if isinstance(update, UserMessageChunk):
        # User updates carry replayed prompts and steering delivered into live history.
        text = text_of(update.content) or ""
        if text:
            bus.publish(
                UserMessageReplayed(
                    session_id=session_id,
                    text=text,
                    message_id=getattr(update, "message_id", None),
                )
            )
        return
    if isinstance(update, AgentMessageChunk):
        text = text_of(update.content) or ""
        if text:
            bus.publish(
                AgentTextChunk(
                    session_id=session_id,
                    text=text,
                    message_id=getattr(update, "message_id", None),
                    meta=raw_meta,
                )
            )
        return
    if isinstance(update, AgentThoughtChunk):
        text = text_of(update.content) or ""
        if text:
            bus.publish(
                AgentTextChunk(
                    session_id=session_id,
                    text=text,
                    message_id=getattr(update, "message_id", None),
                    thought=True,
                    meta=raw_meta,
                )
            )
        return
    if isinstance(update, ToolCallStart):
        bus.publish(tool_event(session_id, update, is_new=True))
        return
    if isinstance(update, ToolCallProgress):
        bus.publish(tool_event(session_id, update, is_new=False))
        return
    if isinstance(update, AgentPlanContentUpdate):
        plan = update.plan
        if isinstance(plan, PlanUpdateItems):
            entries = tuple((entry.content, entry.priority, entry.status) for entry in plan.entries)
            bus.publish(PlanChanged(session_id=session_id, plan_id=plan.plan_id, entries=entries))
        elif isinstance(plan, PlanUpdateMarkdown):
            bus.publish(
                PlanChanged(
                    session_id=session_id,
                    plan_id=plan.plan_id,
                    markdown=plan.content,
                    path=plan.path,
                )
            )
        return
    if isinstance(update, AgentPlanRemovedUpdate):
        bus.publish(PlanChanged(session_id=session_id, plan_id=update.plan_id, cleared=True))
        return
    if isinstance(update, AvailableCommandsUpdate):
        commands = tuple(
            command.model_dump(mode="json", by_alias=True, exclude_none=True)
            for command in update.available_commands
        )
        bus.publish(CommandsUpdated(session_id=session_id, commands=commands))
        return
    if isinstance(update, CurrentModeUpdate):
        bus.publish(
            ModesUpdated(
                session_id=session_id,
                current_mode_id=update.current_mode_id,
                available_modes=(),
            )
        )
        return
    if isinstance(update, ConfigOptionUpdate):
        options = tuple(
            option.model_dump(mode="json", by_alias=True, exclude_none=True)
            for option in update.config_options
        )
        bus.publish(ConfigOptionsUpdated(session_id=session_id, options=options))
        return
    if isinstance(update, SessionUpdateCompactionUpdate):
        summary_parts = [text_of(block) or "" for block in (update.summary or ())]
        summary_text = "".join(summary_parts) or None
        bus.publish(
            CompactionEvent(
                session_id=session_id,
                compaction_id=update.compaction_id,
                status=update.status,
                summary=summary_text,
                error=update.error,
                meta=raw_meta,
            )
        )
        return
    if isinstance(update, SessionUpdateCompactionSummaryChunk):
        text = text_of(update.content) or ""
        if text:
            bus.publish(
                CompactionSummaryChunk(
                    session_id=session_id,
                    compaction_id=update.compaction_id,
                    text=text,
                )
            )
        return
    if isinstance(update, SessionUpdateSubagentUpdate):
        state_obj = update.state
        state_name = getattr(state_obj, "state", None) if state_obj is not None else None
        stop_reason = getattr(state_obj, "stop_reason", None) if state_obj is not None else None
        raw_error = getattr(state_obj, "error", None) if state_obj is not None else None
        error_msg = getattr(raw_error, "message", None) if raw_error is not None else None
        raw_usage = getattr(state_obj, "usage", None) if state_obj is not None else None
        usage_dict = (
            raw_usage.model_dump(mode="json", by_alias=True, exclude_none=True)
            if raw_usage is not None
            else None
        )
        can_cancel = (
            update.capabilities.cancel is not None if update.capabilities is not None else None
        )
        bus.publish(
            SubagentUpdated(
                session_id=session_id,
                child_session_id=update.session_id,
                title=update.title,
                description=update.description,
                can_cancel=can_cancel,
                state=str(state_name) if isinstance(state_name, str) else None,
                stop_reason=str(stop_reason) if isinstance(stop_reason, str) else None,
                error=str(error_msg) if isinstance(error_msg, str) else None,
                usage=usage_dict,
                cwd=update.cwd,
                meta=raw_meta,
            )
        )
        return
    if isinstance(update, SessionUpdateSessionMessage):
        parts = [text_of(block) or "" for block in (update.content or ())]
        bus.publish(
            SessionMessageReceived(
                session_id=session_id,
                message_id=update.message_id,
                sender_session_id=update.sender_session_id,
                recipient_session_id=update.recipient_session_id,
                text="\n".join(part for part in parts if part),
                meta=raw_meta,
            )
        )
        return
    if isinstance(update, SessionUpdateSessionMessageChunk):
        text = text_of(update.content) or ""
        if text:
            bus.publish(
                SessionMessageChunkReceived(
                    session_id=session_id,
                    message_id=update.message_id,
                    text=text,
                    meta=raw_meta,
                )
            )
        return
    if isinstance(update, SessionUpdateNotice):
        bus.publish(
            NoticeReceived(
                session_id=session_id,
                severity=str(update.severity),
                title=update.title,
                description=update.description,
                meta=raw_meta,
            )
        )
        return
    if isinstance(update, SessionInfoUpdate):
        bus.publish(SessionInfoChanged(session_id=session_id, title=update.title))
        return
    if isinstance(update, UsageUpdate):
        summary: dict[str, Any] = {
            "scope": "context",
            "used": update.used,
            "size": update.size,
            "detail": {},
        }
        if update.cost is not None:
            summary["cost"] = {
                "amount": update.cost.amount,
                "currency": update.cost.currency,
            }
        bus.publish(UsageUpdated(session_id=session_id, summary=summary))
        return
    # Unknown future update kinds degrade to a readable activity event.
    bus.publish(
        AgentTextChunk(
            session_id=session_id,
            text=f"[activity: {getattr(update, 'session_update', 'update')}]",
            thought=True,
            meta=raw_meta,
        )
    )
