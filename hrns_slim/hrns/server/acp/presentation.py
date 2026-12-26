"""Map Pydantic AI tool calls onto ACP's rich tool-call presentation fields."""

from __future__ import annotations

import os.path
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace

from acp import schema
from pydantic_ai.messages import ToolCallPart

from .updates import ToolCallContent, tool_diff_content

_TITLE_PREVIEW_LIMIT = 80


@dataclass(frozen=True, kw_only=True)
class ToolCallPresentation:
    """How a tool call should be shown in an ACP client."""

    kind: schema.ToolKind | None = None
    title: str | None = None
    locations: tuple[schema.ToolCallLocation, ...] = ()
    content: tuple[ToolCallContent, ...] = ()


# A function deciding how to present a tool call, or ``None`` to leave it to generic rendering.
ToolCallPresenter = Callable[[ToolCallPart], ToolCallPresentation | None]


def _nonempty_str(args: Mapping[str, object], key: str) -> str | None:
    value = args.get(key)
    return value if isinstance(value, str) and value else None


def _any_str(args: Mapping[str, object], key: str) -> str | None:
    value = args.get(key)
    return value if isinstance(value, str) else None


def _preview(text: str, *, limit: int = _TITLE_PREVIEW_LIMIT) -> str:
    collapsed = " ".join(text.split())
    if len(collapsed) <= limit:
        return collapsed
    return collapsed[: limit - 1] + "…"


def _count_label(count: int, singular: str, plural: str) -> str:
    return f"{count} {singular if count == 1 else plural}"


def _location(path: str) -> schema.ToolCallLocation:
    return schema.ToolCallLocation(path=path)


def _replacement_diffs(
    path: str, entry: Mapping[str, object]
) -> list[schema.FileEditToolCallContent]:
    replacements = entry.get("replacements")
    if isinstance(replacements, list):
        diffs: list[schema.FileEditToolCallContent] = []
        for item in replacements:
            if not isinstance(item, Mapping):
                continue
            old_text = _nonempty_str(item, "old_text")
            new_text = _any_str(item, "new_text")
            if old_text is not None and new_text is not None:
                diffs.append(tool_diff_content(path=path, new_text=new_text, old_text=old_text))
        return diffs
    old_text = _nonempty_str(entry, "old_text")
    new_text = _any_str(entry, "new_text")
    if old_text is not None and new_text is not None:
        return [tool_diff_content(path=path, new_text=new_text, old_text=old_text)]
    return []


def _present_read(args: Mapping[str, object]) -> ToolCallPresentation | None:
    path = _nonempty_str(args, "path")
    if path is None:
        return None
    return ToolCallPresentation(
        kind="read",
        title=f"Read {path}",
        locations=(_location(path),),
    )


def _present_edit(args: Mapping[str, object]) -> ToolCallPresentation | None:
    path = _nonempty_str(args, "path")
    if path is None:
        return None
    diffs = _replacement_diffs(path, args)
    if not diffs:
        return None
    return ToolCallPresentation(
        kind="edit",
        title=f"Edit {path}",
        locations=(_location(path),),
        content=tuple(diffs),
    )


def _present_write(args: Mapping[str, object]) -> ToolCallPresentation | None:
    path = _nonempty_str(args, "path")
    content = _any_str(args, "content")
    if path is None or content is None:
        return None
    diff = tool_diff_content(path=path, new_text=content)
    return ToolCallPresentation(
        kind="edit",
        title=f"Write {path}",
        locations=(_location(path),),
        content=(diff,),
    )


def _present_apply_changes(args: Mapping[str, object]) -> ToolCallPresentation | None:
    changes = args.get("changes")
    if not isinstance(changes, list) or not changes:
        return None
    locations: list[schema.ToolCallLocation] = []
    seen_paths: set[str] = set()
    content: list[ToolCallContent] = []
    valid_entries = 0
    for entry in changes:
        if not isinstance(entry, Mapping):
            continue
        path = _nonempty_str(entry, "path")
        if path is None:
            continue
        kind = _nonempty_str(entry, "kind")
        if kind == "write":
            body = _any_str(entry, "content")
            if body is None:
                continue
            content.append(tool_diff_content(path=path, new_text=body))
        elif kind == "edit":
            diffs = _replacement_diffs(path, entry)
            if not diffs:
                continue
            content.extend(diffs)
        else:
            continue
        valid_entries += 1
        if path not in seen_paths:
            seen_paths.add(path)
            locations.append(_location(path))
    if not valid_entries:
        return None
    if valid_entries == 1 and locations:
        title = f"Apply changes to {locations[0].path}"
    else:
        title = f"Apply {_count_label(valid_entries, 'file change', 'file changes')}"
    return ToolCallPresentation(
        kind="edit",
        title=title,
        locations=tuple(locations),
        content=tuple(content),
    )


