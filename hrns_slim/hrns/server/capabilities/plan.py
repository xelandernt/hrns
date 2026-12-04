"""Agent-owned plan, independent of client protocols."""

from __future__ import annotations

from collections.abc import Generator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field, replace
from typing import Literal

from pydantic import BaseModel, ConfigDict, Field
from pydantic_ai import CapabilityEvent, RunContext
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import FunctionToolset


class PlanItem(BaseModel):
    """One entry in an ordered plan snapshot."""

    model_config = ConfigDict(frozen=True)

    content: str = Field(min_length=1)
    priority: Literal["high", "medium", "low"] = "medium"
    status: Literal["pending", "in_progress", "completed"] = "pending"


@dataclass
class PlanStore:
    """Reusable in-memory state; use a separate store for each conversation."""

    items: tuple[PlanItem, ...] = ()


@dataclass(kw_only=True)
class PlanUpdated(CapabilityEvent, namespace="hrns.plan", name="updated"):
    """The complete list after a successful write, including an empty clear."""

    items: tuple[PlanItem, ...]


@dataclass
class _SessionBinding:
    store: PlanStore
    run_id: str | None = None


_session_store: ContextVar[_SessionBinding | None] = ContextVar("hrns_plan_store", default=None)


@contextmanager
def bind_plan_store(store: PlanStore) -> Generator[None, None, None]:
    """Bind an ACP session's plan store without mutating the shared agent."""
    token = _session_store.set(_SessionBinding(store))
    try:
        yield
    finally:
        _session_store.reset(token)


@dataclass
class Plan(AbstractCapability[AgentDepsT]):
    """Planning tools with typed events and no model-request reminder injection.

    Standalone runs get fresh state unless ``store`` is supplied. The hrns ACP
    adapter binds its session store so the plan survives prompts and session loading.
    """

    store: PlanStore | None = None
    id: str | None = "hrns.plan"
    _resolved_store: PlanStore = field(default_factory=PlanStore, init=False, repr=False)

    async def for_run(self, ctx: RunContext[AgentDepsT]) -> Plan[AgentDepsT]:
        clone = replace(self)
        binding = _session_store.get()
        if binding is not None and binding.run_id in (None, ctx.run_id):
            binding.run_id = ctx.run_id
            clone._resolved_store = binding.store
        else:
            clone._resolved_store = self.store or PlanStore()
        return clone

    def get_instructions(self) -> str:
        return (
            "For multi-step work, use write_plan to maintain an ordered plan. "
            "Send the complete list on each write, preserving completed steps. "
            "Mark the current step in_progress and finished steps completed. "
            "Use read_plan to inspect the current plan. Write an empty list to clear it. "
            "Skip planning for trivial tasks."
        )

    def get_toolset(self) -> FunctionToolset[AgentDepsT]:
        tools = FunctionToolset[AgentDepsT](id="hrns.plan")

        @tools.tool_plain
        async def read_plan() -> tuple[PlanItem, ...]:
            """Read the current ordered plan."""
            return self._resolved_store.items

        @tools.tool
        async def write_plan(
            ctx: RunContext[AgentDepsT], items: list[PlanItem]
        ) -> tuple[PlanItem, ...]:
            """Replace the complete plan. An empty list clears it."""
            snapshot = tuple(items)
            self._resolved_store.items = snapshot
            await ctx.emit(PlanUpdated(items=snapshot))
            return snapshot

        return tools
