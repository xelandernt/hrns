"""Agent registrations and process-owned conversation execution."""

from __future__ import annotations

import asyncio
import re
from collections import deque
from collections.abc import Awaitable, Callable, Coroutine, Sequence
from contextvars import copy_context
from dataclasses import dataclass, field, replace
from inspect import isawaitable
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import TYPE_CHECKING, Generic, Literal
from uuid import uuid4

import acp
from acp import schema
from acp.interfaces import Client
from pydantic_ai.agent import AbstractAgent
from pydantic_ai.messages import ModelMessage
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.usage import UsageLimits
from pydantic_ai.workspaces import WorkspaceRef

from hrns.shared.acp_mcp import AcpChannel, McpOverAcpCaller
from hrns.shared.config import PermissionMode

from .._types import PrincipalT
from ..capabilities.workflows import bind_workflow_principal
from ..models import ModelResolver
from .content import PromptContentBlock
from .permission import DEFAULT_PERMISSION_MODES, PermissionPolicy, validate_permission_modes
from .presentation import ToolCallPresenter
from .runtime import ConfigOptions, RunObserver, SessionRuntime, SteeringPrompt
from .runtime_types import _slice_stored_session_at_cursor
from .session import (
    AcpSessionConfig,
    AttachmentConfigFunc,
    McpServers,
    SessionConfigFunc,
    SessionContext,
)
from .store import DeletableSessionStore, InMemorySessionStore, SessionStore

if TYPE_CHECKING:
    from fastapi import FastAPI

    from ..api_key_login import ApiKeyLogin
    from ..fastapi import Authenticator
    from .adapter import PydanticAIACPAgent


@dataclass(frozen=True)
class TurnResult(Generic[OutputDataT]):
    """Outcome of a completed, cancelled, or stopped session turn."""

    stop_reason: schema.StopReason
    output: OutputDataT | None = None
    usage: schema.Usage | None = None
    workflow_invoked: bool = False


@dataclass(frozen=True)
class TurnHandle(Generic[OutputDataT]):
    """Handle to a queued, running, or steered turn returned by ``Session.submit`` / ``steer``."""

    turn_id: str
    prompt: tuple[PromptContentBlock, ...]
    _future: asyncio.Future[TurnResult[OutputDataT]]
    message_id: str = field(default_factory=lambda: f"msg_{uuid4().hex}")
    _principal: object | None = field(default=None, repr=False)

    async def result(self) -> TurnResult[OutputDataT]:
        """Wait for the turn to finish without transferring execution ownership."""
        return await asyncio.shield(self._future)


@dataclass(frozen=True)
class SessionView:
    history: Callable[[], list[ModelMessage]]
    status: Callable[[], dict[str, object]]
    observer: RunObserver | None


