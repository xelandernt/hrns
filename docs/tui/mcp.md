---
description: "Configure client-hosted stdio and HTTP MCP servers and export them to local or remote ACP agents over the stateless MCP-over-ACP binding."
---

# MCP over ACP

Configure MCP servers on the [client](configuration.md#mcp). The client launches or connects to
each approved upstream server and exposes it to a local or remote ACP agent over the stateless
MCP-over-ACP binding.

```mermaid
flowchart LR
    mcp["Upstream MCP Servers<br/>stdio / Streamable HTTP"] <--> client["Client Provider<br/>hrns TUI / hrns run"]
    client <-->|"ACP mcp/message"| agent["Agent Consumer<br/>acp_mcp_toolsets()"]
    agent --> model(["Pydantic AI Agent"])
```

## Roles

| Side | Owner | Responsibility |
| --- | --- | --- |
| **Provider** | Client (`hrns` TUI, CLI, or `hrns run`) | Starts or connects to configured MCP servers, enforces user consent, and handles `mcp/message` requests. |
| **Consumer** | Agent (`hrns agent` or a custom [`AcpServer`][hrns.server.acp.host.AcpServer] with [`acp_mcp_toolsets`][hrns.server.acp.mcp.acp_mcp_toolsets]) | Advertises `mcpCapabilities.acp` and wraps each declaration in a Pydantic AI `MCPToolset`. |

- The native Ratatui TUI hosts the provider in Rust (stdio and Streamable HTTP, probing MCP 2026-07-28 and falling back to `initialize` for older servers).
- The headless runner (`hrns run`) hosts the provider in Python (stdio, Streamable HTTP, and legacy HTTP+SSE).
- Browser sessions (`@xelandernt/hrns-tui` / `hrns-web.zip`) have no client-hosted MCP provider.

## Configure and manage servers

=== "CLI"

    ```sh
    # Stdio MCP server
    hrns mcp add project-tools -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir

    # Streamable HTTP MCP server, pre-approved for headless runs
    hrns mcp add docs --url https://example.com/mcp --always-allow

    # Inspect, toggle, authenticate, or remove
    hrns mcp list
    hrns mcp get docs
    hrns mcp disable docs
    hrns mcp enable docs
    hrns mcp auth docs      # OAuth sign-in for Python / headless sessions
    hrns mcp logout docs
    hrns mcp remove docs
    ```

=== "config.toml"

    ```toml {title="config.toml"}
    [mcp]
    token_store = "file"

    [mcp.servers.project-tools]
    command = "npx"
    args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]
    enabled = true

    [mcp.servers.docs]
    url = "https://example.com/mcp"
    headers = { Authorization = "Bearer {env:DOCS_TOKEN}" }
    always_allow = true
    exclude_tools = ["delete_document"]
    ```

Environment variables inside `env` and `headers` expand `{env:NAME}`.

## Consent and health in the TUI

At session start, the TUI asks for export consent per enabled server:

- **Allow once** — this session only
- **Allow for this connection** — every session until disconnect
- **Always allow** — persists `always_allow = true` in `config.toml`
- **Deny** — omit from session declarations

!!! tip "Headless export requires `always_allow = true`"
    Non-interactive runs (`hrns run`) never prompt for consent and only export servers marked `always_allow = true` (or added with `hrns mcp add --always-allow`).

In the TUI:

- Run `/mcp` to search configured servers, view connection details, inspect exported tools, or read startup errors.
- Press ++space++ on a server marked **Sign-in required** to complete browser OAuth, then start a new session or reload the current one.
- Open a server's details and press ++shift+l++ to clear stored OAuth credentials.
- Press ++ctrl+b++ to view server health in the sidebar.

## Protocol overview

MCP-over-ACP targets [MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28)
and the [MCP-over-ACP RFD](https://agentclientprotocol.com/rfds/mcp-over-acp).

- Each operation is a single ACP `mcp/message` request carrying `{serverId, requestId, method, params}`.
- Inner MCP errors return as a successful ACP response with `{"error": {code, message, data?}}`.
- Outer ACP errors are reserved for binding failures:

| Outer ACP code | Meaning |
| --- | --- |
| `-32602` | Malformed `mcp/message` envelope |
| `-32800` | Outer request cancelled via `$/cancel_request` |
| `-33000` | Active-request limit reached |
| `-33001` | Unknown or disposed `serverId` |
| `-33002` | Provider handler or transport failed |

Supported proxied methods: `server/discover`, `ping`, `tools/list`, `tools/call`,
`resources/list`, `resources/read`, `resources/templates/list`, `prompts/list`, `prompts/get`,
`completion/complete`, `notifications/progress`, `input_required` results, and `$/cancel_request`.

Tool/resource/prompt catalogs advertise `listChanged: false` (consumers poll on demand;
`subscriptions/listen` returns inner MCP `-32601`).

## Accepting client MCP in a custom Python backend

To receive client-exported MCP servers in your own [`AcpServer`][hrns.server.acp.host.AcpServer]
or [`HrnsServer`][hrns.server.host.HrnsServer], opt in via `attachment_config` and `mcp_capabilities`:

```python {title="mcp_backend.py"}
from acp import schema

from hrns.server import AcpServer, build_agent
from hrns.server.acp import AcpAttachmentConfig, AcpSession, acp_mcp_toolsets


def attach_client_mcp(attachment: AcpSession) -> AcpAttachmentConfig[None]:
    return AcpAttachmentConfig(toolsets=acp_mcp_toolsets(attachment))  # (1)!


server = AcpServer[None]()
server.add_agent(
    "coder",
    factory=lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
    attachment_config=attach_client_mcp,
    mcp_capabilities=schema.McpCapabilities(acp=True, http=True, sse=True),  # (2)!
)
```

1. [`acp_mcp_toolsets`][hrns.server.acp.mcp.acp_mcp_toolsets] turns each client declaration (stdio, HTTP, SSE, or `type: "acp"`) into a Pydantic AI `MCPToolset`.
2. Advertising `acp=True` tells connected clients it is safe to export client-hosted MCP servers over `mcp/message`.

For low-level binding components and request flow, see [MCP binding internals](../runtime/mcp-internals.md).