def _present_create_directory(args: Mapping[str, object]) -> ToolCallPresentation | None:
    path = _nonempty_str(args, "path")
    if path is None:
        return None
    return ToolCallPresentation(
        kind="other",
        title=f"Create directory {path}",
        locations=(_location(path),),
    )


def _present_list(args: Mapping[str, object]) -> ToolCallPresentation | None:
    path = _nonempty_str(args, "path")
    locations = (_location(path),) if path is not None else ()
    title = f"List {path}" if path is not None else "List files"
    return ToolCallPresentation(kind="search", title=title, locations=locations)


def _present_grep(args: Mapping[str, object]) -> ToolCallPresentation | None:
    pattern = _nonempty_str(args, "pattern")
    if pattern is None:
        return None
    path = _nonempty_str(args, "path")
    locations = (_location(path),) if path is not None else ()
    preview = _preview(pattern)
    title = f"Search {preview} in {path}" if path is not None else f"Search {preview}"
    return ToolCallPresentation(kind="search", title=title, locations=locations)


def _present_run(args: Mapping[str, object]) -> ToolCallPresentation | None:
    command = _nonempty_str(args, "command")
    if command is None:
        return None
    return ToolCallPresentation(kind="execute", title=f"Run {_preview(command)}")


def _present_command_ref(args: Mapping[str, object]) -> ToolCallPresentation | None:
    command_id = _nonempty_str(args, "command_id")
    if command_id is None:
        return None
    return ToolCallPresentation(kind="execute", title=f"Command {command_id}")


def _present_delegate(args: Mapping[str, object]) -> ToolCallPresentation | None:
    agent = _nonempty_str(args, "agent_name")
    if agent is None:
        return None
    task = _nonempty_str(args, "task")
    title = f"Delegate to {agent}: {_preview(task)}" if task is not None else f"Delegate to {agent}"
    return ToolCallPresentation(kind="other", title=title)


def _present_message_subagent(args: Mapping[str, object]) -> ToolCallPresentation | None:
    message = _nonempty_str(args, "message")
    if message is None:
        return None
    return ToolCallPresentation(kind="other", title=f"Message subagent: {_preview(message)}")


def _present_list_models(_args: Mapping[str, object]) -> ToolCallPresentation:
    return ToolCallPresentation(kind="read", title="List models")


def _present_ask_user(args: Mapping[str, object]) -> ToolCallPresentation:
    questions = args.get("questions")
    if isinstance(questions, list) and questions:
        first_header = (
            _nonempty_str(questions[0], "header") if isinstance(questions[0], Mapping) else None
        )
        if len(questions) == 1 and first_header is not None:
            title = f"Ask user: {first_header}"
        else:
            title = f"Ask {_count_label(len(questions), 'question', 'questions')}"
    else:
        title = "Ask user"
    return ToolCallPresentation(kind="other", title=title)


def _present_read_plan(_args: Mapping[str, object]) -> ToolCallPresentation:
    return ToolCallPresentation(kind="read", title="Read plan")


def _present_write_plan(args: Mapping[str, object]) -> ToolCallPresentation:
    items = args.get("items")
    if isinstance(items, list):
        title = (
            "Clear plan"
            if not items
            else f"Update plan ({_count_label(len(items), 'step', 'steps')})"
        )
    else:
        title = "Update plan"
    return ToolCallPresentation(kind="think", title=title)


def _present_load_capability(args: Mapping[str, object]) -> ToolCallPresentation:
    cap_id = _nonempty_str(args, "id")
    title = f"Load capability {cap_id}" if cap_id is not None else "Load capability"
    return ToolCallPresentation(kind="read", title=title)


def _present_read_skill_resource(args: Mapping[str, object]) -> ToolCallPresentation:
    skill = _nonempty_str(args, "skill_name")
    resource = _nonempty_str(args, "resource_name")
    if skill is not None and resource is not None:
        title = f"Read skill resource {skill}/{resource}"
    elif skill is not None:
        title = f"Read skill resource {skill}"
    else:
        title = "Read skill resource"
    return ToolCallPresentation(kind="read", title=title)