class Session(Generic[PrincipalT, AgentDepsT, OutputDataT]):
    """A live, server-owned conversation managed by a ``RegisteredAgent``.

    Execution belongs to the server process: prompts submitted via ``submit`` or
    ``steer`` continue running even if an ACP client disconnects.
    """

    def __init__(
        self,
        registration: RegisteredAgent[PrincipalT, AgentDepsT, OutputDataT],
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
    ) -> None:
        self._registration = registration
        self._runtime = runtime
        self.session_id = runtime.state.session_id
        self.cwd = runtime.state.cwd
        self._queue: deque[TurnHandle[OutputDataT]] = deque()
        self._steering: deque[TurnHandle[OutputDataT]] = deque()
        self._joined: list[TurnHandle[OutputDataT]] = []
        self._worker: asyncio.Task[None] | None = None
        self._active: TurnHandle[OutputDataT] | None = None
        self._execution: asyncio.Task[schema.PromptResponse] | None = None
        self._closed = False
        self._revision = 0
        self._last_outcome: str | None = None
        self._last_usage: schema.Usage | None = None
        #: Who sent the last prompt. A turn that a background result starts runs for them.
        self._principal: object | None = None
        #: Where turns run. A background result arrives in the context of the subagent, which a
        #: turn of the main agent must not inherit.
        self._context = copy_context()
        #: Work beside the turns, such as messages to subagents.
        self._detached: set[asyncio.Task[None]] = set()
        runtime.on_state = self._publish
        runtime.subagents.on_result = self._wake
        runtime.shells.on_result = self._wake
        runtime.subagents.run_detached = self._run_detached
        runtime.take_steering = self._take_steering

    def status(self) -> dict[str, object]:
        """Return the revisioned execution state payload (``idle``, ``running``, or ``waiting``)."""
        return {
            "sessionId": self.session_id,
            "revision": self._revision,
            "status": self.execution_status(),
            "activeTurnId": self._active.turn_id if self._active else None,
            "lastOutcome": self._last_outcome,
        }

    @property
    def last_usage(self) -> schema.Usage | None:
        """Standard ACP usage from the last completed turn (for ACP v2 ``state_update``)."""
        return self._last_usage

    def execution_status(self) -> Literal["idle", "running", "waiting"]:
        """Return ``"waiting"`` for pending user interaction, ``"running"`` while active/queued, or ``"idle"``."""
        if self._active is None:
            return "running" if self._has_work() else "idle"
        return "waiting" if self._runtime.interactions.waiting else "running"

    def has_background_work(self) -> bool:
        """Return whether subagents or shell commands run that no turn waits for."""
        return self._runtime.subagents.has_running() or self._runtime.shells.has_running()

    def _has_work(self) -> bool:
        return (
            bool(self._queue)
            or self._runtime.subagents.has_result()
            or self._runtime.shells.has_result()
        )

    def _wake(self) -> None:
        """Start a turn for a background result, unless one is running."""
        if self._closed or self._worker is not None or not self._has_work():
            return
        self._publish()
        self._start_worker()

    def _publish(self) -> None:
        self._revision += 1
        self._runtime.publish_state(self.status())

    def history(self) -> list[ModelMessage]:
        """Return a shallow copy of the session's committed Pydantic AI model history."""
        return list(self._runtime.state.history)

    @property
    def closed(self) -> bool:
        return self._closed

    @property
    def attached_client(self) -> Client | None:
        return self._runtime.attached_client

    @property
    def title(self) -> str | None:
        return self._runtime.title

    def is_attached_to(self, conn: Client | None) -> bool:
        return not self._closed and self._runtime.attached_client is conn

    async def attach(
        self,
        conn: Client,
        capabilities: schema.ClientCapabilities | None,
        mcp_servers: McpServers,
        caller: McpOverAcpCaller,
        channel: AcpChannel | None,
        *,
        replay: bool = True,
    ) -> None:
        await self._runtime.attach(conn, capabilities, mcp_servers, caller, channel, replay=replay)

    def detach_client(self, conn: Client | None) -> None:
        if self._runtime.attached_client is conn:
            self._runtime.detach()

    def config_options(self) -> ConfigOptions | None:
        return self._runtime.config.config_options(self._runtime.state)

    async def session_meta(self) -> dict[str, object]:
        return await self._runtime.config.session_meta()

    async def prepare_prompt(self, prompt: Sequence[PromptContentBlock]) -> str | None:
        """Validate prompt setup when required and return the matched slash command name."""
        commands = self._runtime.commands
        if commands.requires_model_for_prompt(prompt):
            await self._runtime.config.ensure_model_ready(self._runtime.state.model)
            self._runtime.config.check_prompt_setup()
        if handled := commands.match_handled_command(prompt):
            return handled[0].name
        if builtin := commands.match_builtin_command(prompt):
            return builtin[0]
        return None

    async def accept_prompt(
        self,
        prompt: str | Sequence[PromptContentBlock],
        *,
        steer: bool = False,
        principal: PrincipalT | None = None,
    ) -> TurnHandle[OutputDataT]:
        return await self._accept(prompt, steer=steer, principal=principal)

    def has_active_subagent(self, child_session_id: str) -> bool:
        return self._runtime.subagents.is_active(child_session_id)

    def cancel_subagent(self, child_session_id: str) -> bool:
        return self._runtime.subagents.cancel(child_session_id)

    def owns_subagent(self, child_session_id: str) -> bool:
        return self._runtime.subagents.owns(child_session_id)

    async def set_title(self, title: str) -> None:
        await self._runtime.set_title(title)

    async def set_config_option(
        self,
        config_id: str,
        value: str | bool,
        *,
        remember_model: Callable[[str], Awaitable[None]] | None = None,
    ) -> schema.SetSessionConfigOptionResponse:
        return await self._runtime.config.set_config_option(
            config_id=config_id,
            session_id=self.session_id,
            value=value,
            remember_model=remember_model,
        )

    async def submit(
        self, prompt: str | Sequence[PromptContentBlock], *, principal: PrincipalT | None = None
    ) -> TurnHandle[OutputDataT]:
        """Queue a separate turn, even when another turn is running."""
        return await self._accept(prompt, principal=principal)

    async def steer(
        self, prompt: str | Sequence[PromptContentBlock], *, principal: PrincipalT | None = None
    ) -> TurnHandle[OutputDataT]:
        """Join the active turn at its next model request, or queue a follow-up.

        A consumed message shares the active turn's result. Messages left unconsumed
        when it ends become separate turns.
        """
        return await self._accept(prompt, steer=True, principal=principal)

    async def _accept(
        self,
        prompt: str | Sequence[PromptContentBlock],
        *,
        steer: bool = False,
        principal: PrincipalT | None = None,
    ) -> TurnHandle[OutputDataT]:
        self._registration._server._require_running()
        if self._closed:
            raise RuntimeError("session is closed")
        blocks = (
            (schema.TextContentBlock(text=prompt),) if isinstance(prompt, str) else tuple(prompt)
        )
        handle = self._new_handle(blocks, principal)
        immediate = self._runtime.commands.match_immediate(blocks)
        if immediate is not None:
            self._principal = principal
            self._context = copy_context()
            self._run_detached(self._answer(handle, immediate))
            return handle
        if (
            steer
            and self._active is not None
            and self._active._principal == principal
            and not self._runtime.commands.is_slash_command(blocks)
        ):
            self._steering.append(handle)
        else:
            self._queue.append(handle)
        self._context = copy_context()
        self._start_worker()
        return handle

    async def _answer(
        self,
        handle: TurnHandle[OutputDataT],
        command: Callable[[], Awaitable[schema.PromptResponse]],
    ) -> None:
        try:
            response = await command()
        except asyncio.CancelledError:
            handle._future.set_result(TurnResult("cancelled"))
            raise
        except Exception as exc:
            handle._future.set_exception(exc)
        else:
            handle._future.set_result(TurnResult(response.stop_reason))

    def _run_detached(self, work: Coroutine[object, object, None]) -> None:
        """Run ``work`` for the last prompt's sender, outside the context of any turn."""
        principal = self._principal

        async def run() -> None:
            with bind_workflow_principal(principal):
                await work

        task = asyncio.create_task(run(), context=self._context.copy())
        self._detached.add(task)
        task.add_done_callback(self._detached.discard)

    @staticmethod
    def _new_handle(
        prompt: tuple[PromptContentBlock, ...], principal: object | None
    ) -> TurnHandle[OutputDataT]:
        handle = TurnHandle[OutputDataT](
            uuid4().hex, prompt, asyncio.get_running_loop().create_future(), _principal=principal
        )
        # Consume unobserved failures without changing what result() raises.
        handle._future.add_done_callback(lambda f: f.exception() if not f.cancelled() else None)
        return handle

    def _take_steering(self) -> tuple[SteeringPrompt, ...]:
        pending = tuple(self._steering)
        self._steering.clear()
        self._joined.extend(pending)
        return tuple(SteeringPrompt(handle.prompt, handle.message_id) for handle in pending)

    def _cancel_steering(self) -> None:
        while self._steering:
            handle = self._steering.popleft()
            if not handle._future.done():
                handle._future.set_result(TurnResult("cancelled"))

    def _start_worker(self) -> None:
        if self._has_work() and self._worker is None:
            self._worker = asyncio.create_task(self._drain(), context=self._context.copy())

    async def _drain(self) -> None:
        try:
            while self._has_work() and not self._closed:
                # A prompt also delivers waiting background results, so it goes first.
                handle = (
                    self._queue.popleft() if self._queue else self._new_handle((), self._principal)
                )
                self._principal = handle._principal
                self._active = handle
                self._runtime.last_output = None
                self._runtime.workflow_invoked = False
                self._publish()
                with bind_workflow_principal(handle._principal):
                    task = asyncio.create_task(
                        self._runtime.execute(list(handle.prompt), message_id=handle.message_id)
                    )
                self._execution = task
                try:
                    response = await task
                    self._last_outcome = response.stop_reason
                    self._last_usage = response.usage
                    result = TurnResult[OutputDataT](
                        response.stop_reason,
                        self._runtime.last_output,
                        response.usage,
                        workflow_invoked=self._runtime.workflow_invoked,
                    )
                    for accepted in (handle, *self._joined):
                        accepted._future.set_result(result)
                except asyncio.CancelledError:
                    self._last_outcome = "cancelled"
                    self._last_usage = None
                    self._cancel_steering()
                    for accepted in (handle, *self._joined):
                        accepted._future.set_result(
                            TurnResult("cancelled", workflow_invoked=self._runtime.workflow_invoked)
                        )
                except Exception as exc:
                    self._last_outcome = "error"
                    self._last_usage = None
                    self._cancel_steering()
                    for accepted in (handle, *self._joined):
                        accepted._future.set_exception(exc)
                    if not handle.prompt:
                        # No prompt request waits for this turn to report the error.
                        await self._runtime.commands.report_failed_wake(exc)
                finally:
                    self._joined.clear()
                    # These messages were meant for this turn; run them before
                    # explicitly queued follow-ups if its last request already began.
                    self._queue.extendleft(reversed(self._steering))
                    self._steering.clear()
                    self._active = None
                    self._execution = None
                    # An idle update would let clients send local follow-ups ahead of queued work.
                    if self._closed or not self._has_work():
                        self._publish()
        finally:
            self._worker = None

    async def cancel(self) -> None:
        """Cancel and await the active turn and any unconsumed steering messages."""
        self._cancel_steering()
        execution, active = self._execution, self._active
        if execution is not None and active is not None:
            if not execution.cancelling():
                execution.cancel()
            await asyncio.gather(active.result(), return_exceptions=True)

    async def pending_prompts(self) -> tuple[TurnHandle[OutputDataT], ...]:
        """Return handles for turns currently queued behind the active turn."""
        return tuple(self._queue)

    async def clear_queue(self) -> None:
        """Discard all queued follow-up turns and resolve their handles as cancelled."""
        while self._queue:
            self._queue.popleft()._future.set_result(TurnResult("cancelled"))

    async def close(self) -> None:
        """Cancel active work, clear the queue, flush persistence, and release the live session."""
        async with self._registration._lock:
            if self._registration.active_session(self.session_id) is self:
                await self._close()

    async def _close(self) -> None:
        self._closed = True
        await self.cancel()
        await self.clear_queue()
        if self._worker is not None:
            await asyncio.shield(self._worker)
        if self._detached:
            # A task that has not started yet would not answer the prompt it belongs to.
            await asyncio.sleep(0)
            for task in self._detached:
                task.cancel()
            await asyncio.gather(*self._detached, return_exceptions=True)
        await self._runtime.subagents.close()
        await self._runtime.shells.close()
        await self._runtime.flush_persistence()
        await self._runtime.close_delivery()
        if self._runtime.observer is not None:
            self._runtime.observer.close()
        self._registration._sessions.pop(self.session_id, None)
        self._registration._views.pop(self.session_id, None)


