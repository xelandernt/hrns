"""Session-update constructors used by the adapter.

ACP 1.x removed the ``acp.helpers`` module, so these are the constructors the adapter needs,
expressed directly against ``acp.schema``.
"""

from __future__ import annotations

from collections.abc import Sequence
from typing import Literal

from acp import schema
from pydantic_ai.tools import AgentDepsT

from hrns.server.capabilities.commands import SlashCommand

CompactionStatus = Literal["in_progress", "completed", "failed", "cancelled"]
CompactionMode = Literal["auto", "manual"]

#: The ``_meta`` key on ACP ``compaction_update`` carrying structured hrns metrics.
COMPACTION_META_KEY = "hrns/compaction"

ToolCallContent = (
    schema.ContentToolCallContent | schema.FileEditToolCallContent | schema.TerminalToolCallContent
)
ContentBlock = (
    schema.TextContentBlock
    | schema.ImageContentBlock
    | schema.AudioContentBlock
    | schema.ResourceContentBlock
    | schema.EmbeddedResourceContentBlock
)


def text_block(text: str) -> schema.TextContentBlock:
    return schema.TextContentBlock(type="text", text=text)


def update_user_message(content: ContentBlock) -> schema.UserMessageChunk:
    return schema.UserMessageChunk(session_update="user_message_chunk", content=content)


def update_agent_message_text(text: str) -> schema.AgentMessageChunk:
    return schema.AgentMessageChunk(session_update="agent_message_chunk", content=text_block(text))


def update_agent_thought_text(text: str) -> schema.AgentThoughtChunk:
    return schema.AgentThoughtChunk(session_update="agent_thought_chunk", content=text_block(text))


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
