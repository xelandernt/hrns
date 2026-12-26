"""The shell commands an agent left running in the background.

Each command stays visible in the tool call that started it: the call is ``in_progress`` with the
output so far until the command ends. A command of the main agent that ends starts a turn when the
session is idle. All of them stop with the session.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, Generic

from acp import schema
from pydantic_ai.agent import AbstractAgent, ModelRequestNode
from pydantic_ai.capabilities import (
    AbstractCapability,
    AgentNode,
    CombinedCapability,
    WrapRunHandler,
    on_event,
)
from pydantic_ai.messages import (
    InstructionCapabilityPart,
    ModelMessage,
    ModelRequest,
    OperatorSource,
    OperatorText,
    UserPromptPart,
)
from pydantic_ai.output import OutputDataT
from pydantic_ai.run import AgentRunResult
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai.workspaces import WorkspaceError
from pydantic_ai_harness.shell import CommandBackgroundedEvent, Shell
from pydantic_ai_harness.shell._jobs import Job
from pydantic_ai_harness.shell._toolset import NO_JOB_NOTIFICATION_HINT

from hrns.server.capabilities.subagents import outlives_run

from . import updates
from .runtime_types import _TurnState
from .serialize import bounded_shell_output
from .session import SessionState, SessionUpdate

if TYPE_CHECKING:
    from .runtime import SessionRuntime

_logger = logging.getLogger(__name__)

_JOB_NOTIFICATION_HINT = (
    "You are told when a background job finishes, so do not poll or wait for one."
)

#: The most output a client is sent, from the end of the log.
_OUTPUT_BYTES = 16_000
_POLL_MIN = 0.2
_POLL_MAX = 2.0
#: Seconds between checks for a command that ended without reporting it, such as a killed one.
_LIVENESS_INTERVAL = 10.0
#: How long a command's own updates wait for the result of the tool call that started it.
_RESULT_WAIT = 5.0
#: Failed checks in a row after which a command counts as lost.
_MAX_FAILURES = 5


class ShellStopError(Exception):
    """A background command could not be stopped, for a reason the user can act on."""


@dataclass(kw_only=True)
class ShellEndedPart(InstructionCapabilityPart, namespace="hrns", name="shell_ended"):
    """Tells the agent that a command it left running in the background has ended."""

    job_id: str


@dataclass(kw_only=True, eq=False)
class BackgroundShell:
    """A command that outlived the tool call that started it."""

    tool_call_id: str
    job_id: str
    job: Job
    turn: _TurnState
    #: The subagent that started the command, or ``None`` for the main agent.
    child_session_id: str | None
    #: Values that must not reach the client, and what replaces them.
    secrets: Mapping[str, str]
    #: Set once the client has the tool call's result, which the updates of the command follow.
    shown: asyncio.Event = field(default_factory=asyncio.Event)
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    output: str = ""
    log_size: int = 0
    failures: int = 0
    running: bool = True
    exit_code: int | None = None
    stopped_by: str | None = None
    #: Whether the end of the command starts no turn by itself.
    announced: bool = False

    def report(self) -> ShellEndedPart:
        if self.stopped_by is not None:
            outcome = f"was stopped by {self.stopped_by}"
        elif self.exit_code is None:
            outcome = "ended without an exit status"
        else:
            outcome = f"finished (exit code {self.exit_code})"
        return ShellEndedPart(
            content=OperatorText(
                f"The background command with PID {self.job.pid} {outcome}. "
                f"Its output log is `{self.job.output_path}`."
            ),
            source=OperatorSource(),
            job_id=self.job_id,
        )

    def final_text(self) -> str:
        if self.stopped_by is not None:
            note = f"[stopped by {self.stopped_by}]"
        elif self.exit_code is None:
            note = "[ended without an exit status]"
        else:
            return self.output
        return f"{self.output.rstrip()}\n{note}".lstrip("\n")


class SessionShells(Generic[AgentDepsT, OutputDataT]):
    """Follow a session's background commands, and tell the agent when its own end."""

    def __init__(self, runtime: SessionRuntime[AgentDepsT, OutputDataT]) -> None:
        self._runtime = runtime
        self._running: dict[tuple[str | None, str], BackgroundShell] = {}
        #: Ended commands of the main agent that it does not know about yet.
        self._ended: list[BackgroundShell] = []
        #: Those it was told about in the running turn.
        self._reported: list[BackgroundShell] = []
        self._turn: _TurnState | None = None
        self._closed = False
        self._tasks: set[asyncio.Task[None]] = set()
        self.on_result: Callable[[], None] = lambda: None

    def has_running(self) -> bool:
        return bool(self._running)

    def has_unreported(self) -> bool:
        return bool(self._ended)

    def has_result(self) -> bool:
        """Return whether the end of a command waits that should start a turn by itself."""
        return self._has_unannounced() and not self._runtime.subagents.budget_exhausted()

    def _has_unannounced(self) -> bool:
        return any(not shell.announced for shell in self._ended)

    def find(self, tool_call_id: str | None) -> BackgroundShell | None:
        """Return the main agent's running command that ``tool_call_id`` started."""
        return self._running.get((None, tool_call_id)) if tool_call_id is not None else None

    async def track(
        self,
        ctx: RunContext[AgentDepsT] | RunContext[object],
        event: CommandBackgroundedEvent,
        turn: _TurnState,
        child_session_id: str | None = None,
    ) -> BackgroundShell | None:
        """Follow a command that its tool call left running.

        A command in a workspace that ends with the run cannot be followed beyond it.
        """
        workspace = ctx.workspace
        if (
            event.tool_call_id is None
            or event.launch_tool != "shell"
            or self._closed
            or not outlives_run(workspace)
        ):
            return None
        job = await Job.attach(workspace, workspace.paths.dirname(event.output_path), combined=True)
        if job is None:
            return None
        shell = BackgroundShell(
            tool_call_id=event.tool_call_id,
            job_id=event.job_id,
            job=job,
            turn=turn,
            child_session_id=child_session_id,
            secrets={
                value: f"[REDACTED:{name}]"
                for capability in ctx.capabilities.values()
                if isinstance(capability, Shell)
                for name, value in (capability.secret_env or {}).items()
                if value
            },
        )
        self._running[(child_session_id, shell.tool_call_id)] = shell
        task = asyncio.create_task(self._watch(shell))
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)
        return shell

    async def _watch(self, shell: BackgroundShell) -> None:
        try:
            async with asyncio.timeout(_RESULT_WAIT):
                await shell.shown.wait()
        except TimeoutError:
            # The turn ended before the result arrived.
            shell.shown.set()
        loop = asyncio.get_running_loop()
        delay = _POLL_MIN
        checked = loop.time()
        while shell.running:
            check = loop.time() - checked >= _LIVENESS_INTERVAL
            if check:
                checked = loop.time()
            await self._refresh(shell, check_alive=check)
            if shell.running:
                await asyncio.sleep(delay)
                delay = min(delay * 1.5, _POLL_MAX)

    async def _refresh(self, shell: BackgroundShell, *, check_alive: bool) -> None:
        """Send new output of a command, and settle it once it has ended."""
        async with shell.lock:
            if not shell.running:
                return
            try:
                running, exit_code = await shell.job.watched_status()
                if running and check_alive and not await shell.job.is_alive():
                    # It may have reported its status right before it ended.
                    _, exit_code = await shell.job.watched_status()
                    running = False
                changed = await self._read_output(shell)
                shell.failures = 0
            except (WorkspaceError, OSError):
                shell.failures += 1
                if shell.failures < _MAX_FAILURES:
                    return
                _logger.warning("lost track of a background command", exc_info=True)
                running, exit_code, changed = False, None, False
            if not running:
                shell.running = False
                shell.exit_code = exit_code
                await self._settle(shell)
            elif changed:
                await self._send_live(shell)

    @staticmethod
    async def _read_output(shell: BackgroundShell) -> bool:
        """Read the end of the log if it changed, and return whether it did."""
        job = shell.job
        size = await job.size(job.output_path)
        # A command can remove its own log; what it wrote before is still worth showing.
        if size in (0, shell.log_size):
            return False
        start, tail = await job.read_tail(
            job.output_path, _OUTPUT_BYTES, secrets=[value.encode() for value in shell.secrets]
        )
        output = tail.decode(errors="replace")
        for value, mask in shell.secrets.items():
            output = output.replace(value, mask)
        shell.log_size = size
        shell.output = f"[… earlier output truncated]\n{output}" if start else output
        return True

    @staticmethod
    def _update(
        shell: BackgroundShell,
        status: schema.ToolCallStatus,
        text: str,
        meta: dict[str, object] | None = None,
    ) -> SessionUpdate:
        return updates.update_tool_call(
            shell.tool_call_id,
            status=status,
            content=[updates.tool_text_content(bounded_shell_output(text))] if text else [],
            meta=meta,
        )

    async def _send_live(self, shell: BackgroundShell) -> None:
        """Show the output so far. Only the final output is recorded."""
        delivery = self._runtime.delivery
        if shell.child_session_id is None or delivery.supports_subagent_sessions():
            await self._runtime.deliver_update(
                self._update(shell, "in_progress", shell.output),
                session_id=shell.child_session_id,
            )

    async def resend(self) -> None:
        """Show a client that has just attached the output it missed."""
        for shell in self._running.values():
            if shell.shown.is_set() and shell.output:
                await self._send_live(shell)

    async def _settle(self, shell: BackgroundShell) -> None:
        self._running.pop((shell.child_session_id, shell.tool_call_id), None)
        update = self._update(
            shell,
            "completed" if shell.exit_code == 0 and shell.stopped_by is None else "failed",
            shell.final_text(),
            {"hrns/shell/exit_code": shell.exit_code} if shell.exit_code is not None else None,
        )
        if shell.child_session_id is not None:
            await self._runtime.send_child_update(shell.turn, shell.child_session_id, update)
        else:
            await self._runtime.send_update(shell.turn, update)
            self._ended.append(shell)
        if self._closed:
            return
        self.on_result()
        await self._announce_held()
        await self._runtime.persist(self._runtime.state)

    async def _announce_held(self) -> None:
        """Tell the user about commands that start no turn because the usage limits are reached."""
        if (
            self._turn is None
            and self._has_unannounced()
            and self._runtime.subagents.budget_exhausted()
        ):
            self._announce()
            await self._runtime.commands.report_held_results("A background command")

    def _announce(self) -> None:
        for shell in self._ended:
            shell.announced = True

    def begin_turn(self, turn: _TurnState) -> None:
        self._turn = turn
        self._reported.clear()
        self._announce()

    async def end_turn(self) -> None:
        self._turn = None
        self._reported.clear()
        await self._announce_held()

    async def report_ended(self, ctx: RunContext[AgentDepsT]) -> None:
        """Tell the agent which commands have ended, with its next model request."""
        # The agent may have just stopped one itself, which should not start a turn later.
        await asyncio.gather(
            *(
                self._refresh(shell, check_alive=True)
                for shell in tuple(self._running.values())
                if shell.child_session_id is None and shell.shown.is_set()
            )
        )
        ended, self._ended = self._ended, []
        for shell in ended:
            ctx.enqueue(shell.report())
        self._reported.extend(ended)

    def keep_dropped_reports(self, history: Sequence[ModelMessage]) -> None:
        """Report the commands again whose report did not make it into ``history``."""
        kept = {
            part.job_id
            for message in history
            for part in message.parts
            if isinstance(part, ShellEndedPart)
        }
        for shell in self._reported:
            if shell.job_id not in kept:
                shell.announced = True
                self._ended.append(shell)
        self._reported.clear()

    async def abandon_turn(self) -> None:
        """Stop the commands of a turn whose history is dropped, as nothing remembers them."""
        self.keep_dropped_reports(self._runtime.state.history)
        turn = self._turn
        await self._stop_all(
            [shell for shell in self._running.values() if shell.turn is turn], by="hrns"
        )
        self._ended = [shell for shell in self._ended if shell.turn is not turn]

    async def stop(self, target: str) -> None:
        """Stop a command for the user. ``target`` is its tool call or job ID.

        The agent learns about it with its next turn.

        Raises:
            ShellStopError: The command is not running, or it could not be stopped.
        """
        shell = next(
            (
                shell
                for shell in self._running.values()
                if target in (shell.tool_call_id, shell.job_id)
            ),
            None,
        )
        if shell is None:
            raise ShellStopError("That background command is not running.")
        shell.announced = True
        await self._stop(shell, by="the user")

    async def _stop(self, shell: BackgroundShell, *, by: str) -> None:
        shell.stopped_by = by
        try:
            await shell.job.kill()
        except (WorkspaceError, OSError) as exc:
            shell.stopped_by = None
            raise ShellStopError(str(exc) or "The command could not be stopped.") from exc
        shell.shown.set()
        await self._refresh(shell, check_alive=True)

    async def _stop_all(self, shells: Sequence[BackgroundShell], *, by: str) -> None:
        results = await asyncio.gather(
            *(self._stop(shell, by=by) for shell in shells), return_exceptions=True
        )
        for result in results:
            if isinstance(result, Exception):
                _logger.error("failed to stop a background command", exc_info=result)

    async def close(self) -> None:
        """Stop all commands, and leave the agent a note about those it does not know ended."""
        self._closed = True
        stopping = tuple(self._running.values())
        await self._stop_all(stopping, by="hrns when the session closed")
        for task in self._tasks:
            task.cancel()
        await asyncio.gather(*self._tasks, return_exceptions=True)
        if not stopping and not self._ended:
            return
        state = self._runtime.state
        if self._ended:
            state.history = [
                *state.history,
                ModelRequest(parts=[shell.report() for shell in self._ended]),
            ]
            self._ended = []
        await self._runtime.persist(state)

    @staticmethod
    def finish_lost(state: SessionState[AgentDepsT]) -> bool:
        """Mark commands a stored transcript shows as running as failed.

        They belonged to a process that ended without stopping them, or to the session this one
        was forked from.
        """
        lost = _fail_running_shells(state.transcript)
        lost_by_children = [
            _fail_running_shells(transcript) for transcript in state.subagent_updates.values()
        ]
        if lost:
            state.history.append(
                ModelRequest(
                    parts=[
                        UserPromptPart(
                            "[hrns] The background commands that were running are no longer "
                            "followed, and you will not be told when they finish. They may still "
                            "be running; check their PIDs if it matters."
                        )
                    ]
                )
            )
        return lost or any(lost_by_children)


