"""ACP stdio transport for the same registered session runtime as network hosting."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Coroutine, Sequence

from acp import schema
from acp.interfaces import Client
from pydantic_ai.agent import AbstractAgent

from hrns.shared.config import PermissionMode

from .._types import PrincipalT
from ..models import ModelResolver
from .host import AcpServer, RegisteredAgent
from .negotiation import AcpProtocolRouter
from .permission import PermissionPolicy
from .session import AttachmentConfigFunc, SessionConfigFunc, SessionContext
from .store import SessionStore
from .v2_bridge import bridge_factory


def run_acp_stdio(
    factory: Callable[
        [SessionContext],
        AbstractAgent[None, object] | Awaitable[AbstractAgent[None, object]],
    ],
    *,
    principal: PrincipalT | None = None,
    session_store: SessionStore[PrincipalT] | None = None,
    model_resolver: ModelResolver | None = None,
    session_config: SessionConfigFunc[None] | None = None,
    cwd_validator: Callable[[str], None | Awaitable[None]] | None = None,
    attachment_config: AttachmentConfigFunc[None] | None = None,
    permission_policy: PermissionPolicy | None = None,
    permission_modes: Sequence[PermissionMode] | None = None,
    mcp_capabilities: schema.McpCapabilities | None = None,
    _provider_editor: Callable[[str, dict[str, object]], Awaitable[dict[str, object]]]
    | None = None,
    _auth_methods: Callable[[bool], Sequence[schema.AuthMethodAgent | schema.TerminalAuthMethod]]
    | None = None,
    _authenticate: Callable[
        [str, Client, schema.ClientCapabilities | None, int | str], Awaitable[None]
    ]
    | None = None,
    _remember_model: Callable[[str], Awaitable[None]] | None = None,
    _on_start: Callable[
        [RegisteredAgent[PrincipalT, None, object]], Coroutine[object, object, None]
    ]
    | None = None,
) -> None:
    """Serve an agent over ACP stdio using the same session runtime as ``AcpServer``.

    Blocks until the ACP stdio connection closes. Accepts the same per-session factory,
    store, model resolver, config hooks, and permission options as ``AcpServer.add_agent``.

    Args:
        factory: Sync or async callable taking ``SessionContext`` and returning an agent.
        principal: Optional host-supplied principal forwarded to ``session_store``.
        session_store: Persistence backend for sessions. Defaults to ``InMemorySessionStore``.
        model_resolver: Optional ``ModelResolver``.
        session_config: Per-session configuration hook returning ``AcpSessionConfig``.
        cwd_validator: Side-effect-free validator for custom workspace paths. Raises
            ``ValueError`` to reject a path and requires a custom workspace in ``session_config``.
        attachment_config: Per-attachment hook returning ``AcpAttachmentConfig``.
        permission_policy: Scope key factory for remembered approval decisions.
        permission_modes: Allowed ``permissions`` session config option values.
        mcp_capabilities: Advertised client MCP transports (requires ``attachment_config``).
    """
    server = AcpServer[PrincipalT]()
    registration = server.add_agent(
        "agent",
        factory=factory,
        session_store=session_store,
        model_resolver=model_resolver,
        session_config=session_config,
        cwd_validator=cwd_validator,
        attachment_config=attachment_config,
        permission_policy=permission_policy,
        permission_modes=permission_modes,
        mcp_capabilities=mcp_capabilities,
    )

    async def serve() -> None:
        async with server:
            adapter = registration.connection(principal=principal)
            adapter._provider_editor = _provider_editor
            adapter._auth_methods_provider = _auth_methods
            adapter._authenticate_handler = _authenticate
            adapter._remember_model = _remember_model
            startup_task = asyncio.create_task(_on_start(registration)) if _on_start else None
            router = AcpProtocolRouter(adapter, bridge_factory(adapter))
            try:
                await router.run()
            finally:
                if startup_task is not None:
                    startup_task.cancel()
                    await asyncio.gather(startup_task, return_exceptions=True)
                adapter.detach()

    asyncio.run(serve())
