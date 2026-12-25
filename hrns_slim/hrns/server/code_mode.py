"""Tool selection shared by the main session and its delegated agents."""

from __future__ import annotations

from collections.abc import Generator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass

from pydantic_ai.capabilities import AbstractCapability, CombinedCapability, Hooks, SetToolMetadata
from pydantic_ai.capabilities.abstract import ValidatedToolArgs, WrapToolExecuteHandler
from pydantic_ai.messages import CapabilityEvent, ToolCallPart, ToolReturn
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition, ToolDenied

_enabled: ContextVar[bool] = ContextVar("hrns_code_mode_enabled", default=False)
_script: ContextVar[tuple[str | None, ToolCallPart] | None] = ContextVar(
    "hrns_code_script", default=None
)
_DIRECT_TOOLS = frozenset(
    {"ask_user_question", "load_capability", "message_subagent", "search_tools"}
)
RUN_CODE_KIND = "code_mode.run_code"
RUN_WORKFLOW_TOOL_NAME = "run_workflow"

_CODE_MODE_EFFICIENCY_INSTRUCTIONS = (
    "Code Mode efficiency:\n"
    "- Combine independent async calls (`read_file`, `grep`, `shell`) into one `run_code` snippet "
    "with `import asyncio` and `await asyncio.gather(...)` rather than making one tool call per "
    "turn. Filter or slice large outputs in Python before returning them.\n"
    "- Keep scripts minimal and direct—avoid wrapper boilerplate or unnecessary `list_files('.')` "
    "calls on large repositories.\n"
    "- Check function signatures in the catalog: only `async def` functions use `await`; sync "
    "functions (`edit_file`, `write_file`, `apply_changes`) are called directly without `await`. "
    "Use raw triple-quoted strings (`r'''...'''`) for shell commands containing quotes or newlines."
)


@dataclass
class _CodeModeEfficiency(AbstractCapability[AgentDepsT]):
    """Concise guidance for batching and avoiding common sandbox mistakes in Code Mode."""

    def get_instructions(self) -> str:
        return _CODE_MODE_EFFICIENCY_INSTRUCTIONS


@dataclass(kw_only=True)
class NestedToolCompleted(CapabilityEvent, namespace="hrns.code_mode", name="tool_completed"):
    script_id: str | None
    call: ToolCallPart
    output: object


def current_code_script() -> ToolCallPart | None:
    active = _script.get()
    return active[1] if active is not None else None


@contextmanager
def bind_code_script(run_id: str | None, call: ToolCallPart) -> Generator[None]:
    token = _script.set((run_id, call))
    try:
        yield
    finally:
        _script.reset(token)


def code_script_tracking(_ctx: RunContext[AgentDepsT]) -> Hooks[AgentDepsT]:
    async def track_script(
        ctx: RunContext[AgentDepsT],
        /,
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: ValidatedToolArgs,
        handler: WrapToolExecuteHandler,
    ) -> object:
        if tool_def.tool_kind != RUN_CODE_KIND:
            return await handler(args)
        with bind_code_script(ctx.run_id, call):
            return await handler(args)

    async def report_completed(
        ctx: RunContext[AgentDepsT],
        /,
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: ValidatedToolArgs,
        result: object,
    ) -> object:
        active = _script.get()
        if (
            active is not None
            and active[0] == ctx.run_id
            and tool_def.tool_kind != RUN_CODE_KIND
            and not isinstance(result, ToolDenied)
        ):
            await ctx.emit(
                NestedToolCompleted(
                    script_id=(
                        None
                        if active[1].tool_name == RUN_WORKFLOW_TOOL_NAME
                        else active[1].tool_call_id
                    ),
                    call=call,
                    output=result.return_value if isinstance(result, ToolReturn) else result,
                )
            )
        return result

    return Hooks(tool_execute=track_script, after_tool_execute=report_completed)


@contextmanager
def bind_code_mode(enabled: bool) -> Generator[None]:
    token = _enabled.set(enabled)
    try:
        yield
    finally:
        _enabled.reset(token)


def code_mode_for_run(_ctx: RunContext[AgentDepsT]) -> AbstractCapability[AgentDepsT] | None:
    if not _enabled.get():
        return None

    from pydantic_ai_harness import CodeMode
    from pydantic_ai_harness._code_tools import BUILTIN_NAMES, sanitize_tool_name
    from pydantic_ai_harness.code_mode import FOLD_INTO_CODE_MODE

    def select(_ctx: RunContext[AgentDepsT], tool: ToolDefinition) -> bool:
        return tool.name not in _DIRECT_TOOLS and sanitize_tool_name(tool.name) not in BUILTIN_NAMES

    def executes_code(ctx: RunContext[AgentDepsT], tool: ToolDefinition) -> bool:
        return select(ctx, tool) and "code_arg_name" in (tool.metadata or {})

    return CombinedCapability[AgentDepsT](
        [
            CodeMode[AgentDepsT](tools=select),
            SetToolMetadata[AgentDepsT](tools=executes_code, **{FOLD_INTO_CODE_MODE: True}),
            code_script_tracking(_ctx),
            _CodeModeEfficiency[AgentDepsT](),
        ]
    )