def has_shell(
    agent: AbstractAgent[AgentDepsT, OutputDataT],
    extra_capabilities: Sequence[AbstractCapability[AgentDepsT]] = (),
) -> bool:
    """Return whether an agent or its session capabilities offer the ``shell`` tool."""
    pending: list[AbstractCapability[AgentDepsT]] = [agent.root_capability, *extra_capabilities]
    while pending:
        capability = pending.pop()
        if isinstance(capability, Shell) and "shell" in capability.tools:
            return True
        if isinstance(capability, CombinedCapability):
            pending.extend(capability.capabilities)
    return False


def _fail_running_shells(transcript: list[SessionUpdate]) -> bool:
    running: dict[str, None] = {}
    for update in transcript:
        if isinstance(update, schema.ToolCallStart) and update.name == "shell":
            running[update.tool_call_id] = None
        elif isinstance(update, schema.ToolCallProgress) and update.status in (
            "completed",
            "failed",
        ):
            running.pop(update.tool_call_id, None)
    transcript.extend(
        updates.update_tool_call(tool_call_id, status="failed") for tool_call_id in running
    )
    return bool(running)


@dataclass(kw_only=True)
class ShellReports(AbstractCapability[AgentDepsT]):
    """Follow the commands a run of the main agent leaves running, and report those that ended."""

    shells: SessionShells[AgentDepsT, object]
    turn: _TurnState

    @on_event(CommandBackgroundedEvent)
    async def follow(self, ctx: RunContext[AgentDepsT], event: CommandBackgroundedEvent) -> None:
        await self.shells.track(ctx, event, self.turn)

    async def wrap_run(
        self, ctx: RunContext[AgentDepsT], *, handler: WrapRunHandler
    ) -> AgentRunResult[object]:
        await self.shells.report_ended(ctx)
        return await handler()

    async def before_node_run(
        self, ctx: RunContext[AgentDepsT], *, node: AgentNode[AgentDepsT]
    ) -> AgentNode[AgentDepsT]:
        if isinstance(node, ModelRequestNode):
            await self.shells.report_ended(ctx)
        return node

    async def prepare_tools(
        self, ctx: RunContext[AgentDepsT], tool_defs: list[ToolDefinition]
    ) -> list[ToolDefinition]:
        if not outlives_run(ctx.workspace):
            return tool_defs
        return [
            replace(
                tool_def,
                description=tool_def.description.replace(
                    NO_JOB_NOTIFICATION_HINT, _JOB_NOTIFICATION_HINT
                ),
            )
            if tool_def.name == "shell" and tool_def.description is not None
            else tool_def
            for tool_def in tool_defs
        ]
