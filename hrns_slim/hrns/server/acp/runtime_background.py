"""The subagents of a session, including those that outlive the turn that started them.

A finished background subagent starts a turn when the session is idle. Its result is kept until
the agent has read it, also when that turn fails or the usage limits allow no further request.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable, Coroutine, Iterable, Sequence
from contextlib import AsyncExitStack
from decimal import Decimal
from typing import TYPE_CHECKING, Generic

from acp import schema
from pydantic_ai.messages import ModelMessage, ModelRequest, UserPromptPart
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.usage import RunUsage, UsageLimits
from pydantic_ai_harness.sub_agents import DelegationTask, DelegationTasks, TaskOutputPart

from hrns.server.capabilities import report_background_delegation

from ..usage_budget import SharedUsageLimits
from . import updates
from .runtime_subagents import SubagentSessionRegistry
from .runtime_types import _last_response, _TurnState
from .session import SessionState

if TYPE_CHECKING:
    from .runtime import SessionRuntime

_logger = logging.getLogger(__name__)


def _reported_tasks(messages: Sequence[ModelMessage]) -> set[str]:
    return {
        part.task_id
        for message in messages
        for part in message.parts
        if isinstance(part, TaskOutputPart)
    }


class SessionSubagentsController(Generic[AgentDepsT, OutputDataT]):
    """Own a session's child sessions and the background work behind them."""

    def __init__(
        self, runtime: SessionRuntime[AgentDepsT, OutputDataT], *, usage_limits: UsageLimits
    ) -> None:
        self._runtime = runtime
        self._usage_limits = usage_limits
        #: What the last prompt may use, including the turns that its background results start.
        self._budget = SharedUsageLimits.for_prompt(usage_limits)
        self.tasks = DelegationTasks(observer=report_background_delegation)
        self._scope = AsyncExitStack[bool | None]()
        self._open = False
        self._turn: _TurnState | None = None
        #: One per turn that still has children: the running turn's, and those of earlier turns
        #: whose background subagents have not finished.
        self._registries: list[SubagentSessionRegistry] = []
        #: What `client_shows_subagents` answers while no client is attached.
        self._last_client_shows_subagents = False
        #: Results that start no turn by themselves, because one was already started for them or
        #: the user was told that they wait.
        self._announced: set[str] = set()
        self._tasks_before_turn: set[str] = set()
        self._unread_before_turn: set[str] = set()
        self._housekeeping: set[asyncio.Task[None]] = set()
        self.on_result: Callable[[], None] = lambda: None

    def registry(self, child_session_id: str) -> SubagentSessionRegistry | None:
        """Return the registry that holds ``child_session_id``, if it is still live."""
        return next(
            (
                registry
                for registry in self._registries
                if registry.by_session_id(child_session_id) is not None
            ),
            None,
        )

    def cancel(self, child_session_id: str) -> bool:
        """Cancel a single active restricted child session if owned by this session."""
        registry = self.registry(child_session_id)
        return registry.cancel_child(child_session_id) if registry is not None else False

    def is_active(self, child_session_id: str) -> bool:
        """Return whether ``child_session_id`` is currently active in this session."""
        registry = self.registry(child_session_id)
        if registry is None:
            return False
        child = registry.by_session_id(child_session_id)
        return child is not None and not child.finished

    def owns(self, child_session_id: str) -> bool:
        """Return whether ``child_session_id`` belongs to this session (live or persisted)."""
        state = self._runtime.maybe_state
        return (
            self.registry(child_session_id) is not None
            or child_session_id in self._runtime.live_subagent_updates
            or (state is not None and child_session_id in state.subagent_updates)
        )

    def client_shows_subagents(self) -> bool:
        """Return whether the client, or the last one while none is attached, shows subagents.

        A detached session keeps the answer, so a subagent's approval waits for the next client
        like the main agent's.
        """
        if self._runtime.attached_client is not None:
            self._last_client_shows_subagents = self._runtime.delivery.supports_subagent_sessions()
        return self._last_client_shows_subagents

    def has_running(self) -> bool:
        """Return whether subagents are running that no turn waits for."""
        return any(registry.background_task_ids() for registry in self._registries)

    def has_result(self) -> bool:
        """Return whether a background result waits that should start a turn by itself."""
        return bool(self._unannounced_results()) and not self._budget.exhausted()

    def _undelivered(self) -> list[DelegationTask]:
        state = self._runtime.maybe_state
        return self.tasks.reports(conversation_id=state.session_id) if state is not None else []

    def _unannounced_results(self) -> list[DelegationTask]:
        # A subagent the user stopped is reported with the next turn instead.
        return [
            task
            for task in self._undelivered()
            if task.id not in self._announced and not task.user_stopped
        ]

    async def begin_turn(
        self, turn: _TurnState, *, prompted: bool
    ) -> tuple[SubagentSessionRegistry, SharedUsageLimits]:
        """Return the turn's child sessions and usage limits.

        A turn that a background result started shares the limits of the last prompt.
        """
        state = self._runtime.state
        if not self._open:
            await self._scope.enter_async_context(self.tasks.opened())
            self._open = True
        if prompted:
            self._budget = SharedUsageLimits.for_prompt(self._usage_limits)
        self._turn = turn
        self._announced.update(task.id for task in self._undelivered())
        self._tasks_before_turn = set(self.tasks.records)
        self._unread_before_turn = {
            task.id for task in self.tasks.records.values() if not task.delivered
        }
        registry = SubagentSessionRegistry(
            turn=turn,
            parent_session_id=state.session_id,
            cwd=state.cwd,
            send_parent=self._runtime.send_update,
            send_child=self._runtime.send_child_update,
            build_tool_fields=lambda call, cwd: self._runtime.events.tool_call_fields(
                call, cwd, default_kind=None
            ),
            cancel_background=lambda task_id: self._keep_house(self.tasks.cancel(task_id)),
            on_background_finished=self._finished,
        )
        self._registries.append(registry)
        return registry, self._budget.for_new_run()

    def end_turn(self) -> None:
        self._turn = None
        self._forget_settled_registries()
        self._keep_house(self._announce_held_results())

    def keep_dropped_results(
        self, captured: Sequence[ModelMessage], history: Sequence[ModelMessage]
    ) -> None:
        """Deliver the results in ``captured`` again that did not make it into ``history``."""
        self._deliver_again(_reported_tasks(captured) - _reported_tasks(history))

    async def abandon_turn(self) -> None:
        """Undo a turn whose history is dropped.

        Nothing remembers the subagents it started, and results it was given count as unread.
        """
        for task in tuple(self.tasks.records.values()):
            if task.id not in self._tasks_before_turn:
                await self.tasks.cancel(task.id)
                task.delivered = True
        self._deliver_again(self._unread_before_turn)

    def _deliver_again(self, task_ids: Iterable[str]) -> None:
        for task_id in task_ids:
            task = self.tasks.records.get(task_id)
            if task is not None and task.delivered:
                task.delivered = False
                self._announced.add(task_id)

    def _keep_house(self, work: Coroutine[object, object, None]) -> None:
        task = asyncio.create_task(work)
        self._housekeeping.add(task)
        task.add_done_callback(self._housekeeping.discard)

    def _finished(self, usage: RunUsage | None) -> None:
        state = self._runtime.state
        if usage is not None and usage.cost is not None:
            state.cost = (state.cost or Decimal(0)) + usage.cost
        self.on_result()
        self._keep_house(self._settle(state))

    async def _settle(self, state: SessionState[AgentDepsT]) -> None:
        """Store what a background subagent left behind once its last update is recorded."""
        self._forget_settled_registries()
        if self._turn is None:
            await self._runtime.events.emit_usage(state, response=_last_response(state.history))
            await self._announce_held_results()
        await self._runtime.persist(state)

    async def _announce_held_results(self) -> None:
        """Tell the user about results that start no turn because the usage limits are reached."""
        if self._turn is not None or not self._open or not self._budget.exhausted():
            return
        if held := self._unannounced_results():
            self._announced.update(task.id for task in held)
            await self._runtime.commands.report_held_results()

    def _forget_settled_registries(self) -> None:
        self._registries = [
            registry
            for registry in self._registries
            if registry.background_task_ids() or registry.is_for(self._turn)
        ]

    async def close(self) -> None:
        """Stop background subagents and keep the results the agent has not read yet."""
        if not self._open:
            return
        self._open = False
        try:
            await self._scope.aclose()
        except Exception:
            _logger.exception("failed to stop the background subagents of a session")
        await asyncio.gather(*self._housekeeping, return_exceptions=True)
        undelivered = self._undelivered()
        if undelivered:
            state = self._runtime.state
            state.history = [
                *state.history,
                ModelRequest(parts=[task.report() for task in undelivered]),
            ]
            await self._runtime.persist(state)

    @staticmethod
    def finish_lost(state: SessionState[AgentDepsT]) -> bool:
        """Mark subagents a stored transcript shows as running as cancelled.

        They belonged to a process that ended, or to the session this one was forked from.
        """
        running: dict[str, str] = {}
        for update in state.transcript:
            if not isinstance(update, schema.SessionUpdateSubagentUpdate):
                continue
            if isinstance(update.state, (schema.StateUpdate1, schema.StateUpdate3)):
                running.setdefault(update.session_id, update.title or "subagent")
            elif update.state is not None:
                running.pop(update.session_id, None)
        if not running:
            return False
        for child_id in running:
            state.transcript.append(
                updates.update_subagent(
                    child_id,
                    capabilities=schema.SubagentSessionCapabilities(),
                    state=updates.subagent_state_idle(stop_reason="cancelled"),
                )
            )
        names = ", ".join(running.values())
        state.history.append(
            ModelRequest(
                parts=[
                    UserPromptPart(
                        "[hrns] These background sub-agents were interrupted and will not report "
                        f"a result: {names}. They may have left partial changes."
                    )
                ]
            )
        )
        return True
