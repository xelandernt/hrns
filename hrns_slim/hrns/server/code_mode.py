"""Tool selection shared by the main session and its delegated agents."""

from __future__ import annotations

from collections.abc import Generator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass

from pydantic_ai.capabilities import AbstractCapability, CombinedCapability, Hooks
from pydantic_ai.capabilities.abstract import ValidatedToolArgs, WrapToolExecuteHandler
from pydantic_ai.messages import CapabilityEvent, ToolCallPart, ToolReturn
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition, ToolDenied

_enabled: ContextVar[bool] = ContextVar("hrns_code_mode_enabled", default=False)
_script: ContextVar[ToolCallPart | None] = ContextVar("hrns_code_script", default=None)
_READ_TOOLS = frozenset({"read_file", "list_files", "grep"})
MCP_SERVER_METADATA = "hrns_mcp_server"
RUN_CODE_KIND = "code_mode.run_code"


@dataclass(kw_only=True)
class NestedToolCompleted(CapabilityEvent, namespace="hrns.code_mode", name="tool_completed"):
    script_id: str
    call: ToolCallPart
    output: object


def current_code_script() -> ToolCallPart | None:
    return _script.get()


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

    def select(_ctx: RunContext[AgentDepsT], tool: ToolDefinition) -> bool:
        return tool.name in _READ_TOOLS or MCP_SERVER_METADATA in (tool.metadata or {})

    async def track_script(
        _ctx: RunContext[AgentDepsT],
        /,
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: ValidatedToolArgs,
        handler: WrapToolExecuteHandler,
    ) -> object:
        if tool_def.tool_kind != RUN_CODE_KIND:
            return await handler(args)
        token = _script.set(call)
        try:
            return await handler(args)
        finally:
            _script.reset(token)

    async def report_completed(
        ctx: RunContext[AgentDepsT],
        /,
        *,
        call: ToolCallPart,
        tool_def: ToolDefinition,
        args: ValidatedToolArgs,
        result: object,
    ) -> object:
        script = current_code_script()
        if (
            script is not None
            and tool_def.tool_kind != RUN_CODE_KIND
            and not isinstance(result, ToolDenied)
        ):
            await ctx.emit(
                NestedToolCompleted(
                    script_id=script.tool_call_id,
                    call=call,
                    output=result.return_value if isinstance(result, ToolReturn) else result,
                )
            )
        return result

    return CombinedCapability[AgentDepsT](
        [
            CodeMode[AgentDepsT](tools=select),
            Hooks[AgentDepsT](tool_execute=track_script, after_tool_execute=report_completed),
        ]
    )
