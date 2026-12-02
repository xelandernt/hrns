"""Session-update constructors used by the adapter.

ACP 1.x removed the ``acp.helpers`` module, so these are the constructors the adapter needs,
expressed directly against ``acp.schema``.
"""

from __future__ import annotations

from collections.abc import Sequence
from typing import Literal

from acp import schema
from pydantic_ai.tools import AgentDepsT

from hrns.server.capabilities.commands import NoticeSeverity, SlashCommand

CompactionStatus = Literal["in_progress", "completed", "failed", "cancelled"]
CompactionMode = Literal["auto", "manual"]

#: The ``_meta`` key on ACP ``compaction_update`` carrying structured hrns metrics.
COMPACTION_META_KEY = "hrns/compaction"

ToolCallContent = (
    schema.ContentToolCallContent
    | schema.FileEditToolCallContent
    | schema.TerminalToolCallContent
    | schema.ToolCallContentSession
)
ContentBlock = (
    schema.TextContentBlock
    | schema.ImageContentBlock
    | schema.AudioContentBlock
    | schema.ResourceContentBlock
    | schema.EmbeddedResourceContentBlock
)


CursorAnchor = schema.CursorAnchor1 | schema.CursorAnchor2 | schema.CursorAnchor5


def text_block(text: str) -> schema.TextContentBlock:
    return schema.TextContentBlock(type="text", text=text)


def update_user_message(
    content: ContentBlock, *, message_id: str | None = None
) -> schema.UserMessageChunk:
    return schema.UserMessageChunk(
        session_update="user_message_chunk", content=content, message_id=message_id
    )


def update_agent_message_text(
    text: str, *, message_id: str | None = None
) -> schema.AgentMessageChunk:
    return schema.AgentMessageChunk(
        session_update="agent_message_chunk", content=text_block(text), message_id=message_id
    )


def update_agent_thought_text(
    text: str, *, message_id: str | None = None
) -> schema.AgentThoughtChunk:
    return schema.AgentThoughtChunk(
        session_update="agent_thought_chunk", content=text_block(text), message_id=message_id
    )


def cursor_anchor_user_message(
    message_id: str, position: Literal["before", "after"]
) -> schema.CursorAnchor1:
    return schema.CursorAnchor1(type="user_message", message_id=message_id, position=position)


def cursor_anchor_agent_message(
    message_id: str, position: Literal["before", "after"]
) -> schema.CursorAnchor2:
    return schema.CursorAnchor2(type="agent_message", message_id=message_id, position=position)


def cursor_anchor_tool_call(
    tool_call_id: str, position: Literal["before", "after"]
) -> schema.CursorAnchor5:
    return schema.CursorAnchor5(type="tool_call", tool_call_id=tool_call_id, position=position)


def update_cursor(
    cursor_id: str,
    *,
    anchor: CursorAnchor | None = None,
    forkable: bool | None = True,
) -> schema.SessionUpdateCursorUpdate:
    # Emit an empty ``CursorCapabilities()`` object (``{}`` on the wire) when
    # ``forkable=False`` so capabilities are explicitly cleared even under
    # ``exclude_none=True`` JSON-RPC serialization.
    capabilities: schema.CursorCapabilities | None
    if forkable is True:
        capabilities = schema.CursorCapabilities(fork=schema.CursorForkCapabilities())
    elif forkable is False:
        capabilities = schema.CursorCapabilities()
    else:
        capabilities = None
    return schema.SessionUpdateCursorUpdate(
        session_update="cursor_update",
        cursor_id=cursor_id,
        anchor=anchor,
        capabilities=capabilities,
    )


def update_notice(
    title: str,
    *,
    severity: NoticeSeverity | str = "info",
    description: str | None = None,
    meta: dict[str, object] | None = None,
) -> schema.SessionUpdateNotice:
    if not title.strip():
        raise ValueError("Notice title must be non-empty.")
    return schema.SessionUpdateNotice(
        session_update="notice",
        severity=severity,
        title=title,
        description=description,
        field_meta=meta,
    )