@dataclass
class _RegistrationEntry(Generic[PrincipalT]):
    adapter: Callable[[PrincipalT | None], acp.Agent]
    close: Callable[[], Awaitable[None]]
    views: dict[str, SessionView]
    store: SessionStore[PrincipalT]


def _uses_host_workspace(config: AcpSessionConfig[AgentDepsT]) -> bool:
    workspace = config.workspace
    if workspace is None:
        return True
    ref = workspace if isinstance(workspace, WorkspaceRef) else workspace.ref
    return ref is not None and ref.provider in {"local", "windows"}


class RegisteredAgent(Generic[PrincipalT, AgentDepsT, OutputDataT]):
    """A registered agent factory and its live sessions on an ``AcpServer``.

    Obtained from ``AcpServer.add_agent``. Use it to create, retrieve, fork,
    cancel, close, or delete sessions programmatically from Python.
    """

    def __init__(
        self,
        server: AcpServer[PrincipalT],
        agent_id: str,
        factory: Callable[
            [SessionContext],
            AbstractAgent[AgentDepsT, OutputDataT]
            | Awaitable[AbstractAgent[AgentDepsT, OutputDataT]],
        ],
        *,
        deps: AgentDepsT,
        session_store: SessionStore[PrincipalT],
        model_resolver: ModelResolver | None,
        session_config: SessionConfigFunc[AgentDepsT] | None,
        attachment_config: AttachmentConfigFunc[AgentDepsT] | None,
        permission_policy: PermissionPolicy | None,
        permission_modes: Sequence[PermissionMode] | None,
        usage_limits: UsageLimits | None,
        tool_presenter: ToolCallPresenter | None,
        mcp_capabilities: schema.McpCapabilities | None,
        workspace_root: Path | None,
        cwd_validator: Callable[[str], None | Awaitable[None]] | None,
    ) -> None:
        self._server = server
        self.agent_id = agent_id
        self._factory = factory
        self._deps = deps
        self.store = session_store
        self._workspace_root = workspace_root.resolve(strict=True) if workspace_root else None
        if self._workspace_root is not None and not self._workspace_root.is_dir():
            raise ValueError("The workspace root must be a directory")
        self.resolver = model_resolver
        self._session_config = session_config
        self._cwd_validator = cwd_validator
        self._attachment_config = attachment_config
        self._permission_policy = permission_policy
        self._permission_modes = (
            DEFAULT_PERMISSION_MODES
            if permission_modes is None
            else validate_permission_modes(permission_modes)
        )
        self._usage_limits = usage_limits
        self._tool_presenter = tool_presenter
        self.mcp_capabilities = mcp_capabilities or schema.McpCapabilities()
        self._sessions: dict[str, Session[PrincipalT, AgentDepsT, OutputDataT]] = {}
        self._views: dict[str, SessionView] = {}
        self._lock = asyncio.Lock()

    async def _validate_session_cwd(self, cwd: str) -> str:
        if self._cwd_validator is None:
            return self.workspace_path(cwd)
        # A custom workspace may use a different path syntax than the host.
        if "\0" in cwd or not (
            PurePosixPath(cwd).is_absolute() or PureWindowsPath(cwd).is_absolute()
        ):
            raise ValueError("Enter an absolute workspace path")
        result = self._cwd_validator(cwd)
        if isawaitable(result):
            await result
        return cwd

    async def _make_runtime(
        self, session_id: str, cwd: str
    ) -> tuple[SessionRuntime[AgentDepsT, OutputDataT], AcpSessionConfig[AgentDepsT]]:
        context = SessionContext(agent_id=self.agent_id, session_id=session_id, cwd=cwd)
        result = self._factory(context)
        agent = await result if isawaitable(result) else result
        if self._session_config is None:
            config = AcpSessionConfig(deps=self._deps)
        else:
            config_result = self._session_config(context)
            config = await config_result if isawaitable(config_result) else config_result
        if self._cwd_validator is not None and _uses_host_workspace(config):
            raise ValueError("A custom cwd validator requires a custom session workspace")
        runtime = SessionRuntime(
            agent,
            agent_id=self.agent_id,
            session_store=self.store,
            model_resolver=self.resolver,
            attachment_config=self._attachment_config,
            permission_policy=self._permission_policy,
            permission_modes=self._permission_modes,
            usage_limits=self._usage_limits,
            tool_presenter=self._tool_presenter,
        )
        return runtime, config

    def _remember(
        self, runtime: SessionRuntime[AgentDepsT, OutputDataT]
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        self._server._require_running()
        session = Session(self, runtime)
        runtime.observer = self._server._make_observer(session.session_id, session.history())
        session._publish()
        self._sessions[session.session_id] = session
        self._views[session.session_id] = SessionView(
            session.history, session.status, runtime.observer
        )
        return session

    async def new_session(
        self, *, cwd: str, principal: PrincipalT | None = None
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        """Create and persist a new live session in ``cwd``."""
        self._server._require_running()
        cwd = await self._validate_session_cwd(cwd)
        session_id = uuid4().hex
        await self.store.create(session_id, cwd=cwd, principal=principal)
        try:
            runtime, config = await self._make_runtime(session_id, cwd)
            await runtime.create(session_id, cwd, config)
        except BaseException:
            await self._discard_failed_session(session_id, principal)
            raise
        return self._remember(runtime)

    async def _discard_failed_session(self, session_id: str, principal: PrincipalT | None) -> None:
        if isinstance(self.store, DeletableSessionStore):
            try:
                await self.store.delete(session_id, principal=principal)
            except Exception:
                pass

    def workspace_path(self, cwd: str) -> str:
        """Validate and resolve a working directory on the hrns host."""
        path = Path(cwd)
        if not path.is_absolute():
            raise ValueError("Enter an absolute workspace path on the server")
        try:
            resolved = path.resolve(strict=True)
        except (OSError, RuntimeError) as error:
            raise ValueError("The workspace directory is unavailable") from error
        if not resolved.is_dir():
            raise ValueError("The workspace path must be a directory")
        if self._workspace_root is not None and not resolved.is_relative_to(self._workspace_root):
            raise ValueError(f"Choose a workspace under {self._workspace_root}")
        return str(resolved)

    def _check_attachment_cwd(self, cwd: str | None, session_cwd: str) -> None:
        if cwd is None:
            return
        if self._cwd_validator is None:
            cwd = self.workspace_path(cwd)
        if cwd != session_cwd:
            raise ValueError("session cwd does not match")

    async def get_session(
        self, session_id: str, *, principal: PrincipalT | None = None
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        """Return a live session or restore it from the registration's store.

        Raises ``KeyError`` if ``session_id`` does not exist or is hidden from ``principal``.
        """
        return await self._get_session(session_id, principal=principal)

    async def _get_session(
        self, session_id: str, *, principal: PrincipalT | None, attachment_cwd: str | None = None
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        self._server._require_running()
        async with self._lock:
            self._server._require_running()
            stored = await self.store.load(
                session_id, principal=principal, operation="session/load"
            )
            if stored is None:
                raise KeyError(session_id)
            live = self._sessions.get(session_id)
            if live is not None:
                self._check_attachment_cwd(attachment_cwd, live.cwd)
                return live
            if self._cwd_validator is not None:
                self._check_attachment_cwd(attachment_cwd, stored.cwd)
            cwd = await self._validate_session_cwd(stored.cwd)
            if self._cwd_validator is None:
                self._check_attachment_cwd(attachment_cwd, cwd)
            runtime, config = await self._make_runtime(session_id, cwd)
            await runtime.restore(session_id, replace(stored, cwd=cwd), config)
            return self._remember(runtime)

    async def fork_session(
        self,
        session_id: str,
        *,
        cwd: str,
        cursor_id: str | None = None,
        principal: PrincipalT | None = None,
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        """Create a new session seeded with a snapshot of ``session_id``'s state.

        When ``cursor_id`` is ``None``, forks the whole session (including completed
        provider-valid steps from any in-flight turn). When ``cursor_id`` is given,
        slices the session strictly before that announced forkable cursor and raises
        ``ValueError`` if the cursor is unknown or not forkable.
        """
        self._server._require_running()
        async with self._lock:
            self._server._require_running()
            stored = await self.store.load(
                session_id, principal=principal, operation="session/fork"
            )
            if stored is None:
                raise KeyError(session_id)
            live = self._sessions.get(session_id)
            if live is not None:
                snapshot = live._runtime.fork_snapshot(cursor_id=cursor_id)
            elif cursor_id is not None:
                snapshot = _slice_stored_session_at_cursor(stored, cursor_id)
            else:
                snapshot = stored
            cwd = await self._validate_session_cwd(cwd)
            new_id = uuid4().hex
            await self.store.create(new_id, cwd=cwd, principal=principal)
            try:
                runtime, config = await self._make_runtime(new_id, cwd)
                # A child session belongs to one session, so subagents continue only in the original.
                snapshot = replace(snapshot, cwd=cwd, subagents={})
                await runtime.restore(new_id, snapshot, config, persist=True)
            except BaseException:
                await self._discard_failed_session(new_id, principal)
                raise
            return self._remember(runtime)

    async def cancel_session(self, session_id: str) -> None:
        """Cancel the active turn; raise KeyError if the session is unknown."""
        session = await self.get_session(session_id)
        await session.cancel()

    async def close_session(self, session_id: str) -> None:
        """Close the session, preserving stored history; raise KeyError if unknown."""
        session = await self.get_session(session_id)
        await session.close()

    def connection(
        self, principal: PrincipalT | None = None
    ) -> PydanticAIACPAgent[PrincipalT, AgentDepsT, OutputDataT]:
        from .adapter import PydanticAIACPAgent

        return PydanticAIACPAgent(self, principal=principal)

    def active_session(
        self, session_id: str
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT] | None:
        return self._sessions.get(session_id)

    async def delete_session(
        self,
        session_id: str,
        *,
        owner: Client | None,
        principal: PrincipalT | None = None,
    ) -> None:
        """Close (if loaded) and permanently delete one stored session."""
        if not isinstance(self.store, DeletableSessionStore):
            raise acp.RequestError.method_not_found("session/delete")
        async with self._lock:
            stored = await self.store.load(
                session_id, principal=principal, operation="session/delete"
            )
            if stored is None:
                return
            session = self._sessions.get(session_id)
            if session is not None:
                attached = session.attached_client
                if attached is not None and attached is not owner:
                    raise acp.RequestError.invalid_params(
                        {"reason": "session has another ACP client"}
                    )
                await session._close()
            await self.store.delete(session_id, principal=principal)

    async def set_session_title(
        self,
        session_id: str,
        title: str,
        *,
        principal: PrincipalT | None = None,
    ) -> None:
        """Persist a client-chosen title for a live or stored session."""
        async with self._lock:
            stored = await self.store.load(
                session_id, principal=principal, operation="session/set_title"
            )
            if stored is None:
                raise KeyError(session_id)
            session = self._sessions.get(session_id)
            if session is not None and not session.closed:
                await session.set_title(title)
            else:
                await self.store.save(session_id, replace(stored, title=title))

    async def close(self) -> None:
        await asyncio.gather(*(session.close() for session in tuple(self._sessions.values())))

    def options_snapshot(self) -> dict[str, ConfigOptions | None]:
        return {sid: session.config_options() for sid, session in self._sessions.items()}

    async def push_option_changes(self, before: dict[str, ConfigOptions | None]) -> None:
        async with self._lock:
            for sid, session in tuple(self._sessions.items()):
                await session._runtime.config.push_option_changes(before.get(sid))

    def has_pending_runs(self) -> bool:
        return any(
            session.execution_status() != "idle" or session.has_background_work()
            for session in self._sessions.values()
        )


class AcpServer(Generic[PrincipalT]):
    """Own registered agents and live sessions in one process and event loop."""

    def __init__(self) -> None:
        self._registrations: dict[str, _RegistrationEntry[PrincipalT]] = {}
        self._stores: list[SessionStore[PrincipalT]] = []
        self._resolvers: list[ModelResolver] = []
        self._running = False
        self._started = False

    def add_agent(
        self,
        agent_id: str,
        *,
        factory: Callable[
            [SessionContext],
            AbstractAgent[AgentDepsT, OutputDataT]
            | Awaitable[AbstractAgent[AgentDepsT, OutputDataT]],
        ],
        deps: AgentDepsT = None,
        session_store: SessionStore[PrincipalT] | None = None,
        model_resolver: ModelResolver | None = None,
        session_config: SessionConfigFunc[AgentDepsT] | None = None,
        attachment_config: AttachmentConfigFunc[AgentDepsT] | None = None,
        permission_policy: PermissionPolicy | None = None,
        permission_modes: Sequence[PermissionMode] | None = None,
        usage_limits: UsageLimits | None = None,
        tool_presenter: ToolCallPresenter | None = None,
        mcp_capabilities: schema.McpCapabilities | None = None,
        workspace_root: Path | None = None,
        cwd_validator: Callable[[str], None | Awaitable[None]] | None = None,
    ) -> RegisteredAgent[PrincipalT, AgentDepsT, OutputDataT]:
        """Register an agent factory under ``agent_id`` before starting the server.

        Args:
            agent_id: Safe URL segment (letters, digits, ``_``, ``-``) identifying the agent.
            factory: Sync or async callable taking ``SessionContext`` and returning a
                fresh Pydantic AI agent for each live or restored session.
            deps: Default agent dependencies when ``session_config`` is not provided.
            session_store: Dedicated ``SessionStore`` for this agent. Defaults to a
                separate ``InMemorySessionStore``.
            model_resolver: Optional ``ModelResolver`` for model switching, session config
                options, and provider routing.
            session_config: Per-session callable returning ``AcpSessionConfig``. Runs after
                store authorization and receives the same validated cwd as the agent factory.
            attachment_config: Per-attachment callable returning ``AcpAttachmentConfig``
                for client-provided MCP, filesystem, or terminal toolsets.
            permission_policy: Maps a ``ToolCallPermission`` to the scope key used by
                "always allow" / "always reject" decisions.
            permission_modes: Allowed values for the ``permissions`` session config option.
                Defaults to ``("ask", "reads", "all")``; pass ``()`` to disable the option.
            usage_limits: Optional Pydantic AI ``UsageLimits`` applied to every run. Background
                subagents and the turns their results start share the limits of the prompt.
            tool_presenter: Optional ``ToolCallPresenter`` customizing ACP tool-call UI.
            mcp_capabilities: Advertised client MCP transports (requires ``attachment_config``).
            workspace_root: Optional host directory restricting local session ``cwd`` paths.
            cwd_validator: Side-effect-free sync or async validator for custom workspace paths.
                Raise ``ValueError`` for an invalid path; an accepted path is kept verbatim.
                May run before store authorization. Requires ``session_config`` to return a
                custom workspace and cannot be combined with ``workspace_root``.
        """
        if self._started:
            raise RuntimeError("register agents before starting the server")
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]*", agent_id):
            raise ValueError("agent_id must be a safe route segment")
        if agent_id in self._registrations:
            raise ValueError(f"agent already registered: {agent_id}")
        store = session_store if session_store is not None else InMemorySessionStore[PrincipalT]()
        if any(store is prior for prior in self._stores):
            raise ValueError("give each agent a separate store or explicit partition instance")
        if model_resolver is not None and any(model_resolver is prior for prior in self._resolvers):
            raise ValueError("give each agent its own model resolver")
        if mcp_capabilities is not None and attachment_config is None:
            raise ValueError("client MCP requires attachment_config")
        if cwd_validator is not None:
            if workspace_root is not None:
                raise ValueError("cwd_validator cannot be combined with workspace_root")
            if session_config is None:
                raise ValueError("cwd_validator requires session_config")
        registration = RegisteredAgent(
            self,
            agent_id,
            factory,
            deps=deps,
            session_store=store,
            model_resolver=model_resolver,
            session_config=session_config,
            attachment_config=attachment_config,
            permission_policy=permission_policy,
            permission_modes=permission_modes,
            usage_limits=usage_limits,
            tool_presenter=tool_presenter,
            mcp_capabilities=mcp_capabilities,
            workspace_root=workspace_root,
            cwd_validator=cwd_validator,
        )
        self._registrations[agent_id] = _RegistrationEntry(
            registration.connection, registration.close, registration._views, registration.store
        )
        self._stores.append(store)
        if model_resolver is not None:
            self._resolvers.append(model_resolver)
        return registration

    def _require_running(self) -> None:
        if not self._running:
            raise RuntimeError("use 'async with server' before creating or running sessions")

    def _make_observer(self, session_id: str, history: list[ModelMessage]) -> RunObserver | None:
        return None

    async def __aenter__(self) -> AcpServer[PrincipalT]:
        if self._started:
            raise RuntimeError("server lifecycle can only be entered once")
        self._started = self._running = True
        return self

    async def __aexit__(self, *exc: object) -> None:
        self._running = False
        await asyncio.gather(*(entry.close() for entry in self._registrations.values()))

    def mount_acp(
        self,
        app: FastAPI,
        *,
        prefix: str = "/acp",
        authenticate: Authenticator[PrincipalT] | None = None,
        api_key_login: ApiKeyLogin[PrincipalT] | None = None,
    ) -> None:
        """Mount ACP WebSocket endpoints onto a FastAPI application.

        Exposes ``WS {prefix}/{agent_id}`` for every registered agent.

        Args:
            app: The FastAPI application to register routes on.
            prefix: Route prefix for ACP WebSocket endpoints.
            authenticate: Optional async callback resolving an ``HTTPConnection`` to a
                principal, or ``None`` to admit anonymous connections.
            api_key_login: Optional host policy for direct HTTPS API-key sign-in.
                Requires an authenticator that accepts both WebSocket and HTTP requests.
        """
        from ..fastapi import mount_acp_routes

        mount_acp_routes(
            self, app, prefix=prefix, authenticate=authenticate, api_key_login=api_key_login
        )
