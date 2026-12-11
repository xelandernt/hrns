"""Standard ACP content for scripts and the tool calls they make."""

from __future__ import annotations

import ast
import re
from collections.abc import Callable, Iterator

from acp import schema
from pydantic_ai.messages import ToolCallPart, ToolReturnPart

from ..code_mode import RUN_WORKFLOW_TOOL_NAME
from . import updates
from .runtime_types import _shell_tool_result, _ShellOutcome, _ToolCallFields
from .serialize import MAX_RAW_FIELD_CHARS, bounded_jsonable, bounded_shell_output

CODE_CALL_META = "hrns/code_mode/call"


def tool_input(call: ToolCallPart) -> object:
    if call.tool_name == "run_code" and isinstance(code := call.args_as_dict().get("code"), str):
        return {"code": bounded_shell_output(code)}
    return bounded_jsonable(call.args)


def script_call_details(
    script: ToolCallPart, call: ToolCallPart
) -> tuple[list[updates.ToolCallContent], dict[str, object] | None]:
    info: dict[str, object] = {"script_id": script.tool_call_id}
    meta: dict[str, object] | None = (
        None if script.tool_name == RUN_WORKFLOW_TOOL_NAME else {CODE_CALL_META: info}
    )
    content: list[updates.ToolCallContent] = []
    source = script.args_as_dict().get("code")
    if not isinstance(source, str) or len(source) > MAX_RAW_FIELD_CHARS:
        return content, meta

    # Harness does not forward Monty's source position to the approval handler.
    # Infer candidate sites from direct calls. A non-call reference may alias
    # the tool, so the sites in this feed may not account for the invocation.
    name = re.sub(r"\W", "_", call.tool_name)
    try:
        syntax = ast.parse(source)
    except (SyntaxError, ValueError, RecursionError):
        return content, meta
    reference_count = 0
    call_sites: list[tuple[int, int]] = []
    for node in ast.walk(syntax):
        if isinstance(node, ast.Name) and node.id == name:
            reference_count += 1
        elif (
            isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == name
        ):
            call_sites.append((node.lineno, node.end_lineno or node.lineno))
    if not call_sites or len(call_sites) != reference_count:
        return content, meta

    candidates = sorted(set(call_sites))
    if len(candidates) > 1:
        info.update(candidates=candidates, inferred=True)
    else:
        ((first, last),) = candidates
        info.update(line=first, end_line=last, inferred=True)
        lines = source.splitlines()[first - 1 : min(last, first + 3)]
        excerpt = "\n".join(
            f"{'→' if number == first else ' '} {number}  {line[:240]}"
            for number, line in enumerate(lines, first)
        )
        if last >= first + 4:
            excerpt += "\n  …"
        content.append(updates.tool_text_content(f"Possible Python call site\n{excerpt}"))
    return content, meta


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
    if (
        part.tool_name in {"run_code", RUN_WORKFLOW_TOOL_NAME}
        and isinstance(calls, dict)
        and isinstance(returns, dict)
    ):
        for call in calls.values():
            if not isinstance(call, ToolCallPart):
                continue
            result = returns.get(call.tool_call_id)
            succeeded = isinstance(result, ToolReturnPart) and result.outcome == "success"
            yield from settle_nested_tool(
                call,
                part.tool_call_id if part.tool_name == "run_code" else None,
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
    script_id: str | None,
    status: schema.ToolCallStatus,
    output: object,
    fields_for: Callable[[ToolCallPart], _ToolCallFields],
    *,
    started: set[str],
    resulted: set[str],
    shell_outcome: _ShellOutcome | None = None,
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
            meta={CODE_CALL_META: {"script_id": script_id}} if script_id is not None else None,
        )
    resulted.add(call_id)
    content = meta = None
    raw_output = bounded_jsonable(output)
    if shell_outcome is not None and status == "completed":
        status, content, meta = _shell_tool_result(shell_outcome, output)
        if call.tool_name == "shell" and isinstance(output, str):
            raw_output = bounded_shell_output(output)
    yield updates.update_tool_call(
        tool_call_id=call_id,
        status=status,
        content=content,
        raw_output=raw_output,
        meta=meta if script_id is not None else None,
    )