def notice_fallback_text(title: str, description: str | None = None) -> str:
    if description:
        return f"{title}: {description}"
    return title


def start_tool_call(
    tool_call_id: str,
    title: str,
    *,
    name: str | None = None,
    kind: schema.ToolKind | None = None,
    status: schema.ToolCallStatus | None = None,
    content: Sequence[ToolCallContent] | None = None,
    locations: Sequence[schema.ToolCallLocation] | None = None,
    raw_input: object | None = None,
    raw_output: object | None = None,
    meta: dict[str, object] | None = None,
) -> schema.ToolCallStart:
    return schema.ToolCallStart(
        session_update="tool_call",
        tool_call_id=tool_call_id,
        title=title,
        name=name,
        kind=kind,
        status=status,
        content=list(content) if content is not None else None,
        locations=list(locations) if locations is not None else None,
        raw_input=raw_input,
        raw_output=raw_output,
        field_meta=meta,
    )


def update_tool_call(
    tool_call_id: str,
    *,
    title: str | None = None,
    name: str | None = None,
    kind: schema.ToolKind | None = None,
    status: schema.ToolCallStatus | None = None,
    content: Sequence[ToolCallContent] | None = None,
    locations: Sequence[schema.ToolCallLocation] | None = None,
    raw_input: object | None = None,
    raw_output: object | None = None,
    meta: dict[str, object] | None = None,
) -> schema.ToolCallProgress:
    return schema.ToolCallProgress(
        session_update="tool_call_update",
        tool_call_id=tool_call_id,
        title=title,
        name=name,
        kind=kind,
        status=status,
        content=list(content) if content is not None else None,
        locations=list(locations) if locations is not None else None,
        raw_input=raw_input,
        raw_output=raw_output,
        field_meta=meta,
    )


def tool_text_content(text: str) -> schema.ContentToolCallContent:
    return schema.ContentToolCallContent(type="content", content=text_block(text))


def tool_diff_content(
    path: str, new_text: str, old_text: str | None = None
) -> schema.FileEditToolCallContent:
    return schema.FileEditToolCallContent(
        type="diff", path=path, new_text=new_text, old_text=old_text
    )


def tool_session_content(session_id: str) -> schema.ToolCallContentSession:
    return schema.ToolCallContentSession(type="session", session_id=session_id)


SubagentState = (
    schema.StateUpdate1
    | schema.StateUpdate3
    | schema.StateUpdate4
    | schema.StateUpdate210
    | schema.StateUpdate214
    | schema.StateUpdate215
)


def subagent_state_running() -> schema.StateUpdate1:
    return schema.StateUpdate1()


def subagent_state_requires_action() -> schema.StateUpdate3:
    return schema.StateUpdate3()


def subagent_state_idle(
    *,
    stop_reason: Literal["end_turn", "cancelled", "error"] = "end_turn",
    usage: schema.Usage | None = None,
    error: str | None = None,
) -> schema.StateUpdate210 | schema.StateUpdate214 | schema.StateUpdate215:
    if stop_reason == "cancelled":
        return schema.StateUpdate214(usage=usage)
    if stop_reason == "error":
        return schema.StateUpdate215(
            usage=usage,
            error=schema.Error(code=-32000, message=error) if error else None,
        )
    return schema.StateUpdate210(usage=usage)


def update_subagent(
    session_id: str,
    *,
    title: str | None = None,
    description: str | None = None,
    capabilities: schema.SubagentSessionCapabilities | None = None,
    state: SubagentState | None = None,
    cwd: str | None = None,
    meta: dict[str, object] | None = None,
) -> schema.SessionUpdateSubagentUpdate:
    return schema.SessionUpdateSubagentUpdate(
        session_id=session_id,
        title=title,
        description=description,
        capabilities=capabilities,
        state=state,
        cwd=cwd,
        field_meta=meta,
    )


