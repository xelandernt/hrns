"""ACP v1 MCP transport declarations exercised through actual tool calls."""

import asyncio
import socket
import sys
from pathlib import Path

import uvicorn

from .peer import TIMEOUT, Message, as_object
from .v1 import V1Case, message_text


class McpTests(V1Case):
    async def mcp_capabilities(self) -> Message:
        result = await self.initialize()
        return as_object(as_object(result["agentCapabilities"])["mcpCapabilities"])

    async def check_mcp_server(self, declaration: Message) -> None:
        session_id = await self.new_session(mcpServers=[declaration])
        await self.peer.call(
            "session/set_config_option", sessionId=session_id, configId="permissions", value="all"
        )
        result = await self.prompt(session_id, "Run MCP tool")
        self.assertEqual(result["stopReason"], "end_turn")
        updates = self.peer.updates(session_id)
        self.assertIn("MCP received: wire value", message_text(updates, "agent_message_chunk"))

    async def test_stdio_mcp_server_can_be_used(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-setup#stdio-transport
        await self.initialize()
        await self.check_mcp_server(
            {
                "name": "echo-server",
                "command": sys.executable,
                "args": [str(Path(__file__).with_name("mcp_server.py").resolve())],
                "env": [],
            }
        )

    async def check_network_mcp(self, transport: str) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-setup#checking-transport-support
        self.assertIs((await self.mcp_capabilities())[transport], True)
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
                            self.fail("MCP HTTP fixture stopped before startup")
                        await asyncio.sleep(0.01)
                path = "mcp" if transport == "http" else "sse"
                await self.check_mcp_server(
                    {
                        "name": "echo-server",
                        "type": transport,
                        "url": f"http://127.0.0.1:{port}/{path}",
                        "headers": [],
                    }
                )
            finally:
                http_server.should_exit = True
                await asyncio.wait_for(task, TIMEOUT)

    async def test_advertised_http_mcp_server_can_be_used(self) -> None:
        await self.check_network_mcp("http")

    async def test_advertised_sse_mcp_server_can_be_used(self) -> None:
        await self.check_network_mcp("sse")

    async def test_advertised_mcp_over_acp_routes_stateless_requests(self) -> None:
        # https://agentclientprotocol.com/rfds/mcp-over-acp#requests-and-results
        self.assertIs((await self.mcp_capabilities())["acp"], True)
        session_id = await self.new_session(
            mcpServers=[{"name": "echo-server", "type": "acp", "serverId": "fixture/echo"}]
        )
        await self.peer.call(
            "session/set_config_option", sessionId=session_id, configId="permissions", value="all"
        )
        request = await self.peer.request(
            "session/prompt",
            sessionId=session_id,
            prompt=[{"type": "text", "text": "Run MCP tool"}],
        )
        inner_ids: list[str] = []
        methods = []
        async with asyncio.timeout(TIMEOUT):
            while request not in self.peer.responses:
                message = await self.peer.receive()
                if message.get("method") != "mcp/message":
                    continue
                params = as_object(message["params"])
                self.assertEqual(params["serverId"], "fixture/echo")
                inner_id = params["requestId"]
                assert isinstance(inner_id, str) and inner_id, params
                inner_ids.append(inner_id)
                method = params["method"]
                meta = as_object(as_object(params["params"])["_meta"])
                self.assertEqual(meta["io.modelcontextprotocol/protocolVersion"], "2026-07-28")
                self.assertIsInstance(meta["io.modelcontextprotocol/clientCapabilities"], dict)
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
                    self.assertEqual(method, "tools/call")
                    payload = as_object(params["params"])
                    self.assertEqual(payload["name"], "echo")
                    self.assertEqual(payload["arguments"], {"text": "wire value"})
                    result = {
                        "resultType": "complete",
                        "content": [
                            {"type": "text", "text": "MCP received: wire value"},
                        ],
                    }
                await self.peer.send(id=message["id"], result={"result": result})
        self.assertIn("tools/list", methods)
        self.assertEqual(methods.count("tools/call"), 1)
        self.assertEqual(
            as_object(self.peer.responses[request]["result"])["stopReason"], "end_turn"
        )
        self.assertIn(
            "MCP received: wire value",
            message_text(self.peer.updates(session_id), "agent_message_chunk"),
        )

        # https://agentclientprotocol.com/rfds/mcp-over-acp#fields-and-metadata
        self.assertEqual(len(inner_ids), len(set(inner_ids)), list(zip(methods, inner_ids)))
