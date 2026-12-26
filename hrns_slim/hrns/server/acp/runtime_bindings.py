"""What tools and subagents find in their context while the main agent runs for a session."""

from __future__ import annotations

from collections.abc import AsyncIterable, Generator
from contextlib import contextmanager
from functools import partial
from typing import TYPE_CHECKING

from pydantic_ai import Agent, DeferredToolRequests, DeferredToolResults
from pydantic_ai.messages import AgentStreamEvent
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT, RunContext

from hrns.server.capabilities import (
    SubAgentModelContext,
    bind_invoked_skills,
    bind_plan_store,
    bind_session_title,
    bind_subagent_deferred_handler,
    bind_subagent_event_handler,
    bind_subagent_lifecycle,
    bind_subagent_messenger,
    bind_subagent_model_context,
    bind_subagent_tasks,
)

from ..code_mode import bind_code_mode
from ..models import ResolvedModel, merge_settings
from .runtime_subagents import SubagentSessionRegistry
from .runtime_types import _TurnState
from .session import SessionState

if TYPE_CHECKING:
    from .runtime import SessionRuntime


def _subagent_models(
    runtime: SessionRuntime[AgentDepsT, OutputDataT],
    state: SessionState[AgentDepsT],
    resolved_model: ResolvedModel | None,
) -> SubAgentModelContext | None:
    resolver = runtime.config.resolver
    if resolver is None:
        return None
    agent = runtime.agent
    agent_settings = agent.model_settings if isinstance(agent, Agent) else None
    base_settings = agent_settings if not callable(agent_settings) else None
    resolved_settings = resolved_model.settings if resolved_model is not None else None
    return SubAgentModelContext(
        resolver=resolver,
        current_model_id=state.model,
        current_setting_selections=state.setting_selections,
        base_model_settings=base_settings,
        resolved_model_settings=lambda: merge_settings(
            base_settings,
            merge_settings(resolved_settings, runtime.config.resolver_settings(state)),
        ),
    )


@contextmanager
def bind_session_run(
    runtime: SessionRuntime[AgentDepsT, OutputDataT],
    turn: _TurnState,
    registry: SubagentSessionRegistry,
    resolved_model: ResolvedModel | None,
) -> Generator[None]:
    """Bind the session's state, and route the subagents a run starts to ``registry``."""
    state = runtime.state

    async def handle_stream(
        call_id_path: tuple[str, ...],
        _agent_path: tuple[str, ...],
        child_ctx: RunContext[object],
        events: AsyncIterable[AgentStreamEvent],
    ) -> None:
        await registry.stream_events(call_id_path, events, partial(runtime.shells.track, child_ctx))

    async def handle_deferred(
        call_id_path: tuple[str, ...],
        _agent_path: tuple[str, ...],
        requests: DeferredToolRequests,
    ) -> DeferredToolResults:
        child = registry.by_tool_call(call_id_path[0]) if call_id_path else None
        return await runtime.approvals.resolve_subagent_deferred(turn, state, child, requests)

    in_background = runtime.subagents.client_shows_subagents()
    with (
        bind_plan_store(state.plan),
        bind_session_title(runtime.rename),
        bind_invoked_skills(state.invoked_skills),
        bind_subagent_event_handler(handle_stream),
        bind_subagent_deferred_handler(handle_deferred),
        bind_subagent_lifecycle(registry),
        bind_subagent_tasks(runtime.subagents.tasks if in_background else None),
        bind_subagent_messenger(runtime.subagents.messages.send_from_agent),
        bind_subagent_model_context(_subagent_models(runtime, state, resolved_model)),
        bind_code_mode(runtime.code_mode),
    ):
        yield
