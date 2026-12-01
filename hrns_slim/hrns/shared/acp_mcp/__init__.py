"""Stateless MCP-over-ACP binding for MCP 2026-07-28."""

from __future__ import annotations

from typing import TYPE_CHECKING

from .core import (
    MCP_MESSAGE_METHOD,
    MCP_META_CLIENT_CAPABILITIES,
    MCP_META_CLIENT_INFO,
    MCP_META_PROTOCOL_VERSION,
    MCP_PROTOCOL_VERSION,
    AcpChannel,
    McpBindingErrorCode,
    McpCallerOptions,
    McpError,
    McpErrorOutcome,
    McpNotification,
    McpOperationContext,
    McpOutcome,
    McpOverAcpCaller,
    McpOverAcpProvider,
    McpProtocolError,
    McpRequestHandler,
    McpRequestOptions,
    McpResultOutcome,
    McpServerOptions,
    McpServerRegistration,
    outcome_to_wire,
    parse_mcp_outcome,
    with_mcp_request_meta,
)
from .router import SdkAcpChannel, mcp_envelope, outcome_to_sdk

if TYPE_CHECKING:
    from .server import McpServerAdapter, from_mcp_server
    from .transport import AcpMcpClientTransport

__all__ = [
    "MCP_MESSAGE_METHOD",
    "MCP_META_CLIENT_CAPABILITIES",
    "MCP_META_CLIENT_INFO",
    "MCP_META_PROTOCOL_VERSION",
    "MCP_PROTOCOL_VERSION",
    "AcpChannel",
    "AcpMcpClientTransport",
    "McpBindingErrorCode",
    "McpCallerOptions",
    "McpError",
    "McpErrorOutcome",
    "McpNotification",
    "McpOperationContext",
    "McpOutcome",
    "McpOverAcpCaller",
    "McpOverAcpProvider",
    "McpProtocolError",
    "McpRequestHandler",
    "McpRequestOptions",
    "McpResultOutcome",
    "McpServerAdapter",
    "McpServerOptions",
    "McpServerRegistration",
    "SdkAcpChannel",
    "from_mcp_server",
    "mcp_envelope",
    "outcome_to_sdk",
    "outcome_to_wire",
    "parse_mcp_outcome",
    "with_mcp_request_meta",
]


def __getattr__(name: str) -> object:
    if name in {"McpServerAdapter", "from_mcp_server"}:
        from . import server

        return getattr(server, name)
    if name == "AcpMcpClientTransport":
        from .transport import AcpMcpClientTransport

        return AcpMcpClientTransport
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
