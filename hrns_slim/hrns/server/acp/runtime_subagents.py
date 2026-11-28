"""Stream child subagent execution into parent ACP tool-call updates."""

from __future__ import annotations

from collections.abc import AsyncIterable, Awaitable, Callable

from pydantic_ai.messages import (
    AgentStreamEvent,
    FunctionToolCallEvent,
    FunctionToolResultEvent,
    PartDeltaEvent,
    PartStartEvent,
    RetryPromptPart,
    TextPart,
    TextPartDelta,
    ToolCallPart,
)

from . import updates
from .runtime_types import _TurnState
from .session import SessionUpdate

_MAX_LOG_STEPS = 40
_MAX_PROGRESS_BODY_CHARS = 12_000
_MAX_FINAL_BODY_CHARS = 14_000
_MAX_RESULT_CHARS = 10_000
_MAX_PREVIEW_CHARS = 2_000

SendUpdate = Callable[[_TurnState, SessionUpdate], Awaitable[None]]


def _step_label(call: ToolCallPart, agent_path: tuple[str, ...]) -> str:
    label = call.tool_name
    args = call.args_as_dict()
    for key in ("path", "pattern", "command", "agent_name", "skill_name", "query"):
        value = args.get(key)
        if isinstance(value, str) and value.strip():
            preview = " ".join(value.split())
            if len(preview) > 80:
                preview = preview[:77] + "..."
            label = f"{call.tool_name}({preview})"
            break
    if len(agent_path) > 1:
        nested = " > ".join(agent_path[1:])
        return f"[{nested}] {label}"
    return label


def _is_denied_child_call(root_call_id: str, child_call_id: str, denied: set[str]) -> bool:
    direct = f"{root_call_id}:{child_call_id}"
    if direct in denied:
        return True
    prefix = f"{root_call_id}:"
    suffix = f":{child_call_id}"
    return any(entry.startswith(prefix) and entry.endswith(suffix) for entry in denied)


async def stream_subagent_events(
    turn: _TurnState,
    root_call_id: str | None,
    agent_path: tuple[str, ...],
    events: AsyncIterable[AgentStreamEvent],
    send_update: SendUpdate,
) -> None:
    """Stream child subagent tool calls and text onto the root ACP ``tool_call_id``."""
    if root_call_id is None:
        async for _ in events:
            pass
        return
    log = turn.subagent_logs.setdefault(root_call_id, [])
    step_index = turn.subagent_step_index.setdefault(root_call_id, {})
    active_text: list[str] = []
    path_key = "/".join(agent_path)
    header = f"Subagent: {agent_path[0]}" if agent_path else "Subagent"

    async def publish() -> None:
        lines = list(log[-_MAX_LOG_STEPS:])
        tail = "".join(active_text).strip()
        if tail:
            preview = tail if len(tail) <= _MAX_PREVIEW_CHARS else f"...{tail[-1997:]}"
            lines.append(preview)
        if not lines:
            return
        body = f"{header}\n" + "\n".join(lines)
        if len(body) > _MAX_PROGRESS_BODY_CHARS:
            body = f"{header}\n...\n{body[-11_500:]}"
        await send_update(
            turn,
            updates.update_tool_call(
                tool_call_id=root_call_id,
                status="in_progress",
                content=[updates.tool_text_content(body)],
            ),
        )

    async for event in events:
        if isinstance(event, FunctionToolCallEvent):
            call = event.part
            label = _step_label(call, agent_path)
            key = f"{path_key}:{call.tool_call_id}"
            idx = step_index.get(key)
            if idx is not None and idx < len(log):
                log[idx] = f"◐ {label}"
            else:
                step_index[key] = len(log)
                log.append(f"◐ {label}")
            await publish()
        elif isinstance(event, FunctionToolResultEvent):
            part = event.part
            key = f"{path_key}:{part.tool_call_id}"
            idx = step_index.get(key)
            failed = isinstance(part, RetryPromptPart) or _is_denied_child_call(
                root_call_id, part.tool_call_id, turn.denied
            )
            mark = "✕" if failed else "✓"
            if idx is not None and idx < len(log):
                label = log[idx][2:] if len(log[idx]) > 2 else part.tool_name or "tool"
                log[idx] = f"{mark} {label}"
            else:
                log.append(f"{mark} {part.tool_name or 'tool'}")
            await publish()
        elif isinstance(event, PartStartEvent):
            if isinstance(event.part, TextPart) and event.part.content:
                active_text.append(event.part.content)
        elif isinstance(event, PartDeltaEvent):
            if isinstance(event.delta, TextPartDelta) and event.delta.content_delta:
                active_text.append(event.delta.content_delta)
    if active_text:
        await publish()


def final_subagent_content(
    turn: _TurnState, tool_call_id: str, raw_output: object
) -> list[updates.ToolCallContent] | None:
    """Build the final ACP tool-call content combining subagent steps and output."""
    steps = turn.subagent_logs.get(tool_call_id)
    if not steps:
        return None
    summary_lines = list(steps[-_MAX_LOG_STEPS:])
    if isinstance(raw_output, str) and raw_output.strip():
        result_text = raw_output.strip()
        if len(result_text) > _MAX_RESULT_CHARS:
            result_text = result_text[: _MAX_RESULT_CHARS - 3] + "..."
        summary_lines.append("")
        summary_lines.append(result_text)
    body = "\n".join(summary_lines)
    if len(body) > _MAX_FINAL_BODY_CHARS:
        body = f"...\n{body[-(_MAX_FINAL_BODY_CHARS - 10) :]}"
    return [updates.tool_text_content(body)]
