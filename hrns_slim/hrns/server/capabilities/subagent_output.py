"""Per-call Pydantic output for Harness subagent runs."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Sequence
from contextvars import ContextVar
from dataclasses import dataclass, replace
from typing import TypeVar, overload

from pydantic_ai import DeferredToolRequests, ModelRetry, StructuredDict
from pydantic_ai.agent import AbstractAgent, WrapperAgent
from pydantic_ai.exceptions import ToolFailed, UserError
from pydantic_ai.messages import UserContent
from pydantic_ai.output import OutputSpec
from pydantic_ai.run import AgentRunResult
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai.toolsets import ToolsetTool
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.sub_agents import SubAgent, SubAgents, SubAgentToolset

from ..usage_budget import SharedUsageLimits

RunOutput = TypeVar("RunOutput")


@dataclass
class _RequestedOutput:
    run_id: str | None
    tool_call_id: str
    output_type: type[dict[str, object]]
    value: dict[str, object] | None = None


requested_output: ContextVar[_RequestedOutput | None] = ContextVar(
    "hrns_subagent_requested_output", default=None
)


#: Counts one background child's usage. The run that started it may end first, so its own
#: usage cannot include the child's.
background_usage: ContextVar[RunUsage | None] = ContextVar(
    "hrns_subagent_background_usage", default=None
)


def compile_output_schema(
    schema: object, run_id: str | None, tool_call_id: str
) -> _RequestedOutput | None:
    if schema is None:
        return None
    if not isinstance(schema, dict):
        raise ToolFailed("`output_schema` must be a JSON Schema object.")
    try:
        return _RequestedOutput(
            run_id, tool_call_id, StructuredDict(schema, name="final_result", validate=True)
        )
    except (UserError, ValueError, TypeError, RecursionError) as exc:
        raise ToolFailed(f"Invalid `output_schema`: {exc}") from exc


def limit_tool_output(ctx: RunContext[AgentDepsT], _tool: ToolDefinition) -> bool:
    output = requested_output.get()
    return output is None or (ctx.run_id, ctx.tool_call_id) != (output.run_id, output.tool_call_id)


class _StructuredOutputAgent(WrapperAgent[AgentDepsT, object]):
    def __init__(
        self, wrapped: AbstractAgent[AgentDepsT, object], output: _RequestedOutput
    ) -> None:
        super().__init__(wrapped)
        self._output = output

    @overload
    async def run(
        self,
        user_prompt: str | Sequence[UserContent] | None = None,
        *,
        output_type: None = None,
        **kwargs: object,
    ) -> AgentRunResult[object]: ...

    @overload
    async def run(
        self,
        user_prompt: str | Sequence[UserContent] | None = None,
        *,
        output_type: OutputSpec[RunOutput],
        **kwargs: object,
    ) -> AgentRunResult[RunOutput]: ...

    async def run(
        self,
        user_prompt: str | Sequence[UserContent] | None = None,
        *,
        output_type: OutputSpec[RunOutput] | None = None,
        **kwargs: object,
    ) -> AgentRunResult[object] | AgentRunResult[RunOutput]:
        if output_type is not None:
            run_typed: Callable[..., Awaitable[AgentRunResult[RunOutput]]] = self.wrapped.run
            return await run_typed(user_prompt, output_type=output_type, **kwargs)
        run: Callable[..., Awaitable[AgentRunResult[object]]] = self.wrapped.run
        result = await run(
            user_prompt, output_type=[self._output.output_type, DeferredToolRequests], **kwargs
        )
        if isinstance(result.output, dict):
            self._output.value = result.output
        return result


class _StructuredSubAgentToolset(SubAgentToolset[AgentDepsT]):
    def _prepare_delegate(
        self, ctx: RunContext[AgentDepsT], tool_def: ToolDefinition
    ) -> ToolDefinition | None:
        prepared = super()._prepare_delegate(ctx, tool_def)
        if prepared is None:
            return None
        schema = {**prepared.parameters_json_schema}
        schema["properties"] = {
            **schema.get("properties", {}),
            "output_schema": {
                "type": ["object", "null"],
                "default": None,
                "description": (
                    "Optional object JSON Schema for the child response. The call returns "
                    "a validated dictionary when supplied, or text when omitted."
                ),
            },
        }
        # Code Mode generates one signature for this tool. Its return type depends
        # on the schema passed at runtime, which that signature cannot express.
        return replace(prepared, parameters_json_schema=schema, return_schema={})

    def _resolve_agent(self, ctx: RunContext[AgentDepsT], agent_name: str) -> SubAgent[AgentDepsT]:
        agent = super()._resolve_agent(ctx, agent_name)
        output = requested_output.get()
        if output is None:
            return agent
        return replace(agent, agent=_StructuredOutputAgent(agent.agent, output))

    async def call_tool(
        self,
        name: str,
        tool_args: dict[str, object],
        ctx: RunContext[AgentDepsT],
        tool: ToolsetTool[AgentDepsT],
    ) -> object:
        usage = background_usage.get()
        if usage is not None and name == self._tool_name:
            limits = ctx.usage_limits
            if isinstance(limits, SharedUsageLimits):
                limits = limits.for_new_run()
                limits.track(usage)
            ctx = replace(ctx, usage=usage, usage_limits=limits)
        output = requested_output.get()
        if output is None or name != self._tool_name:
            return await super().call_tool(name, tool_args, ctx, tool)
        try:
            result = await super().call_tool(name, tool_args, ctx, tool)
        except (ModelRetry, UserError) as exc:
            raise ToolFailed(str(exc)) from exc
        if output.value is None:
            raise ToolFailed(str(result))
        return output.value


class StructuredSubAgents(SubAgents[AgentDepsT]):
    """Use the Harness delegation lifecycle with a per-call child agent wrapper."""

    async def call_delegate(self, ctx: RunContext[AgentDepsT], args: dict[str, object]) -> object:
        """Call the delegation tool outside a model's tool call."""
        toolset = self._make_toolset()
        tool = (await toolset.get_tools(ctx)).get(self.tool_name) if toolset is not None else None
        if toolset is None or tool is None:
            raise ModelRetry("Delegation is not available.")
        return await toolset.call_tool(self.tool_name, args, ctx, tool)

    def _make_toolset(self) -> SubAgentToolset[AgentDepsT] | None:
        # Match the Harness factory so workspace, budgets, deferred state, and usage
        # still flow through its delegation implementation for text and structured calls.
        if not self._has_delegates():
            return None
        return _StructuredSubAgentToolset(
            agents=self._by_name,
            forward_usage=self.forward_usage,
            inherit_tools=self.inherit_tools,
            shared_capabilities=self.shared_capabilities,
            event_stream_handler=self.event_stream_handler,
            tool_name=self.tool_name,
            tool_retries=self.max_retries,
            contain_errors=self.contain_errors,
            call_counts=self._call_counts,
            models=self._menu,
            include_self=self.include_self,
            max_depth=self.max_depth,
            id=self.id,
            task_control=self.task_control,
            dynamic_agents=self.dynamic_agents,
            created=self._created,
            workspace_resolver=self.workspace_resolver,
            forward_deferred_calls=self.forward_deferred_calls,
            deferred_state_store=self._deferred_state_store,
            _record_delegation=self._delegate
            if self.include_self or self.dynamic_agents is not None or self.task_control is not None
            else None,
        )
