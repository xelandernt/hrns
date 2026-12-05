"""Standard ACP content for scripts and the tool calls they make."""

from __future__ import annotations

import ast
import re
from collections.abc import Callable, Iterator

from acp import schema
from pydantic_ai.messages import ToolCallPart, ToolReturnPart

from . import updates
from .runtime_types import _ToolCallFields
from .serialize import MAX_RAW_FIELD_CHARS, bounded_jsonable, bounded_shell_output

CODE_CALL_META = "hrns/code_mode/call"


def tool_input(call: ToolCallPart) -> object:
    if call.tool_name == "run_code" and isinstance(code := call.args_as_dict().get("code"), str):
        return {"code": bounded_shell_output(code)}
    return bounded_jsonable(call.args)


def script_call_details(
    script: ToolCallPart, call: ToolCallPart
) -> tuple[list[updates.ToolCallContent], dict[str, object]]:
    info: dict[str, object] = {"script_id": script.tool_call_id}
    content: list[updates.ToolCallContent] = []
    source = script.args_as_dict().get("code")
    if not isinstance(source, str) or len(source) > MAX_RAW_FIELD_CHARS:
        return content, {CODE_CALL_META: info}

    # Harness does not forward Monty's source position to the approval handler.
    # Identify a simple direct call when its name occurs only once as a Python
    # identifier. An alias or repeated reference is ambiguous, including across feeds.
    name = re.sub(r"\W", "_", call.tool_name)
    try:
        syntax = ast.parse(source)
    except (SyntaxError, ValueError, RecursionError):
        return content, {CODE_CALL_META: info}
    references = [
        node for node in ast.walk(syntax) if isinstance(node, ast.Name) and node.id == name
    ]
    if len(references) == 1:
        reference = references[0]
        call_site = next(
            (
                node
                for node in ast.walk(syntax)
                if isinstance(node, ast.Call) and node.func is reference
            ),
            None,
        )
        if call_site is not None:
            first = call_site.lineno
            last = call_site.end_lineno or first
            info.update(line=first, end_line=last, inferred=True)
            lines = source.splitlines()[first - 1 : min(last, first + 3)]
            excerpt = "\n".join(
                f"{'→' if number == first else ' '} {number}  {line[:240]}"
                for number, line in enumerate(lines, first)
            )
            if last >= first + 4:
                excerpt += "\n  …"
            content.append(updates.tool_text_content(f"Possible Python call site\n{excerpt}"))
    return content, {CODE_CALL_META: info}


def nested_tool_updates(
    part: ToolReturnPart,
    fields_for: Callable[[ToolCallPart], _ToolCallFields],
    *,
    started: set[str],
    resulted: set[str],
    denied: set[str],
    pending: set[str],
) -> Iterator[schema.ToolCallStart | schema.ToolCallProgress]:
    metadata = part.metadata or {}
    calls = metadata.get("tool_calls")
    returns = metadata.get("tool_returns")
    if part.tool_name == "run_code" and isinstance(calls, dict) and isinstance(returns, dict):
        for call in calls.values():
            if not isinstance(call, ToolCallPart):
                continue
            result = returns.get(call.tool_call_id)
            succeeded = isinstance(result, ToolReturnPart) and result.outcome == "success"
            yield from settle_nested_tool(
                call,
                part.tool_call_id,
                "completed" if succeeded and call.tool_call_id not in denied else "failed",
                result.content if isinstance(result, ToolReturnPart) else None,
                fields_for,
                started=started,
                resulted=resulted,
            )
    # Retry feedback can omit the Harness nested results.
    for call_id in sorted(pending - resulted):
        resulted.add(call_id)
        yield updates.update_tool_call(tool_call_id=call_id, status="failed")


def settle_nested_tool(
    call: ToolCallPart,
    script_id: str,
    status: schema.ToolCallStatus,
    output: object,
    fields_for: Callable[[ToolCallPart], _ToolCallFields],
    *,
    started: set[str],
    resulted: set[str],
) -> Iterator[schema.ToolCallStart | schema.ToolCallProgress]:
    call_id = call.tool_call_id
    if call_id in resulted:
        return
    if call_id not in started:
        started.add(call_id)
        fields = fields_for(call)
        yield updates.start_tool_call(
            tool_call_id=call_id,
            title=fields.title,
            name=fields.name,
            kind=fields.kind,
            content=fields.content,
            locations=fields.locations,
            raw_input=bounded_jsonable(call.args),
            meta={CODE_CALL_META: {"script_id": script_id}},
        )
    resulted.add(call_id)
    yield updates.update_tool_call(
        tool_call_id=call_id, status=status, raw_output=bounded_jsonable(output)
    )
