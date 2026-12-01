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
    server = AcpServer[PrincipalT]()
    registration = server.add_agent(
        "agent",
        factory=factory,
        session_store=session_store,
        model_resolver=model_resolver,
        session_config=session_config,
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
