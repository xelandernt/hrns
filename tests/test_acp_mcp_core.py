"""Error codes of the MCP-over-ACP binding."""

import asyncio

import pytest
from acp.exceptions import RequestError
from pydantic import JsonValue

from hrns.shared.acp_mcp.core import (
    MCP_META_CLIENT_CAPABILITIES,
    MCP_META_PROTOCOL_VERSION,
    MCP_PROTOCOL_VERSION,
    JsonObject,
    McpOperationContext,
    McpOutcome,
    McpOverAcpCaller,
    McpOverAcpProvider,
    McpResultOutcome,
    McpServerOptions,
)


class FakeChannel:
    def __init__(self, response: JsonValue = None) -> None:
        self.key = object()
        self.response = response
        self.notifications: list[tuple[str, JsonObject]] = []

    async def send_request(self, method: str, params: JsonObject) -> JsonValue:
        return self.response

    async def send_notification(self, method: str, params: JsonObject) -> None:
        self.notifications.append((method, params))


def request_params(server_id: str, request_id: str) -> JsonObject:
    return {
        "serverId": server_id,
        "requestId": request_id,
        "method": "ping",
        "params": {
            "_meta": {
                MCP_META_PROTOCOL_VERSION: MCP_PROTOCOL_VERSION,
                MCP_META_CLIENT_CAPABILITIES: {},
            }
        },
    }


async def test_unknown_server_returns_resource_not_found() -> None:
    provider = McpOverAcpProvider()

    with pytest.raises(RequestError) as error:
        await provider.handle_request(FakeChannel(), request_params("missing", "req-1"))

    assert error.value.code == -32002


async def test_active_request_limit_returns_overloaded() -> None:
    provider = McpOverAcpProvider()
    channel = FakeChannel()
    started = asyncio.Event()
    release = asyncio.Event()

    async def handler(_context: McpOperationContext) -> McpOutcome | JsonObject:
        started.set()
        await release.wait()
        return McpResultOutcome(result={"ok": True})

    registration = provider.register_server(
        channel,
        McpServerOptions(name="busy", handler=handler, max_active_requests=1),
    )
    first = asyncio.create_task(
        provider.handle_request(channel, request_params(registration.server_id, "req-1"))
    )
    try:
        await asyncio.wait_for(started.wait(), 1)
        with pytest.raises(RequestError) as error:
            await provider.handle_request(channel, request_params(registration.server_id, "req-2"))
        assert error.value.code == -32004
    finally:
        release.set()
        await first


async def test_handler_failure_returns_internal_error() -> None:
    provider = McpOverAcpProvider()
    channel = FakeChannel()

    async def handler(_context: McpOperationContext) -> McpOutcome | JsonObject:
        raise RuntimeError("boom")

    registration = provider.register_server(
        channel, McpServerOptions(name="failing", handler=handler)
    )

    with pytest.raises(RequestError) as error:
        await provider.handle_request(channel, request_params(registration.server_id, "req-1"))

    assert error.value.code == -32603
    assert error.value.data == {"details": "boom"}


async def test_invalid_handler_outcome_returns_internal_error() -> None:
    provider = McpOverAcpProvider()
    channel = FakeChannel()

    async def handler(_context: McpOperationContext) -> McpOutcome | JsonObject:
        return {"unexpected": True}

    registration = provider.register_server(
        channel, McpServerOptions(name="invalid", handler=handler)
    )

    with pytest.raises(RequestError) as error:
        await provider.handle_request(channel, request_params(registration.server_id, "req-1"))

    assert error.value.code == -32603
    assert error.value.data is None


async def test_caller_invalid_response_carrier_returns_internal_error() -> None:
    caller = McpOverAcpCaller()

    with pytest.raises(RequestError) as error:
        await caller.request(FakeChannel(response={"unexpected": True}), "server", "ping")

    assert error.value.code == -32603
