"""Select ACP v1 or v2 for a connection and keep v1's unstable methods enabled.

The SDK's ``AgentProtocolRouter`` selects a version per connection, but it attaches the
v1 side without ``use_unstable_protocol``, which turns every unstable v1 method into
``method_not_found``: providers, session titles, fork, archive and compaction all
disappear. hrns serves those to its own and to external v1 clients, so this module
performs the same selection over the public connection classes instead of the router.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable

from acp import schema as v1
from acp.agent.connection import AgentSideConnection as V1AgentConnection
from acp.connection import Connection, JsonValue, MethodHandler, StreamObserver
from acp.exceptions import RequestError
from acp.experimental import v2
from acp.experimental.v2 import AgentSideConnection as V2AgentConnection
from acp.interfaces import Agent as V1Agent
from acp.meta import PROTOCOL_VERSION as V1_PROTOCOL_VERSION
from acp.router import MessageRouter
from acp.stdio import stdio_streams
from pydantic import ValidationError

from .adapter import PydanticAIACPAgent

__all__ = ["AcpProtocolRouter", "STDIO_BUFFER_LIMIT"]

#: Default read buffer for a stdio ACP connection, matching the SDK's router.
STDIO_BUFFER_LIMIT = 50 * 1024 * 1024

_INITIALIZE = "initialize"


def _protocol_version(params: object) -> int:
    version = params.get("protocolVersion") if isinstance(params, dict) else None
    if isinstance(version, bool) or not isinstance(version, int) or not 0 <= version <= 0xFFFF:
        raise RequestError.invalid_params(
            {"details": "initialize.protocolVersion must be an integer from 0 to 65535"}
        )
    return version


def _normalized_initialize(params: object, version: int) -> dict[str, object]:
    """Initialize params that adopt ``version`` as the negotiated protocol.

    A client that asks for v2 with v1-shaped params gets a plain "invalid params"
    answer instead of the schema's own wording.
    """
    schema = v2.schema.InitializeRequest if version == v2.PROTOCOL_VERSION else v1.InitializeRequest
    try:
        request = schema.model_validate(params)
    except ValidationError as exc:
        raise RequestError.invalid_params(
            {
                "reason": f"initialize params do not match ACP v{version}: {exc.error_count()} problems"
            }
        ) from exc
    request.protocol_version = version
    return request.model_dump(mode="json", by_alias=True, exclude_none=True, exclude_unset=True)


class _VersionSelection:
    """Send the first request to one protocol version and reuse its handler after."""

    def __init__(
        self,
        agent: V1Agent,
        v2_factory: Callable[[V2AgentConnection], object],
    ) -> None:
        self._agent = agent
        self._v2_factory = v2_factory
        self._connection: Connection | None = None
        self._handler: MethodHandler | None = None
        self._lock = asyncio.Lock()

    def bind(self, connection: Connection) -> None:
        self._connection = connection

    async def __call__(
        self, method: str, params: JsonValue | None, is_notification: bool
    ) -> JsonValue | None:
        async with self._lock:
            if self._handler is None:
                return await self._select(method, params, is_notification)
            handler = self._handler
        return await handler(method, params, is_notification)

    async def _select(
        self, method: str, params: JsonValue | None, is_notification: bool
    ) -> JsonValue | None:
        connection = self._connection
        if connection is None:
            raise RuntimeError("ACP protocol selection is not bound to a connection")
        if is_notification or method != _INITIALIZE:
            raise RequestError.invalid_request(
                {"details": "the first ACP request must be initialize"}
            )
        version = _protocol_version(params)
        if version >= v2.PROTOCOL_VERSION:
            _, handler = V2AgentConnection.attach(self._v2_factory, connection)
        elif version >= V1_PROTOCOL_VERSION:
            client, handler = V1AgentConnection.attach(
                self._agent, connection, use_unstable_protocol=True
            )
            if isinstance(self._agent, PydanticAIACPAgent):
                if not isinstance(handler, MessageRouter):
                    raise TypeError("the ACP SDK did not return a v1 MessageRouter")
                self._agent.bind_v1_mcp(client, handler)
        else:
            raise RequestError.invalid_request(
                {"details": f"unsupported ACP protocol version {version}"}
            )
        self._handler = handler
        return await handler(method, _normalized_initialize(params, version), False)


class AcpProtocolRouter:
    """Serve one agent over ACP v1 and v2, selecting per connection at initialize."""

    def __init__(
        self,
        agent: V1Agent,
        v2_factory: Callable[[V2AgentConnection], object],
    ) -> None:
        self._agent = agent
        self._v2_factory = v2_factory

    def connect(
        self,
        input_stream: asyncio.StreamWriter,
        output_stream: asyncio.StreamReader,
        *,
        listening: bool = True,
        observers: list[StreamObserver] | None = None,
        receive_timeout: float | None = None,
    ) -> Connection:
        """Attach the router to one transport.

        ``input_stream`` is the writer this side sends on and ``output_stream`` the
        reader it receives from, matching the SDK's ``Connection`` argument order.
        """
        selection = _VersionSelection(self._agent, self._v2_factory)
        connection = Connection(
            selection,
            input_stream,
            output_stream,
            listening=listening,
            observers=observers,
            receive_timeout=receive_timeout,
        )
        selection.bind(connection)
        return connection

    async def run(
        self,
        input_stream: asyncio.StreamWriter | None = None,
        output_stream: asyncio.StreamReader | None = None,
        *,
        limit: int = STDIO_BUFFER_LIMIT,
        observers: list[StreamObserver] | None = None,
        receive_timeout: float | None = None,
    ) -> None:
        if input_stream is None or output_stream is None:
            output_stream, input_stream = await stdio_streams(limit=limit)
        connection = self.connect(
            input_stream,
            output_stream,
            listening=False,
            observers=observers,
            receive_timeout=receive_timeout,
        )
        try:
            await connection.main_loop()
        finally:
            await asyncio.shield(connection.close())
