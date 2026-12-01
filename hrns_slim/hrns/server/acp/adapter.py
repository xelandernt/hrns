"""Connection-scoped ACP dispatch to registered, server-owned sessions."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable, Generator, Sequence
from contextlib import contextmanager, nullcontext
from dataclasses import replace
from typing import Generic, Literal

import acp
from acp import schema
from acp.interfaces import Client
from acp.router import MessageRouter
from pydantic_ai.exceptions import ModelConnectionError, ModelHTTPError
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT

from hrns.shared.acp_mcp import McpOverAcpCaller, bind_caller

from .._types import PrincipalT
from ..models import ModelChoice
from .content import PromptContentBlock
from .host import RegisteredAgent, Session
from .runtime import _MODEL_CONFIG_ID, ConfigOptions
from .session import McpServers
from .store import (
    DeletableSessionStore,
    ListableSessionStore,
    SessionAccess,
    SessionStoreError,
    SessionSummary,
    StoredSession,
    normalize_title,
)

_logger = logging.getLogger(__name__)


@contextmanager
def _store_errors() -> Generator[None]:
    try:
        yield
    except PermissionError as exc:
        raise acp.RequestError(-32003, "Not authorized") from exc
    except SessionStoreError as exc:
        raise acp.RequestError(-32010, str(exc)) from exc


class PydanticAIACPAgent(acp.Agent, Generic[PrincipalT, AgentDepsT, OutputDataT]):
    def __init__(
        self,
        registration: RegisteredAgent[PrincipalT, AgentDepsT, OutputDataT],
        *,
        principal: PrincipalT | None = None,
    ) -> None:
        self._provider_management_lock = asyncio.Lock()
        self._auth_lock = asyncio.Lock()
        self._prompt_admission = asyncio.Lock()
        self._remember_model: Callable[[str], Awaitable[None]] | None = None
        self._provider_editor: (
            Callable[[str, dict[str, object]], Awaitable[dict[str, object]]] | None
        ) = None
        self._auth_methods_provider: (
            Callable[[bool], Sequence[schema.AuthMethodAgent | schema.TerminalAuthMethod]] | None
        ) = None
        self._authenticate_handler: (
            Callable[[str, Client, schema.ClientCapabilities | None, int | str], Awaitable[None]]
            | None
        ) = None
        self._principal = principal
        self._registration = registration
        self._session_store = registration.store
        self._model_resolver = registration.resolver
        self._conn: Client | None = None
        self._client_capabilities: schema.ClientCapabilities | None = None
        self._sessions: dict[str, Session[PrincipalT, AgentDepsT, OutputDataT]] = {}
        self._name = registration.agent_id
        self._version = "0.1.0"
        self._mcp_capabilities = registration.mcp_capabilities
        self._prompt_capabilities = schema.PromptCapabilities()
        self._mcp_caller = McpOverAcpCaller()
        self._mcp_channel = None

    def on_connect(self, conn: Client) -> None:
        self.attach_client(conn)

    def bind_v1_mcp(self, conn: Client, router: MessageRouter) -> None:
        self._mcp_channel = bind_caller(conn, self._mcp_caller, router=router)

    def attach_client(self, conn: Client) -> None:
        """Adopt a client connection without the MCP-over-ACP binding.

        ``bind_caller`` installs routes on the SDK's ``MessageRouter``, which an ACP v2
        client connection does not use, so the v2 leg runs without MCP-over-ACP until
        the bridge carries it.
        """
        self._conn = conn

    def detach(self) -> None:
        for session in self._sessions.values():
            if session._runtime._conn is self._conn:
                session._runtime.detach()
        self._sessions.clear()

    async def _load(self, session_id: str, operation: SessionAccess) -> StoredSession:
        with _store_errors():
            stored = await self._session_store.load(
                session_id, principal=self._principal, operation=operation
            )
        if stored is None:
            raise acp.RequestError.invalid_params({"session_id": session_id})
        return stored

    async def _session(
        self, session_id: str, operation: SessionAccess
    ) -> Session[PrincipalT, AgentDepsT, OutputDataT]:
        await self._load(session_id, operation)
        session = self._sessions.get(session_id)
        if session is None or session._closed or session._runtime._conn is not self._conn:
            raise acp.RequestError.invalid_params(
                {"session_id": session_id, "reason": "session is not attached"}
            )
        return session

    async def _attach(
        self,
        session: Session[PrincipalT, AgentDepsT, OutputDataT],
        mcp_servers: McpServers,
        *,
        replay: bool = True,
    ) -> None:
        if self._conn is None:
            raise RuntimeError("ACP connection has not initialized")
        await session._runtime.attach(
            self._conn,
            self._client_capabilities,
            mcp_servers,
            self._mcp_caller,
            self._mcp_channel,
            replay=replay,
        )
        self._sessions[session.session_id] = session

    async def new_session(
        self,
        cwd: str,
        additional_directories: list[str] | None = None,
        mcp_servers: McpServers = None,
        system_prompt: schema.SystemPrompt | None = None,
        config_options: list[
            schema.InitialSessionConfigOption1 | schema.InitialSessionConfigOption2
        ]
        | None = None,
        **kwargs: object,
    ) -> schema.NewSessionResponse:
        try:
            with _store_errors():
                session = await self._registration.new_session(cwd=cwd, principal=self._principal)
        except ValueError as exc:
            raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
        runtime = session._runtime
        try:
            response_options = runtime._config_options(runtime.state)
            meta = await runtime._session_meta()
            await self._attach(session, mcp_servers)
            return schema.NewSessionResponse(
                session_id=session.session_id,
                config_options=response_options,
                field_meta={**meta, "hrns/session/state": session.status()},
            )
        except BaseException:
            await session.close()
            raise

    async def load_session(
        self,
        cwd: str,
        session_id: str,
        mcp_servers: McpServers = None,
        additional_directories: list[str] | None = None,
        system_prompt: schema.SystemPrompt | None = None,
        config_options: list[
            schema.InitialSessionConfigOption1 | schema.InitialSessionConfigOption2
        ]
        | None = None,
        **kwargs: object,
    ) -> schema.LoadSessionResponse:
        try:
            with _store_errors():
                session = await self._registration.get_session(
                    session_id, principal=self._principal
                )
        except KeyError as exc:
            raise acp.RequestError.invalid_params({"session_id": session_id}) from exc
        except ValueError as exc:
            raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
        try:
            workspace = self._registration.workspace_path(cwd)
        except ValueError as exc:
            raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
        if workspace != session.cwd:
            raise acp.RequestError.invalid_params({"reason": "session cwd does not match"})
        runtime = session._runtime
        response_options = runtime._config_options(runtime.state)
        meta = await runtime._session_meta()
        await self._attach(session, mcp_servers)
        return schema.LoadSessionResponse(
            config_options=response_options,
            field_meta={**meta, "hrns/session/state": session.status()},
        )

    async def prompt(
        self, session_id: str, prompt: list[PromptContentBlock], **kwargs: object
    ) -> schema.PromptResponse:
        async with self._prompt_admission:
            session = await self._session(session_id, "session/prompt")
            is_command = session._runtime.is_slash_command(prompt)
            if session._runtime.requires_model_for_prompt(prompt):
                await session._runtime._ensure_model_ready(session._runtime.state.model)
                session._runtime.check_prompt_setup()
            handle = await session._accept(prompt, self._conn, steer=not is_command)
        try:
            with _store_errors():
                result = await handle.result()
        except ModelConnectionError as exc:
            _logger.warning(
                "Model provider connection failed for session %s", session_id, exc_info=True
            )
            raise acp.RequestError(-32603, "Connection to the model provider failed.") from exc
        except ModelHTTPError as exc:
            if self._provider_editor is not None and exc.status_code in {401, 403}:
                raise acp.RequestError(
                    -32000,
                    "The provider rejected authentication. Check its credentials in /providers.",
                ) from exc
            raise
        return schema.PromptResponse(stop_reason=result.stop_reason, usage=result.usage)

    async def cancel(self, session_id: str, **kwargs: object) -> None:
        # Prefer an active subagent match first so historical child ids copied into a
        # forked session never shadow or collide with a live child session.
        historical_parent: Session[PrincipalT, AgentDepsT, OutputDataT] | None = None
        for parent in self._sessions.values():
            if parent._closed or parent._runtime._conn is not self._conn:
                continue
            if parent._runtime.has_active_subagent(session_id):
                await self._load(parent.session_id, "session/cancel")
                parent._runtime.cancel_subagent(session_id)
                return
            if historical_parent is None and parent._runtime.owns_subagent(session_id):
                historical_parent = parent
        if historical_parent is not None:
            await self._load(historical_parent.session_id, "session/cancel")
            return
        session = await self._session(session_id, "session/cancel")
        await session.cancel()

    async def close_session(self, session_id: str, **kwargs: object) -> schema.CloseSessionResponse:
        session = await self._session(session_id, "session/close")
        await session.close()
        self._sessions.pop(session_id, None)
        return schema.CloseSessionResponse()

    async def delete_session(
        self, session_id: str, **kwargs: object
    ) -> schema.DeleteSessionResponse:
        store = self._deletable_store
        if store is None or self._listable_store is None:
            raise acp.RequestError.method_not_found("session/delete")
        async with self._registration._lock:
            await self._load(session_id, "session/delete")
            session = self._registration._sessions.get(session_id)
            if session is not None:
                if session._runtime._conn is not None and session._runtime._conn is not self._conn:
                    raise acp.RequestError.invalid_params(
                        {"reason": "session has another ACP client"}
                    )
                await session._close()
                self._registration._sessions.pop(session_id, None)
                self._registration._views.pop(session_id, None)
                self._sessions.pop(session_id, None)
            with _store_errors():
                await store.delete(session_id, principal=self._principal)
        return schema.DeleteSessionResponse()

    def _options_snapshot(self) -> dict[str, ConfigOptions | None]:
        return self._registration._options_snapshot()

    async def _push_option_changes(self, before: dict[str, ConfigOptions | None]) -> None:
        await self._registration._push_option_changes(before)

    @property
    def _listable_store(self) -> ListableSessionStore[PrincipalT] | None:
        store = self._session_store
        return store if isinstance(store, ListableSessionStore) else None

    @property
    def _deletable_store(self) -> DeletableSessionStore[PrincipalT] | None:
        store = self._session_store
        return store if isinstance(store, DeletableSessionStore) else None

    def _model_choices(self) -> Sequence[ModelChoice]:
        """The models advertised in the ``model`` config option, in priority order."""
        resolver = self._model_resolver
        return resolver.list_models() if resolver is not None else ()

    async def initialize(
        self,
        protocol_version: int,
        client_capabilities: schema.ClientCapabilities | None = None,
        client_info: schema.Implementation | None = None,
        **kwargs: object,
    ) -> schema.InitializeResponse:
        """Negotiate the protocol version and advertise the agent's capabilities."""
        self._client_capabilities = client_capabilities
        if 1 <= protocol_version <= acp.PROTOCOL_VERSION:
            negotiated_version = protocol_version
        else:
            negotiated_version = acp.PROTOCOL_VERSION
        session_capabilities = schema.SessionCapabilities(
            close=schema.SessionCloseCapabilities(),
            fork=schema.SessionForkCapabilities(),
            title=schema.SessionTitleCapabilities(),
        )
        if self._listable_store is not None:
            session_capabilities.list = schema.SessionListCapabilities()
            if self._deletable_store is not None:
                session_capabilities.delete = schema.SessionDeleteCapabilities()
        terminal_auth = bool(
            client_capabilities is not None
            and client_capabilities.auth is not None
            and client_capabilities.auth.terminal
        )
        auth_methods = (
            list(self._auth_methods_provider(terminal_auth))
            if self._auth_methods_provider is not None
            else []
        )
        return schema.InitializeResponse(
            protocol_version=negotiated_version,
            agent_capabilities=schema.AgentCapabilities(
                load_session=self._session_store is not None,
                prompt_capabilities=self._prompt_capabilities,
                mcp_capabilities=self._mcp_capabilities,
                providers=(
                    schema.ProvidersCapabilities() if self._model_resolver is not None else None
                ),
                session_capabilities=session_capabilities,
            ),
            agent_info=schema.Implementation(name=self._name, version=self._version),
            auth_methods=auth_methods,
            field_meta={
                "hrns/session/state": True,
                "hrns/session/activity": self._listable_store is not None,
                "hrns/providers/manage": self._provider_editor is not None,
            },
        )

    async def list_sessions(
        self,
        cwd: str | None = None,
        cursor: str | None = None,
        archived: Literal["exclude", "include", "only"] | str | None = None,
        **kwargs: object,
    ) -> schema.ListSessionsResponse:
        """Return one page of stored sessions and the next page's cursor."""
        store = self._listable_store
        if store is None:
            raise acp.RequestError.method_not_found("session/list")
        try:
            with _store_errors():
                summaries, next_cursor = await store.list_sessions(
                    principal=self._principal, cwd=cwd, cursor=cursor
                )
        except ValueError as exc:
            raise acp.RequestError.invalid_params({"cursor": cursor, "reason": str(exc)}) from exc
        return schema.ListSessionsResponse(
            sessions=[self._session_info(summary) for summary in summaries],
            next_cursor=next_cursor,
        )

    def _session_info(self, summary: SessionSummary) -> schema.SessionInfo:
        session = self._registration._sessions.get(summary.session_id)
        runtime = session._runtime if session is not None else None
        owner = runtime._conn if runtime is not None else None
        return schema.SessionInfo(
            session_id=summary.session_id,
            cwd=summary.cwd,
            title=(runtime._title if runtime is not None else None) or summary.title,
            updated_at=summary.updated_at.isoformat() if summary.updated_at is not None else None,
            field_meta={
                "hrns/session/activity": {
                    "status": session.execution_status() if session is not None else "idle",
                    "attachedElsewhere": owner is not None and owner is not self._conn,
                }
            },
        )

    async def set_session_title(
        self, session_id: str, title: str, **kwargs: object
    ) -> schema.SetSessionTitleResponse:
        """Persist a client-chosen title for a loaded or stored session."""
        normalized = normalize_title(title)
        if normalized is None:
            raise acp.RequestError(-32602, "Title must not be empty.")
        async with self._registration._lock:
            with _store_errors():
                stored = await self._session_store.load(
                    session_id, principal=self._principal, operation="session/set_title"
                )
            if stored is None:
                raise acp.RequestError.resource_not_found(session_id)
            session = self._registration._sessions.get(session_id)
            with _store_errors():
                if session is not None and not session._closed:
                    await session._runtime.set_title(normalized)
                else:
                    await self._session_store.save(session_id, replace(stored, title=normalized))
        return schema.SetSessionTitleResponse(title=normalized)

    async def set_session_mode(
        self, session_id: str, mode_id: str, **kwargs: object
    ) -> schema.SetSessionModeResponse | None:
        """Modes are not implemented by this adapter."""
        raise acp.RequestError.method_not_found("session/set_mode")

    async def set_config_option(
        self, config_id: str, session_id: str, value: str | bool, **kwargs: object
    ) -> schema.SetSessionConfigOptionResponse | None:
        session = await self._session(session_id, "session/set_config_option")
        is_model = config_id == _MODEL_CONFIG_ID
        automatic = self._provider_editor is not None and kwargs.get("hrns/model/automatic") is True
        remember_model = self._remember_model if is_model and not automatic else None
        async with self._provider_management_lock if is_model else nullcontext():
            with _store_errors():
                return await session._runtime.set_config_option(
                    config_id=config_id,
                    session_id=session_id,
                    value=value,
                    remember_model=remember_model,
                )

    async def fork_session(
        self,
        session_id: str,
        cwd: str,
        cursor_id: str | None = None,
        additional_directories: list[str] | None = None,
        mcp_servers: McpServers = None,
        system_prompt: schema.SystemPrompt | None = None,
        config_options: list[
            schema.InitialSessionConfigOption1 | schema.InitialSessionConfigOption2
        ]
        | None = None,
        **kwargs: object,
    ) -> schema.ForkSessionResponse:
        if cursor_id is not None:
            raise acp.RequestError.invalid_params({"reason": "cursor_id is not supported"})
        try:
            with _store_errors():
                session = await self._registration.fork_session(
                    session_id, cwd=cwd, principal=self._principal
                )
        except KeyError as exc:
            raise acp.RequestError.invalid_params({"session_id": session_id}) from exc
        except ValueError as exc:
            raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
        runtime = session._runtime
        try:
            response_options = runtime._config_options(runtime.state)
            meta = await runtime._session_meta()
            await self._attach(session, mcp_servers, replay=False)
            return schema.ForkSessionResponse(
                session_id=session.session_id,
                config_options=response_options,
                field_meta={**meta, "hrns/session/state": session.status()},
            )
        except BaseException:
            await session.close()
            store = self._deletable_store
            if store is not None:
                try:
                    await store.delete(session.session_id, principal=self._principal)
                except Exception:
                    pass
            raise

    async def resume_session(
        self,
        session_id: str,
        cwd: str,
        additional_directories: list[str] | None = None,
        mcp_servers: McpServers = None,
        system_prompt: schema.SystemPrompt | None = None,
        config_options: list[
            schema.InitialSessionConfigOption1 | schema.InitialSessionConfigOption2
        ]
        | None = None,
        **kwargs: object,
    ) -> schema.ResumeSessionResponse:
        """Resuming is not implemented by this adapter; use ``session/load``."""
        raise acp.RequestError.method_not_found("session/resume")

    async def archive_session(
        self, session_id: str, **kwargs: object
    ) -> schema.ArchiveSessionResponse:
        raise acp.RequestError.method_not_found("session/archive")

    async def unarchive_session(
        self, session_id: str, **kwargs: object
    ) -> schema.UnarchiveSessionResponse:
        raise acp.RequestError.method_not_found("session/unarchive")

    async def session_status(
        self, session_id: str, **kwargs: object
    ) -> schema.SessionStatusResponse:
        raise acp.RequestError.method_not_found("session/status")

    async def session_options(
        self,
        cwd: str,
        additional_directories: list[str] | None = None,
        session_id: str | None = None,
        **kwargs: object,
    ) -> schema.SessionOptionsResponse:
        raise acp.RequestError.method_not_found("session/options")

    async def auth_status(self, **kwargs: object) -> schema.AuthStatusResponse:
        raise acp.RequestError.method_not_found("auth/status")

    def _current_request_id(self) -> int | str:
        """Look up the active JSON-RPC request id for the running handler task, if available."""
        task = asyncio.current_task()
        conn = getattr(self._conn, "_conn", None)
        if conn is None and self._conn is not None:
            inner = getattr(self._conn, "_connection", None)
            conn = getattr(inner, "_conn", None) if inner is not None else None
        incoming = getattr(conn, "_incoming", None)
        if task is not None and isinstance(incoming, dict):
            for req_id, req_task in incoming.items():
                if (
                    req_task is task
                    and isinstance(req_id, (int, str))
                    and not isinstance(req_id, bool)
                ):
                    return req_id
        return "authenticate"

    async def authenticate(
        self, method_id: str, **kwargs: object
    ) -> schema.AuthenticateResponse | None:
        """Authenticate a configured provider via ACP auth-methods and elicitation."""
        handler = self._authenticate_handler
        if handler is None:
            return schema.AuthenticateResponse()
        conn = self._conn
        if conn is None:
            raise acp.RequestError.internal_error({"reason": "ACP connection has not initialized"})
        async with self._auth_lock:
            before = self._options_snapshot()
            await handler(
                method_id,
                conn,
                self._client_capabilities,
                self._current_request_id(),
            )
            await self._push_option_changes(before)
        return schema.AuthenticateResponse()

    async def logout(self, **kwargs: object) -> schema.LogoutResponse:
        """No authentication is configured, so there is nothing to log out of."""
        return schema.LogoutResponse()

    async def list_providers(self, **kwargs: object) -> schema.ListProvidersResponse:
        """Report the providers a client may route and their current non-secret routing."""
        resolver = self._model_resolver
        if resolver is None:
            raise acp.RequestError.method_not_found("providers/list")
        return schema.ListProvidersResponse(
            providers=[
                schema.ProviderInfo(
                    provider_id=provider.provider_id,
                    supported=list(provider.supported),
                    required=provider.required,
                    current=(
                        schema.ProviderCurrentConfig(
                            api_type=provider.current.api_type,
                            base_url=provider.current.base_url,
                        )
                        if provider.current is not None
                        else None
                    ),
                )
                for provider in resolver.list_providers()
            ]
        )

    async def set_provider(
        self,
        provider_id: str,
        api_type: Literal["anthropic", "openai", "azure", "vertex", "bedrock"] | str,
        base_url: str,
        headers: dict[str, str] | None = None,
        **kwargs: object,
    ) -> schema.SetProviderResponse:
        """Replace one provider's routing with the client's own endpoint."""
        resolver = self._model_resolver
        if resolver is None:
            raise acp.RequestError.method_not_found("providers/set")
        before = self._options_snapshot()
        try:
            resolver.set_provider(provider_id, api_type, base_url, headers or {})
        except ValueError as exc:
            raise acp.RequestError.invalid_params(
                {"provider_id": provider_id, "reason": str(exc)}
            ) from exc
        await self._push_option_changes(before)
        return schema.SetProviderResponse()

    async def disable_provider(
        self, provider_id: str, **kwargs: object
    ) -> schema.DisableProviderResponse:
        """Stop routing through one provider, unless the resolver marks it required."""
        resolver = self._model_resolver
        if resolver is None:
            raise acp.RequestError.method_not_found("providers/disable")
        before = self._options_snapshot()
        try:
            resolver.disable_provider(provider_id)
        except ValueError as exc:
            raise acp.RequestError.invalid_params(
                {"provider_id": provider_id, "reason": str(exc)}
            ) from exc
        await self._push_option_changes(before)
        return schema.DisableProviderResponse()

    async def notify_mcp(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        **kwargs: object,
    ) -> None:
        return None

    async def ext_method(self, method: str, params: dict[str, object]) -> dict[str, object]:
        """Dispatch Harness session and provider extension requests."""
        if method == "hrns/session/flush":
            async with self._prompt_admission:
                return {}
        editor = self._provider_editor
        if editor is None or method not in {
            "hrns/providers/list",
            "hrns/providers/save",
            "hrns/providers/remove",
        }:
            raise acp.RequestError.method_not_found(method)
        async with self._provider_management_lock:
            editing = method in {"hrns/providers/save", "hrns/providers/remove"}
            before = self._options_snapshot() if editing else {}
            try:
                result = await editor(method, params)
            except ValueError as exc:
                raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
            except OSError as exc:
                raise acp.RequestError.internal_error(
                    {"reason": "The local provider operation failed"}
                ) from exc
            if editing:
                await self._push_option_changes(before)
            return result

    async def ext_notification(self, method: str, params: dict[str, object]) -> None:
        """This adapter exposes no extension notifications."""
        return None
