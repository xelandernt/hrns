"""Messages to a session's background subagents, from the user or from the main agent.

A running subagent reads a message before its next model request. A finished one continues with
its history, which the session keeps. Continuing needs the context of a run of the main agent. The
main agent's tool has one; for the user, a run is started that ends before any model request.
"""

from __future__ import annotations

import asyncio
import logging
from base64 import b85decode, b85encode
from collections.abc import Coroutine, Sequence
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Generic
from zlib import compress, decompress

from pydantic_ai import ModelRetry
from pydantic_ai.capabilities import AbstractCapability, CapabilityOrdering
from pydantic_ai.exceptions import SkipModelRequest
from pydantic_ai.messages import (
    EnqueuedMessagesEvent,
    ModelMessagesTypeAdapter,
    ModelRequestPart,
    ModelResponse,
    ModelSource,
    TextPart,
    UserPromptPart,
)
from pydantic_ai.models import ModelRequestContext
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT, RunContext
from pydantic_ai.toolsets import DynamicToolset
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.sub_agents import DelegationTask, ParentMessagePart

from hrns.server.capabilities import ResumeSubAgent, SubAgentContinuation, SubAgents

from ..code_mode import code_mode_for_run, code_script_tracking
from .runtime_bindings import bind_session_run
from .runtime_subagents import ActiveSubagentSession, ChildMessage, SubagentSessionRegistry
from .runtime_types import _TurnState
from .session import SessionState, StoredSubagent

if TYPE_CHECKING:
    from .runtime import SessionRuntime
    from .runtime_background import SessionSubagentsController

_logger = logging.getLogger(__name__)

#: How many finished subagents a session keeps, because each save writes all their histories.
_KEPT_SUBAGENTS = 20

_USER_CONTINUES = "The user continues this conversation with you directly. Their message follows."


class SubagentMessageError(Exception):
    """Why a subagent did not get a message, for the user or the main agent."""


@dataclass(frozen=True, kw_only=True, eq=False)
class _Message:
    content: ChildMessage
    part: ModelRequestPart

    @classmethod
    def of(cls, text: str, *, from_user: bool) -> _Message:
        return cls(
            content=ChildMessage(text, from_user=from_user),
            part=UserPromptPart(text)
            if from_user
            else ParentMessagePart(
                content=text, source=ModelSource("agent that delegated your task to you")
            ),
        )


@dataclass(kw_only=True)
class _Exchange:
    """What was said to one subagent since the main agent last got a result from it."""

    from_user: list[_Message] = field(default_factory=list[_Message])
    earlier_results: list[str] = field(default_factory=list[str])
    unread: list[_Message] = field(default_factory=list[_Message])


@dataclass(frozen=True, kw_only=True)
class _LateMessages:
    """Messages that a finished subagent continues with, while the main agent waits for more."""

    task: DelegationTask
    generation: int
    messages: list[_Message]


class _ContinueInstead(AbstractCapability[AgentDepsT]):
    """Continue a subagent in place of a run's first model request, and end the run."""

    def __init__(
        self, subagents: SubAgents[AgentDepsT], continuation: SubAgentContinuation
    ) -> None:
        self._subagents = subagents
        self._continuation = continuation
        self.failure: Exception | None = None

    def get_ordering(self) -> CapabilityOrdering:
        return CapabilityOrdering(position="outermost")

    async def before_model_request(
        self, ctx: RunContext[AgentDepsT], request_context: ModelRequestContext
    ) -> ModelRequestContext:
        try:
            await self._subagents.resume(ctx, self._continuation)
        except Exception as exc:
            self.failure = exc
        raise SkipModelRequest(ModelResponse(parts=[TextPart("Continued.")]))


def _pack(task: DelegationTask) -> str:
    return b85encode(compress(ModelMessagesTypeAdapter.dump_json(task.messages))).decode()


