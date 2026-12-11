"""Run a saved workflow against the current agent's prepared tools."""

from __future__ import annotations

import json
from dataclasses import dataclass, replace

from pydantic import JsonValue, ValidationError
from pydantic_ai import RunContext
from pydantic_ai.exceptions import ToolFailed, UserError
from pydantic_ai.messages import ToolCallPart
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import AbstractToolset, ToolsetTool
from pydantic_ai_harness._code_tools import BUILTIN_NAMES, can_be_sandboxed, sanitize_tool_name
from pydantic_ai_harness.code_mode import FOLD_INTO_CODE_MODE, CodeModeToolset

from .code_mode import RUN_WORKFLOW_TOOL_NAME, bind_code_script, current_code_script
from .workflow_store import Workflow


@dataclass
class _WorkflowTools(AbstractToolset[AgentDepsT]):
    """Borrow prepared tools for a fresh sandbox without reopening their resources."""

    source: AbstractToolset[AgentDepsT]
    tools: dict[str, ToolsetTool[AgentDepsT]]

    @property
    def id(self) -> None:
        return None

    async def get_tools(self, ctx: RunContext[AgentDepsT]) -> dict[str, ToolsetTool[AgentDepsT]]:
        return self.tools

    async def call_tool(
        self,
        name: str,
        tool_args: dict[str, object],
        ctx: RunContext[AgentDepsT],
        tool: ToolsetTool[AgentDepsT],
    ) -> object:
        return await self.source.call_tool(name, tool_args, ctx, tool)


async def execute_workflow(
    ctx: RunContext[AgentDepsT], workflow: Workflow, arguments: dict[str, JsonValue]
) -> object:
    active = current_code_script()
    if active is not None and active.tool_name == RUN_WORKFLOW_TOOL_NAME:
        raise ToolFailed("A workflow cannot call another workflow.")

    try:
        workflow.input_validator().validate_python(arguments)
        json.dumps(arguments, allow_nan=False)
    except (UserError, ValidationError, ValueError, RecursionError) as exc:
        raise ToolFailed(f"Invalid arguments for workflow {workflow.name!r}: {exc}") from exc

    manager = ctx.tool_manager
    if manager is None or manager.tools is None or ctx.tool_call_id is None:
        raise ToolFailed("A workflow needs an active agent tool call.")
    code_mode = CodeModeToolset.from_run_context(ctx)
    source = code_mode.wrapped if code_mode is not None else manager.toolset
    available = await source.get_tools(ctx) if code_mode is not None else manager.tools

    selected: dict[str, ToolsetTool[AgentDepsT]] = {}
    aliases: set[str] = set()
    for name in workflow.required_tools:
        tool = available.get(name)
        alias = sanitize_tool_name(name)
        if name in selected or tool is None or alias in BUILTIN_NAMES or alias == "inputs":
            continue
        definition = tool.tool_def
        metadata = definition.metadata or {}
        if "code_arg_name" in metadata:
            definition = replace(definition, metadata={**metadata, FOLD_INTO_CODE_MODE: True})
        if not can_be_sandboxed(definition) or not ctx.is_tool_available(definition):
            continue
        if alias in aliases:
            raise ToolFailed(f"Multiple required tools map to the Python name {alias!r}.")
        aliases.add(alias)
        selected[name] = replace(tool, tool_def=definition)

    missing = sorted(set(workflow.required_tools) - selected.keys())
    if missing:
        raise ToolFailed(
            f"Workflow {workflow.name!r} requires unavailable tools: {', '.join(missing)}."
        )

    runner = CodeModeToolset(
        wrapped=_WorkflowTools(source, selected),
        tool_selector=lambda _ctx, _tool: True,
        dynamic_catalog=False,
    )
    code = f"inputs = {arguments!r}\n{workflow.code}"
    call = ToolCallPart(
        RUN_WORKFLOW_TOOL_NAME, {"code": workflow.code}, tool_call_id=ctx.tool_call_id
    )
    with bind_code_script(ctx.run_id, call):
        async with runner:
            tools = await runner.get_tools(ctx)
            return await runner.call_tool("run_code", {"code": code}, ctx, tools["run_code"])