def update_session_message(
    message_id: str,
    *,
    sender_session_id: str | None = None,
    recipient_session_id: str | None = None,
    sender_message_id: str | None = None,
    recipient_message_id: str | None = None,
    content: Sequence[ContentBlock] | None = None,
) -> schema.SessionUpdateSessionMessage:
    return schema.SessionUpdateSessionMessage(
        message_id=message_id,
        sender_session_id=sender_session_id,
        recipient_session_id=recipient_session_id,
        sender_message_id=sender_message_id,
        recipient_message_id=recipient_message_id,
        content=list(content) if content is not None else None,
    )


def update_plan_items(
    plan_id: str,
    entries: Sequence[schema.PlanEntry],
) -> schema.AgentPlanContentUpdate:
    return schema.AgentPlanContentUpdate(
        session_update="plan_update",
        plan=schema.PlanUpdateItems(plan_id=plan_id, entries=list(entries)),
    )


def update_plan_removed(plan_id: str) -> schema.AgentPlanRemovedUpdate:
    return schema.AgentPlanRemovedUpdate(
        session_update="plan_removed",
        plan_id=plan_id,
    )


def available_command(command: SlashCommand[AgentDepsT]) -> schema.AvailableCommand:
    """Convert a capability ``SlashCommand`` to ACP's ``AvailableCommand`` schema."""
    command_input = (
        schema.AvailableCommandInput(root=schema.UnstructuredCommandInput(hint=command.input_hint))
        if command.input_hint
        else None
    )
    return schema.AvailableCommand(
        name=command.name,
        description=command.description,
        input=command_input,
    )


def update_available_commands(
    commands: Sequence[schema.AvailableCommand],
) -> schema.AvailableCommandsUpdate:
    return schema.AvailableCommandsUpdate(
        session_update="available_commands_update",
        available_commands=list(commands),
    )


def compaction_meta(
    *,
    mode: CompactionMode,
    tokens_before: int | None = None,
    tokens_after: int | None = None,
    messages_before: int | None = None,
    messages_after: int | None = None,
    focus: str | None = None,
) -> dict[str, object]:
    """Build the ACP ``_meta`` dictionary carried on ``compaction_update`` notifications."""
    payload: dict[str, object] = {"mode": mode}
    if tokens_before is not None:
        payload["tokens_before"] = tokens_before
    if tokens_after is not None:
        payload["tokens_after"] = tokens_after
    if messages_before is not None:
        payload["messages_before"] = messages_before
    if messages_after is not None:
        payload["messages_after"] = messages_after
    if focus:
        payload["focus"] = focus
    return {COMPACTION_META_KEY: payload}


def update_compaction(
    compaction_id: str,
    status: CompactionStatus,
    *,
    summary: str | None = None,
    error: str | None = None,
    meta: dict[str, object] | None = None,
) -> schema.SessionUpdateCompactionUpdate:
    return schema.SessionUpdateCompactionUpdate(
        compaction_id=compaction_id,
        status=status,
        summary=[text_block(summary)] if summary else None,
        error=error,
        field_meta=meta,
    )


def update_compaction_summary_chunk(
    compaction_id: str, text: str
) -> schema.SessionUpdateCompactionSummaryChunk:
    return schema.SessionUpdateCompactionSummaryChunk(
        compaction_id=compaction_id,
        content=text_block(text),
    )


def compaction_fallback_notice(
    *,
    mode: CompactionMode,
    tokens_before: int,
    tokens_after: int,
    summary: str | None,
) -> str:
    label = "Context compacted" if mode == "manual" else "Context automatically compacted"
    header = f"[{label}: ~{tokens_before:,} -> ~{tokens_after:,} tokens]"
    return f"{header}\n\n{summary}" if summary else header
