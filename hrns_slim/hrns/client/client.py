"""The ACP client core: one connection, sessions, extension calls, events.

The official ACP SDK performs dispatch and type handling. This module owns
session lifecycle, event normalization, extension negotiation, and the
interaction policy boundary. No runtime or Pydantic AI imports live here.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Sequence
from typing import TYPE_CHECKING

from acp import RequestError
from acp.client.connection import ClientSideConnection
from acp.interfaces import Agent as AcpAgentProtocol
from acp.schema import (
    AcceptElicitationResponse,
    AcpMcpServer,
    AllowedOutcome,
    AuthAccount,
    AuthenticateResponse,
    AuthMethodAgent,
    BooleanConfigOptionCapabilities,
    CancelElicitationResponse,
    ClientCapabilities,
    ClientSessionCapabilities,
    CompactionCapabilities,
    CreateElicitationResponse,
    CreateTerminalResponse,
    DeclineElicitationResponse,
    DeniedOutcome,
    ElicitationCapabilities,
    ElicitationMode,
    EnvVariable,
    FileSystemCapabilities,
    InitializeResponse,
    KillTerminalResponse,
    MessageMcpResponse,
    NoticeCapabilities,
    PermissionOption,
    PlanCapabilities,
    PromptResponse,
    ReadTextFileResponse,
    ReleaseTerminalResponse,
    RequestPermissionResponse,
    SessionConfigOptionsCapabilities,
    SessionUpdateSubagentUpdate,
    SubagentCapabilities,
    TerminalAuthMethod,
    TerminalOutputResponse,
    ToolCallUpdate,
    WaitForTerminalExitResponse,
    WriteTextFileResponse,
)

from ..shared.errors import (
    HrnsClientError,
    InteractionRejected,
    InteractionRequired,
    describe_rpc_error,
)
from .attachments import PromptBlock
from .bus import EventBus
from .connection import ConnectionLifecycle
from .constants import (
    CLIENT_NAME,
    CONNECT_TIMEOUT,
)
from .events import (
    SessionsListed,
)
from .interactions import InteractionPolicy, RequireInteractions
from .io import (
    FS_READ_TEXT_FILE,
    FS_WRITE_TEXT_FILE,
    TERMINAL,
    ClientIo,
    ClientIoMode,
    ClientIoPolicy,
)
from .payloads import elicitation_record, normalize_permission
from .session import SessionLifecycle, SessionProxy
from .skills import SkillMention
from .transport import AgentTransport, ConnectionBundle
from .turn import TurnService
from .updates import dispatch_update

if TYPE_CHECKING:
    from .mcp_provider import ClientMcpProvider

__all__ = ["HrnsAcpClient", "DEFAULT_INTERACTION_POLICY"]

DEFAULT_INTERACTION_POLICY: InteractionPolicy = RequireInteractions()


class HrnsAcpClient:
    """A single ACP connection to one agent.

    ``transport_factory`` is re-invoked for every (re)connect, so transports
    may be stateful (a process launch or a WebSocket).
    """

    def __init__(
        self,
        transport_factory: Callable[[], AgentTransport] | AgentTransport,
        *,
        policy: InteractionPolicy | None = None,
        connect_timeout: float = CONNECT_TIMEOUT,
        auth_method: str = "",
        client_io: ClientIoMode = "all",
        mcp: ClientMcpProvider | None = None,
    ) -> None:
        self.policy: InteractionPolicy = policy or DEFAULT_INTERACTION_POLICY
        self.connect_timeout = connect_timeout
        self.auth_method = auth_method.strip()
        self.io = ClientIo(ClientIoPolicy(mode=client_io))
        self.mcp = mcp

        self.bus = EventBus()
        self.initialized: InitializeResponse | None = None
        self.capabilities: ClientCapabilities = self._build_capabilities()
        self.agent_name = CLIENT_NAME
        self.agent_version = ""
        self.agent_title = CLIENT_NAME
        self.auth_methods: list[TerminalAuthMethod | AuthMethodAgent] = []

        self._inflight_updates = 0
        self._session_load_buffers: dict[str, list[tuple[str, object]]] = {}
        self._subagent_parents: dict[str, str] = {}
        self.sessions = SessionLifecycle(self)
        self.turns = TurnService(self)
        self.connection_lifecycle = ConnectionLifecycle(self, transport_factory, connect_timeout)
        self._pending_interaction_error: HrnsClientError | None = None

    # ------------------------------------------------------------------ setup

    def _build_capabilities(self) -> ClientCapabilities:
        offered = self.io.policy.offered
        return ClientCapabilities(
            fs=FileSystemCapabilities(
                read_text_file=FS_READ_TEXT_FILE in offered,
                write_text_file=FS_WRITE_TEXT_FILE in offered,
            ),
            terminal=TERMINAL in offered,
            session=ClientSessionCapabilities(
                compaction=CompactionCapabilities(),
                notices=NoticeCapabilities(),
                config_options=SessionConfigOptionsCapabilities(
                    boolean=BooleanConfigOptionCapabilities(),
                ),
            ),
            plan=PlanCapabilities(),
            subagents=SubagentCapabilities(),
            elicitation=ElicitationCapabilities(form={}, url={}),
        )

    @property
    def bundle(self) -> ConnectionBundle:
        return self.connection_lifecycle.bundle

    @property
    def connection(self) -> ClientSideConnection:
        return self.bundle.conn

    @property
    def connected(self) -> bool:
        return self.connection_lifecycle.connected

    async def mcp_declarations(self) -> tuple[AcpMcpServer, ...]:
        """Declarations for the pre-approved MCP servers in this session."""
        return await self.mcp.declarations() if self.mcp is not None else ()

    # --------------------------------------------------------------- lifecycle

    async def connect(self) -> InitializeResponse:
        response = await self.connection_lifecycle.connect()
        if self.mcp is not None:
            try:
                await self.mcp.start(self.connection, self.initialized)
            except BaseException:
                await self.connection_lifecycle.disconnect()
                await self.io.close()
                raise
        return response

    async def disconnect(self) -> None:
        try:
            if self.mcp is not None:
                await self.mcp.close()
        finally:
            await self.connection_lifecycle.disconnect()
            await self.io.close()

    @property
    def supports_load(self) -> bool:
        return self.sessions.supports_load

    async def new_session(
        self,
        cwd: str,
        *,
        additional_directories: list[str] | None = None,
    ) -> SessionProxy:
        return await self.sessions.new_session(
            cwd,
            additional_directories=additional_directories,
        )

    async def load_session(
        self,
        session_id: str,
        cwd: str,
        *,
        additional_directories: list[str] | None = None,
        replay: bool = True,
    ) -> SessionProxy:
        return await self.sessions.load_session(
            session_id,
            cwd,
            additional_directories=additional_directories,
            replay=replay,
        )

    async def resume_session(
        self,
        session_id: str,
        cwd: str,
        *,
        additional_directories: list[str] | None = None,
    ) -> SessionProxy:
        return await self.sessions.resume_session(
            session_id,
            cwd,
            additional_directories=additional_directories,
        )

    async def fork_session(
        self,
        session_id: str,
        cwd: str,
        *,
        cursor_id: str | None = None,
        additional_directories: list[str] | None = None,
    ) -> SessionProxy:
        return await self.sessions.fork_session(
            session_id,
            cwd,
            cursor_id=cursor_id,
            additional_directories=additional_directories,
        )

    async def list_sessions(
        self, cwd: str | None = None, cursor: str | None = None
    ) -> SessionsListed:
        return await self.sessions.list_sessions(cwd=cwd, cursor=cursor)

    async def close_session(self, session_id: str) -> None:
        self._prune_subagent_parents(session_id)
        await self.sessions.close_session(session_id)

    async def set_session_title(self, session_id: str, title: str) -> str:
        return await self.sessions.set_session_title(session_id, title)

    async def delete_session(self, session_id: str) -> None:
        self._prune_subagent_parents(session_id)
        await self.sessions.delete_session(session_id)

    async def authenticate(self, method_id: str) -> AuthenticateResponse:
        try:
            return await self.connection.authenticate(method_id=method_id)
        except RequestError as exc:
            raise HrnsClientError(describe_rpc_error("authenticate", exc)) from exc

    # ------------------------------------------------------------- turn control

    async def prompt(
        self,
        session_id: str,
        prompt: str | list[PromptBlock],
        *,
        display_text: str | None = None,
        skills: Sequence[SkillMention] = (),
    ) -> PromptResponse:
        return await self.turns.prompt(session_id, prompt, display_text=display_text, skills=skills)

    async def cancel(self, session_id: str) -> None:
        await self.turns.cancel(session_id)

    async def set_mode(self, session_id: str, mode_id: str) -> None:
        await self.turns.set_mode(session_id, mode_id)

    async def set_config_option(
        self, session_id: str, config_id: str, value: str | bool
    ) -> tuple[dict[str, object], ...]:
        return await self.turns.set_config_option(session_id, config_id, value)

    async def drain_events(self, *, timeout: float = 1.0) -> None:
        """Let notification handlers and event consumers catch up with a prompt response."""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        stable = 0
        while loop.time() < deadline:
            await asyncio.sleep(0)
            await self.bus.drain()
            if self._inflight_updates == 0:
                stable += 1
                if stable >= 3:
                    return
                await asyncio.sleep(0.01)
            else:
                stable = 0
        await self.bus.drain()

    # ------------------------------------------------------- client callbacks

    def _root_session_id(self, session_id: str) -> str:
        """Walk parent links (bounded against cycles) to find the root session id."""
        current = session_id
        for _ in range(8):
            parent = self._subagent_parents.get(current)
            if parent is None or parent == current:
                return current
            current = parent
        return current

    def _prune_subagent_parents(self, root_session_id: str) -> None:
        stale = [
            child_id
            for child_id in self._subagent_parents
            if child_id == root_session_id or self._root_session_id(child_id) == root_session_id
        ]
        for child_id in stale:
            self._subagent_parents.pop(child_id, None)

    async def session_update(self, session_id: str, update: object, **kwargs: object) -> None:
        self._inflight_updates += 1
        try:
            if isinstance(update, SessionUpdateSubagentUpdate):
                self._subagent_parents[update.session_id] = session_id
            root_id = self._root_session_id(session_id)
            buffer = self._session_load_buffers.get(root_id)
            if buffer is not None:
                buffer.append((session_id, update))
                return
            dispatch_update(self.bus, session_id, update)
        finally:
            self._inflight_updates -= 1

    def begin_session_load(self, session_id: str) -> None:
        """Buffer replay/live overlap until the load response completes."""
        self._session_load_buffers[session_id] = []

    def complete_session_load(self, session_id: str) -> None:
        """Publish the buffered replay in arrival order."""
        for target_id, update in self._session_load_buffers.pop(session_id, []):
            if target_id == "hrns/session/state" and isinstance(update, dict):
                self.turns.apply_server_state(update)
            else:
                dispatch_update(self.bus, target_id, update)

    def abort_session_load(self, session_id: str) -> None:
        """Discard an incomplete replay; it is never authoritative client state."""
        self._session_load_buffers.pop(session_id, None)

    async def request_permission(
        self,
        session_id: str,
        tool_call: ToolCallUpdate,
        options: list[PermissionOption],
        **kwargs: object,
    ) -> RequestPermissionResponse:
        record = normalize_permission(session_id, tool_call, options)
        try:
            decision = await self.policy.choose_permission(record)
        except (InteractionRequired, InteractionRejected) as exc:
            # Remember the policy failure so the turn fails with a clear error, and
            # tell the agent "cancelled" so it can wind down instead of waiting.
            self._pending_interaction_error = exc
            return RequestPermissionResponse(outcome=DeniedOutcome(outcome="cancelled"))
        if decision.option_id is None:
            return RequestPermissionResponse(outcome=DeniedOutcome(outcome="cancelled"))
        return RequestPermissionResponse(
            outcome=AllowedOutcome(outcome="selected", option_id=decision.option_id)
        )

    def take_interaction_error(self) -> HrnsClientError | None:
        """Return and clear the interaction the policy could not answer, if any."""
        error, self._pending_interaction_error = self._pending_interaction_error, None
        return error

    async def create_elicitation(
        self, message: str, mode: ElicitationMode, **kwargs: object
    ) -> CreateElicitationResponse:
        record = elicitation_record(message, mode)
        try:
            answer = await self.policy.answer_elicitation(record)
        except (InteractionRequired, InteractionRejected) as exc:
            self._pending_interaction_error = exc
            return DeclineElicitationResponse(action="decline")
        if answer.action == "accept":
            return AcceptElicitationResponse(action="accept", content=answer.content or None)
        if answer.action == "cancel":
            return CancelElicitationResponse(action="cancel")
        return DeclineElicitationResponse(action="decline")

    async def complete_elicitation(self, elicitation_id: str, **kwargs: object) -> None:
        return None

    async def auth_status_update(
        self, state: str, accounts: list[AuthAccount] | None = None, **kwargs: object
    ) -> None:
        return None

    async def read_text_file(
        self,
        session_id: str,
        path: str,
        line: int | None = None,
        limit: int | None = None,
        **kwargs: object,
    ) -> ReadTextFileResponse:
        return await self.io.read_text_file(session_id, path, line=line, limit=limit)

    async def write_text_file(
        self, session_id: str, path: str, content: str, **kwargs: object
    ) -> WriteTextFileResponse | None:
        return await self.io.write_text_file(session_id, path, content)

    async def create_terminal(
        self,
        session_id: str,
        command: str,
        args: list[str] | None = None,
        env: list[EnvVariable] | None = None,
        cwd: str | None = None,
        output_byte_limit: int | None = None,
        **kwargs: object,
    ) -> CreateTerminalResponse:
        return await self.io.create_terminal(
            session_id,
            command,
            args=args,
            env=env,
            cwd=cwd,
            output_byte_limit=output_byte_limit,
        )

    async def terminal_output(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> TerminalOutputResponse:
        return await self.io.terminal_output(session_id, terminal_id)

    async def wait_for_terminal_exit(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> WaitForTerminalExitResponse:
        return await self.io.wait_for_terminal_exit(session_id, terminal_id)

    async def kill_terminal(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> KillTerminalResponse | None:
        await self.io.kill_terminal(session_id, terminal_id)
        return None

    async def release_terminal(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> ReleaseTerminalResponse | None:
        await self.io.release_terminal(session_id, terminal_id)
        return None

    def on_connect(self, conn: AcpAgentProtocol) -> None:
        return None

    async def mcp_message(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        session_id: str | None = None,
        tool_call_id: str | None = None,
        **kwargs: object,
    ) -> MessageMcpResponse:
        if self.mcp is None:
            raise RequestError.method_not_found("mcp/message")
        return await self.mcp.handle_request(
            server_id=server_id,
            request_id=request_id,
            method=method,
            params=params,
            meta=kwargs or None,
        )

    async def ext_method(self, method: str, params: dict[str, object]) -> dict[str, object]:
        raise RequestError.method_not_found(method)

    async def ext_notification(self, method: str, params: dict[str, object]) -> None:
        if method == "hrns/session/state":
            session_id = params.get("sessionId")
            if isinstance(session_id, str) and session_id in self._session_load_buffers:
                self._session_load_buffers[session_id].append(("hrns/session/state", params))
            else:
                self.turns.apply_server_state(params)
