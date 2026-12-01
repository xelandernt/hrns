---
description: "Architecture and request flow of the stateless MCP-over-ACP binding in hrns.shared.acp_mcp."
---

# MCP binding internals

The stateless MCP-over-ACP binding serves client-provided tools, resources, prompts,
completions, progress, and `input_required` results over ACP `mcp/message`. For client setup and
consent rules, see [MCP over ACP](../tui/mcp.md).

## Components

| Component | Module | Responsibility |
| --- | --- | --- |
| `McpOverAcpProvider` | `hrns.shared.acp_mcp.core` | Register server IDs, validate envelopes, dispatch requests, track active IDs, and map errors |
| `McpOverAcpCaller` | `hrns.shared.acp_mcp.core` | Send requests with protocol metadata, correlate notifications, and forward cancellation |
| `from_mcp_server` | `hrns.shared.acp_mcp.server` | Adapt server handlers to one exchange through `serve_one` |
| `AcpMcpClientTransport` | `hrns.shared.acp_mcp.transport` | Expose the binding as a Pydantic AI / FastMCP client transport |
| SDK adapter | `hrns.shared.acp_mcp.router` | Adapt public SDK `mcp_message` / `notify_mcp` methods to `AcpChannel` and convert outcomes |
| `ClientMcpProvider` | `hrns.client.mcp_provider` | Obtain consent, start upstream servers, publish declarations, and own cleanup |
| [`acp_mcp_toolsets`][hrns.server.acp.mcp.acp_mcp_toolsets] | `hrns.server.acp.mcp` | Build `MCPToolset` instances from client session declarations |

## Request flow

1. The client obtains consent for an enabled server.
2. The client starts its upstream connection, registers an opaque `serverId`, and includes the
   `{"type": "acp", "name": ..., "serverId": ...}` declaration in `session/new` or `session/load`.
3. The agent's `attachment_config` calls `acp_mcp_toolsets(attachment)`, wrapping each
   `AcpMcpServer` in `MCPToolset(AcpMcpClientTransport(...), id=server.name)`.
4. Each MCP operation sends one ACP `mcp/message` request carrying `serverId`, a fresh logical
   `requestId`, and per-request protocol metadata.
5. The provider translates the method to its upstream MCP session and returns an inner `result` or
   `error`. Progress notifications carry the same logical `requestId`.
6. Cancellation uses ACP `$/cancel_request`; handler cleanup runs under anyio shielding.

## Subscriptions & catalog refresh

The stateless binding enforces one response per `mcp/message` and advertises `listChanged: false`.
Supporting long-lived MCP subscriptions would require a dedicated subscription path with
acknowledgement ordering, correlation, filtering, and teardown — out of scope for the stateless
single-exchange binding. Consumers poll or refetch catalogs on demand.
