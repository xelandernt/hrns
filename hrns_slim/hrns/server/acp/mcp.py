"""MCP servers an ACP client declared, exposed as Pydantic AI toolsets.

Both standard ACP declarations (stdio/HTTP/SSE) and client-provided
MCP-over-ACP servers become ordinary ``MCPToolset`` instances. The adapter only
passes the session's declarations and, for ``type: "acp"``, the connection's
caller and channel.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, replace
from hashlib import sha256
from uuid import uuid4

from acp.schema import AcpMcpServer, HttpMcpServer, McpServerStdio, SseMcpServer
from pydantic_ai.tools import RunContext
from pydantic_ai.toolsets import AbstractToolset, ToolsetTool
from pydantic_ai.toolsets.wrapper import WrapperToolset

from ..code_mode import MCP_SERVER_METADATA
from .session import AcpSession

__all__ = ["acp_mcp_toolsets"]

_ORIGINAL_TOOL_NAME = "hrns_mcp_tool_name"
_MAX_TOOL_NAME_LENGTH = 64


@dataclass
class _NamespacedMcpTools(WrapperToolset[object]):
    server_name: str
    prefix: str

    async def get_tools(self, ctx: RunContext[object]) -> dict[str, ToolsetTool[object]]:
        tools: dict[str, ToolsetTool[object]] = {}
        for original_name, tool in (await super().get_tools(ctx)).items():
            safe_name = re.sub(r"[^a-zA-Z0-9_]", "_", original_name)
            name = self.prefix + safe_name
            if safe_name != original_name or len(name) > _MAX_TOOL_NAME_LENGTH:
                suffix = "_" + sha256(original_name.encode()).hexdigest()[:12]
                name = name[: _MAX_TOOL_NAME_LENGTH - len(suffix)] + suffix
            definition = replace(
                tool.tool_def,
                name=name,
                metadata={
                    **(tool.tool_def.metadata or {}),
                    MCP_SERVER_METADATA: self.server_name,
                    _ORIGINAL_TOOL_NAME: original_name,
                },
            )
            tools[name] = replace(tool, toolset=self, tool_def=definition)
        return tools

    async def call_tool(
        self,
        name: str,
        tool_args: dict[str, object],
        ctx: RunContext[object],
        tool: ToolsetTool[object],
    ) -> object:
        original_name = (tool.tool_def.metadata or {}).get(_ORIGINAL_TOOL_NAME)
        if not isinstance(original_name, str):
            raise RuntimeError(f"Missing original MCP tool name for {name!r}")
        original_tool = replace(tool, tool_def=replace(tool.tool_def, name=original_name))
        return await super().call_tool(
            original_name, tool_args, replace(ctx, tool_name=original_name), original_tool
        )


def acp_mcp_toolsets(session: AcpSession) -> tuple[AbstractToolset[object], ...]:
    """Build one ``MCPToolset`` per server the client declared for this session."""
    if not session.mcp_servers:
        return ()

    from fastmcp.client.transports import SSETransport, StreamableHttpTransport
    from pydantic_ai.mcp import MCPToolset

    from hrns.shared.acp_mcp import AcpMcpClientTransport
    from hrns.shared.config.mcp import McpServerSettings, build_transport

    toolsets: list[AbstractToolset[object]] = []
    for server in session.mcp_servers:
        if isinstance(server, AcpMcpServer):
            if session.mcp_caller is None or session.mcp_channel is None:
                raise ValueError(
                    "the ACP session has no MCP caller/channel for a client-provided server"
                )
            transport = AcpMcpClientTransport(
                session.mcp_caller,
                session.mcp_channel,
                server.server_id,
                name=server.name,
            )
        elif isinstance(server, McpServerStdio):
            settings = McpServerSettings(
                command=server.command,
                args=list(server.args),
                env={item.name: item.value for item in server.env or []},
                cwd=session.cwd,
                oauth=False,
            )
            transport = build_transport(settings)
        elif isinstance(server, HttpMcpServer):
            transport = StreamableHttpTransport(
                url=server.url,
                headers={item.name: item.value for item in server.headers or []},
            )
        elif isinstance(server, SseMcpServer):
            transport = SSETransport(
                url=server.url,
                headers={item.name: item.value for item in server.headers or []},
            )
        else:
            continue
        # A tunneled server ID belongs only to its ACP attachment. A new
        # connection can reuse the same declaration for a different server.
        server_key = (
            uuid4().hex[:12]
            if isinstance(server, AcpMcpServer)
            else sha256(server.model_dump_json().encode()).hexdigest()[:12]
        )
        label = re.sub(r"[^a-zA-Z0-9_]", "_", server.name)[:16]
        toolsets.append(
            _NamespacedMcpTools(
                MCPToolset(transport, id=server.name),
                server_name=server.name,
                prefix=f"mcp_{label}_{server_key}_",
            )
        )
    return tuple(toolsets)