class SubagentMessages(Generic[AgentDepsT, OutputDataT]):
    """Deliver messages to background subagents and keep what finished ones continue from."""

    def __init__(
        self,
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
        subagents: SessionSubagentsController[AgentDepsT, OutputDataT],
    ) -> None:
        self._runtime = runtime
        self._subagents = subagents
        self._lock = asyncio.Lock()
        self._exchanges: dict[str, _Exchange] = {}
        #: The user's messages that a continuing subagent gets as soon as it runs.
        self._opening: dict[str, list[_Message]] = {}
        #: What runs a finished subagent. It ends a moment after the subagent is reported finished.
        self._workers: dict[str, asyncio.Task[object]] = {}
        self._late: dict[str, _LateMessages] = {}

    async def restore_tasks(self, state: SessionState[AgentDepsT]) -> None:
        """Make the subagents of a stored session known again, before their owner opens."""
        for stored in state.subagents.values():
            await self._subagents.tasks.restore(
                DelegationTask(
                    id=stored.task_id,
                    agent_name=stored.agent_name,
                    prompt="",
                    conversation_id=state.session_id,
                    background=True,
                    status="finished",
                    outcome="ok",
                    delivered=True,
                )
            )

    # What the task owner reports

    def started(self, task: DelegationTask) -> None:
        for message in self._opening.pop(task.id, ()):
            self._steer(task.id, message)

    def read(self, task: DelegationTask, event: EnqueuedMessagesEvent) -> None:
        exchange = self._exchanges.get(task.id)
        if exchange is not None:
            delivered = [part for message in event.messages for part in message.parts]
            exchange.unread = [
                message
                for message in exchange.unread
                if not any(message.part is part for part in delivered)
            ]

    def finished(self, task: DelegationTask, child: ActiveSubagentSession | None) -> bool:
        """Keep what a finished subagent continues from.

        Returns whether it must continue at once, because a message arrived too late for it to read.
        """
        worker = asyncio.current_task()
        if worker is not None:
            self._workers[task.id] = worker
            worker.add_done_callback(lambda _: self._workers.pop(task.id, None))
        subagents = self._runtime.state.subagents
        if child is not None and (task.user_stopped or task.messages):
            # Removed first, so the order tells which one ran last.
            subagents.pop(child.session_id, None)
        if child is not None and task.messages and not task.user_stopped:
            while len(subagents) >= _KEPT_SUBAGENTS:
                del subagents[next(iter(subagents))]
            subagents[child.session_id] = StoredSubagent(
                task_id=task.id,
                agent_name=task.agent_name,
                title=child.title,
                description=child.description,
                tool_call_id=child.parent_tool_call_id,
                model_id=child.model_id,
                effort=child.effort,
                history=_pack(task),
            )
        task.messages = []
        exchange = self._exchanges.get(task.id)
        return exchange is not None and bool(exchange.unread) and task.outcome == "ok"

    def forget(self, task: DelegationTask) -> None:
        """Drop a subagent whose start is undone."""
        subagents = self._runtime.state.subagents
        for child_id, stored in tuple(subagents.items()):
            if stored.task_id == task.id:
                del subagents[child_id]

    def annotate(self, task: DelegationTask) -> None:
        """Tell the main agent, with the result, what it has missed."""
        exchange = self._exchanges.pop(task.id, None)
        if exchange is None:
            return
        notes: list[str] = []
        if exchange.from_user:
            said = "\n".join(
                f"- {message.content.text}{' (not read)' if message in exchange.unread else ''}"
                for message in exchange.from_user
            )
            notes.append(f"[hrns] The user told this sub-agent directly:\n{said}")
        if any(not message.content.from_user for message in exchange.unread):
            notes.append("[hrns] The sub-agent ended before it could read your last message.")
        notes.extend(
            f"[hrns] Its result before that:\n{result}" for result in exchange.earlier_results
        )
        if notes:
            task.output = "\n\n".join([*notes, f"[hrns] Its result now:\n{task.output}"])

    # Sending

    async def send_from_agent(self, task_id: str, message: str, resume: ResumeSubAgent) -> str:
        """Send the main agent's message, as its ``message_subagent`` tool does."""
        if not message.strip():
            raise ModelRetry("`message` must not be empty.")
        child_id = next(
            (child_id for child_id, known in self._children().items() if known.task_id == task_id),
            None,
        )
        if child_id is None:
            raise ModelRetry(
                f"No sub-agent with task id {task_id!r} can be messaged. It is unknown, or it was "
                "stopped or is too old. Start a new one if the work is still needed."
            )
        try:
            continued = await self._send(
                child_id, [_Message.of(message, from_user=False)], resume=resume
            )
        except SubagentMessageError as exc:
            raise ModelRetry(str(exc)) from exc
        return (
            f"Task {task_id} continues in the background with your message. Its result will be "
            "delivered to you."
            if continued
            else f"Task {task_id} is running and reads your message before its next step."
        )

    async def send_from_user(self, target: str, text: str) -> None:
        """Send the user's words to the subagent that ``target`` names."""
        await self._send(self._resolve(target), [_Message.of(text, from_user=True)])

    def continue_unread(
        self, task: DelegationTask, child_id: str
    ) -> Coroutine[object, object, None]:
        """Continue a subagent that finished before it read its last messages.

        The main agent gets the result it has now together with the next one, or by `give_back`.
        """
        exchange = self._exchanges[task.id]
        late = _LateMessages(task=task, generation=task.generation, messages=exchange.unread)
        exchange.unread = []
        exchange.earlier_results.append(task.output)
        self._late[task.id] = late
        return self._send_late(late, child_id)

    async def _send_late(self, late: _LateMessages, child_id: str) -> None:
        try:
            await self._send(child_id, late.messages, shown=True)
        except Exception as exc:
            if not isinstance(exc, SubagentMessageError):
                _logger.exception("failed to continue a subagent with a late message")
            self._give_back(late)
        else:
            self._late.pop(late.task.id, None)

    def give_back(self) -> None:
        """Return the results of subagents that were to continue but have not, as the session ends."""
        for late in tuple(self._late.values()):
            self._give_back(late)

    def _give_back(self, late: _LateMessages) -> None:
        task = late.task
        if self._late.pop(task.id, None) is None or task.generation != late.generation:
            return
        exchange = self._exchanges[task.id]
        exchange.earlier_results.pop()
        exchange.unread = late.messages
        self.annotate(task)
        self._subagents.report(task)

    async def _send(
        self,
        child_id: str,
        messages: Sequence[_Message],
        *,
        resume: ResumeSubAgent | None = None,
        shown: bool = False,
    ) -> bool:
        """Return whether the subagent had finished and continues with ``messages``."""
        async with self._lock:
            await self._subagents.open()
            registry = self._subagents.registry(child_id)
            child = registry.by_session_id(child_id) if registry is not None else None
            if registry is not None and child is not None and not child.finished:
                if child.task_id is None:
                    raise SubagentMessageError(
                        f"The main agent is waiting for {child.title}. Only background subagents "
                        "can read messages."
                    )
                if self._subagents.tasks.records[child.task_id].status == "running":
                    for message in messages:
                        self._steer(child.task_id, message)
                    if not shown:
                        self._note(child.task_id, messages)
                        for message in messages:
                            await registry.show_message(child, message.content)
                    return False
            await self._continue(child_id, messages, resume=resume, shown=shown)
            return True

    def _note(self, task_id: str, messages: Sequence[_Message]) -> None:
        self._exchanges.setdefault(task_id, _Exchange()).from_user.extend(
            message for message in messages if message.content.from_user
        )

    def _steer(self, task_id: str, message: _Message) -> None:
        self._exchanges.setdefault(task_id, _Exchange()).unread.append(message)
        self._subagents.tasks.steer(task_id, message.part)

    async def _continue(
        self,
        child_id: str,
        messages: Sequence[_Message],
        *,
        resume: ResumeSubAgent | None,
        shown: bool,
    ) -> None:
        stored = self._runtime.state.subagents.get(child_id)
        task = self._subagents.tasks.records.get(stored.task_id) if stored is not None else None
        if stored is None or task is None or task.user_stopped:
            raise SubagentMessageError(
                "This subagent cannot continue here. It was stopped, did not run in the "
                "background, is too old, or belongs to the session this one was forked from."
            )
        if (worker := self._workers.get(task.id)) is not None:
            await asyncio.wait({worker})
        # A turn that begins now already counts on this subagent's waiting result.
        await self._subagents.results_taken.wait()
        from_user = [message for message in messages if message.content.from_user]
        from_agent = [message.content.text for message in messages if not message.content.from_user]
        exchange = self._exchanges.setdefault(task.id, _Exchange())
        unseen = None if task.delivered else task.output
        if unseen is not None:
            exchange.earlier_results.append(unseen)
        said_before = len(exchange.from_user)
        if not shown:
            self._note(task.id, messages)
        self._opening[task.id] = from_user
        task.messages = ModelMessagesTypeAdapter.validate_json(
            decompress(b85decode(stored.history))
        )
        generation = task.generation
        turn, registry = self._subagents.adopt(
            child_id,
            stored,
            () if shown else [message.content for message in messages],
            in_turn=resume is not None,
        )
        continuation = SubAgentContinuation(
            task_id=task.id,
            agent_name=stored.agent_name,
            tool_call_id=stored.tool_call_id,
            prompt="\n\n".join(from_agent) or _USER_CONTINUES,
            model_id=stored.model_id,
            effort=stored.effort,
        )
        try:
            if resume is not None:
                await resume(continuation)
            else:
                if from_user:
                    self._subagents.renew_budget()
                await self._run_for_user(turn, registry, continuation)
            if task.generation == generation:
                raise SubagentMessageError(f"{stored.title} did not continue.")
        except BaseException as exc:
            if task.generation == generation:
                self._opening.pop(task.id, None)
                task.messages = []
                # The unseen result still reaches the main agent, without what was said now.
                if unseen is not None:
                    exchange.earlier_results.remove(unseen)
                del exchange.from_user[said_before:]
                registry.release(child_id)
            if isinstance(exc, ModelRetry):
                raise SubagentMessageError(str(exc)) from exc
            raise
        finally:
            if task.generation != generation:
                self._subagents.expect_result(task)

    async def _run_for_user(
        self,
        turn: _TurnState,
        registry: SubagentSessionRegistry,
        continuation: SubAgentContinuation,
    ) -> None:
        """Continue a subagent from a run of the main agent that makes no model request."""
        runtime = self._runtime
        state = runtime.state
        config = state.config
        capability = runtime.active_subagents_capability()
        if capability is None:
            raise SubagentMessageError("Subagents are not available in this session.")
        await runtime.config.ensure_model_ready(state.model)
        resolved_model = runtime.config.resolve_run_model(state)
        instead = _ContinueInstead(capability, continuation)

        with bind_session_run(runtime, turn, registry, resolved_model):
            await runtime.agent.run(
                "Continue a subagent.",
                conversation_id=state.session_id,
                output_type=str,
                deps=config.deps,
                capabilities=[
                    *(config.capabilities or ()),
                    code_mode_for_run if runtime.code_mode else code_script_tracking,
                    instead,
                ],
                toolsets=[
                    *(config.toolsets or ()),
                    DynamicToolset(runtime.client_toolset, per_run_step=True),
                ],
                workspace=config.workspace,
                model=resolved_model.model if resolved_model is not None else None,
                model_settings=runtime.config.run_settings(state, resolved_model),
                usage=RunUsage(),
                usage_limits=self._subagents.run_limits(),
            )
        if instead.failure is not None:
            raise instead.failure

    # Finding a subagent

    def _children(self) -> dict[str, _Known]:
        known = {
            child_id: _Known(stored.task_id, stored.title, running=False)
            for child_id, stored in self._runtime.state.subagents.items()
        }
        for child in self._subagents.running_children():
            known[child.session_id] = _Known(child.task_id, child.title, running=True)
        return known

    def _resolve(self, target: str) -> str:
        """Return the child session that ``target`` names by id, by the end of its id, or by name."""
        children = self._children()
        if target in children or self._subagents.owns(target):
            return target
        by_suffix = [child_id for child_id in children if child_id.endswith(f":sub:{target}")]
        named = [
            child_id
            for child_id, known in children.items()
            if known.title.lower() == target.lower()
        ]
        running = [child_id for child_id in named if children[child_id].running]
        for matches in (by_suffix, running, named):
            if len(matches) == 1:
                return matches[0]
        if not children:
            raise SubagentMessageError("This session has no subagent that can be messaged.")
        choices = ", ".join(
            f"{child_id.rpartition(':')[2]} ({known.title}, "
            f"{'running' if known.running else 'finished'})"
            for child_id, known in (
                (child_id, children[child_id]) for child_id in (named or children)
            )
        )
        problem = "More than one subagent" if named else "No subagent"
        raise SubagentMessageError(f"{problem} is called {target!r}. Use one of: {choices}.")


@dataclass(frozen=True)
class _Known:
    task_id: str | None
    title: str
    running: bool