def _present_run_skill_script(args: Mapping[str, object]) -> ToolCallPresentation:
    skill = _nonempty_str(args, "skill_name")
    script = _nonempty_str(args, "script_name")
    if skill is not None and script is not None:
        title = f"Run skill script {skill}/{script}"
    elif skill is not None:
        title = f"Run skill script {skill}"
    else:
        title = "Run skill script"
    return ToolCallPresentation(kind="execute", title=title)


def _present_search_tools(args: Mapping[str, object]) -> ToolCallPresentation:
    queries = args.get("queries")
    first = (
        queries[0]
        if isinstance(queries, Sequence)
        and not isinstance(queries, (str, bytes))
        and queries
        and isinstance(queries[0], str)
        and queries[0]
        else None
    )
    title = f"Search tools: {_preview(first)}" if first is not None else "Search tools"
    return ToolCallPresentation(kind="search", title=title)


def _present_read_tool_result(_args: Mapping[str, object]) -> ToolCallPresentation:
    return ToolCallPresentation(kind="read", title="Read tool result")


def _present_grep_tool_result(args: Mapping[str, object]) -> ToolCallPresentation:
    pattern = _nonempty_str(args, "pattern")
    title = (
        f"Search tool result: {_preview(pattern)}" if pattern is not None else "Search tool result"
    )
    return ToolCallPresentation(kind="search", title=title)


_HANDLERS: dict[str, Callable[[Mapping[str, object]], ToolCallPresentation | None]] = {
    "read_file": _present_read,
    "file_info": _present_read,
    "edit_file": _present_edit,
    "write_file": _present_write,
    "apply_changes": _present_apply_changes,
    "create_directory": _present_create_directory,
    "list_files": _present_list,
    "list_directory": _present_list,
    "grep": _present_grep,
    "search_files": _present_grep,
    "find_files": _present_grep,
    "shell": _present_run,
    "run_command": _present_run,
    "start_command": _present_run,
    "check_command": _present_command_ref,
    "stop_command": _present_command_ref,
    "delegate_task": _present_delegate,
    "message_subagent": _present_message_subagent,
    "list_models": _present_list_models,
    "ask_user_question": _present_ask_user,
    "read_plan": _present_read_plan,
    "write_plan": _present_write_plan,
    "load_capability": _present_load_capability,
    "read_skill_resource": _present_read_skill_resource,
    "run_skill_script": _present_run_skill_script,
    "search_tools": _present_search_tools,
    "read_tool_result": _present_read_tool_result,
    "grep_tool_result": _present_grep_tool_result,
}


def default_coding_presenter(call: ToolCallPart) -> ToolCallPresentation | None:
    """Present a recognized coding or capability tool call, else ``None``."""
    handler = _HANDLERS.get(call.tool_name)
    if handler is None:
        return None
    return handler(call.args_as_dict())


def chain_presenters(*presenters: ToolCallPresenter) -> ToolCallPresenter:
    """Combine presenters, using the first one that returns a presentation."""

    def presenter(call: ToolCallPart) -> ToolCallPresentation | None:
        for candidate in presenters:
            result = candidate(call)
            if result is not None:
                return result
        return None

    return presenter


def _resolve_within(path: str, cwd: str) -> str | None:
    """Resolve a relative path against ``cwd``, or ``None`` if it escapes it."""
    if os.path.isabs(path):
        return path
    resolved = os.path.normpath(os.path.join(cwd, path))
    relative = os.path.relpath(resolved, os.path.normpath(cwd))
    if relative == os.pardir or relative.startswith(os.pardir + os.sep):
        return None
    return resolved


def _within_content(item: ToolCallContent, cwd: str) -> ToolCallContent | None:
    if isinstance(item, schema.FileEditToolCallContent):
        resolved = _resolve_within(item.path, cwd)
        return None if resolved is None else item.model_copy(update={"path": resolved})
    return item


def absolutize(presentation: ToolCallPresentation, cwd: str) -> ToolCallPresentation:
    """Resolve a presentation's workspace-relative paths against the session ``cwd``."""
    locations = tuple(
        loc.model_copy(update={"path": resolved})
        for loc in presentation.locations
        if (resolved := _resolve_within(loc.path, cwd)) is not None
    )
    content = tuple(
        item
        for item in (_within_content(entry, cwd) for entry in presentation.content)
        if item is not None
    )
    return replace(presentation, locations=locations, content=content)
