"""ACP v1 MCP transport declarations exercised through actual tool calls."""

import asyncio
import socket
import sys
from pathlib import Path

import pytest
import uvicorn

from .peer import TIMEOUT, Message, as_object
from .v1 import V1Client, message_text


async def mcp_capabilities(acp: V1Client) -> Message:
    result = await acp.initialize()
    return as_object(as_object(result["agentCapabilities"])["mcpCapabilities"])


async def check_mcp_server(acp: V1Client, declaration: Message) -> None:
    session_id = await acp.new_session(mcpServers=[declaration])
    await acp.peer.call(
        "session/set_config_option", sessionId=session_id, configId="permissions", value="all"
    )
    result = await acp.prompt(session_id, "Run MCP tool")
    assert result["stopReason"] == "end_turn"
    updates = acp.peer.updates(session_id)
    assert "MCP received: wire value" in message_text(updates, "agent_message_chunk")


async def test_stdio_mcp_server_can_be_used(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-setup#stdio-transport
    await acp.initialize()
    await check_mcp_server(
        acp,
        {
            "name": "echo-server",
            "command": sys.executable,
            "args": [str(Path(__file__).with_name("mcp_server.py").resolve())],
            "env": [],
        },
    )


async def check_network_mcp(acp: V1Client, transport: str) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-setup#checking-transport-support
    assert (await mcp_capabilities(acp))[transport] is True
    from .mcp_server import server

    app = server.streamable_http_app() if transport == "http" else server.sse_app()
    http_server = uvicorn.Server(uvicorn.Config(app, log_level="warning"))
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        task = asyncio.create_task(http_server.serve(sockets=[listener]))
        try:
            async with asyncio.timeout(TIMEOUT):
                while not http_server.started:
                    if task.done():
                        await task
                        pytest.fail("MCP HTTP fixture stopped before startup")
                    await asyncio.sleep(0.01)
            path = "mcp" if transport == "http" else "sse"
            await check_mcp_server(
                acp,
                {
                    "name": "echo-server",
                    "type": transport,
                    "url": f"http://127.0.0.1:{port}/{path}",
                    "headers": [],
                },
            )
        finally:
            http_server.should_exit = True
            await asyncio.wait_for(task, TIMEOUT)


async def test_advertised_http_mcp_server_can_be_used(acp: V1Client) -> None:
    await check_network_mcp(acp, "http")


async def test_advertised_sse_mcp_server_can_be_used(acp: V1Client) -> None:
    await check_network_mcp(acp, "sse")


async def test_advertised_mcp_over_acp_routes_stateless_requests(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/mcp-over-acp#requests-and-results
    assert (await mcp_capabilities(acp))["acp"] is True
    session_id = await acp.new_session(
        mcpServers=[{"name": "echo-server", "type": "acp", "serverId": "fixture/echo"}]
    )
    await acp.peer.call(
        "session/set_config_option", sessionId=session_id, configId="permissions", value="all"
    )
    request = await acp.peer.request(
        "session/prompt",
        sessionId=session_id,
        prompt=[{"type": "text", "text": "Run MCP tool"}],
    )
    inner_ids: list[str] = []
    methods = []
    async with asyncio.timeout(TIMEOUT):
        while request not in acp.peer.responses:
            message = await acp.peer.receive()
            if message.get("method") != "mcp/message":
                continue
            params = as_object(message["params"])
            assert params["serverId"] == "fixture/echo"
            inner_id = params["requestId"]
            assert isinstance(inner_id, str) and inner_id, params
            inner_ids.append(inner_id)
            method = params["method"]
            meta = as_object(as_object(params["params"])["_meta"])
            assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
            assert isinstance(meta["io.modelcontextprotocol/clientCapabilities"], dict)
            methods.append(method)
            if method == "server/discover":
                result = {
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                    "resultType": "complete",
                    "ttlMs": 0,
                    "cacheScope": "private",
                }
            elif method == "tools/list":
                result = {
                    "resultType": "complete",
                    "ttlMs": 0,
                    "cacheScope": "private",
                    "tools": [
                        {
                            "name": "echo",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "text": {"type": "string"},
                                },
                                "required": ["text"],
                            },
                        }
                    ],
                }
            else:
                assert method == "tools/call"
                payload = as_object(params["params"])
                assert payload["name"] == "echo"
                assert payload["arguments"] == {"text": "wire value"}
                result = {
                    "resultType": "complete",
                    "content": [
                        {"type": "text", "text": "MCP received: wire value"},
                    ],
                }
            await acp.peer.send(id=message["id"], result={"result": result})
    assert "tools/list" in methods
    assert methods.count("tools/call") == 1
    assert as_object(acp.peer.responses[request]["result"])["stopReason"] == "end_turn"
    assert "MCP received: wire value" in message_text(
        acp.peer.updates(session_id), "agent_message_chunk"
    )

    # https://agentclientprotocol.com/rfds/mcp-over-acp#fields-and-metadata
    assert len(inner_ids) == len(set(inner_ids)), list(zip(methods, inner_ids))
