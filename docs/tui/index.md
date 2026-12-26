---
description: "Overview of the hrns TUI, browser terminal, and headless client: capabilities, transport availability, and where to start."
---

# TUI & Client

Interact with local, stdio, and remote ACP agents from your terminal, browser, or scripts.

Looking to build and host your own custom ACP backend in Python? See [Python Runtime](../runtime/index.md).

`hrns` ships three client surfaces that all speak standard [Agent Client Protocol (ACP)](https://agentclientprotocol.com): the **native Ratatui terminal**, the **Ratzilla browser terminal**, and the **headless Python runner** (`hrns run` / [`HrnsAcpClient`][hrns.client.client.HrnsAcpClient]).

## Client capabilities & availability

Choose the client surface that fits where the user or automation runs:

| Capability | Native TUI (`hrns`) | Headless (`hrns run` / Python) | Browser (`@xelandernt/hrns-tui` / `hrns-web.zip`) |
| --- | --- | --- | --- |
| Built-in local coding agent | Supported | Supported | Not supported (remote only) |
| External stdio ACP agents | Supported | Supported | Not supported |
| Remote ACP WebSocket (`wss://`) | Supported | Supported | Supported (same-origin cookie auth) |
| Client filesystem & terminal (`client_io`) | Supported (opt-in on remote) | Supported (opt-in on remote) | Not advertised |
| Client-hosted MCP over ACP | Supported (Rust: stdio, Streamable HTTP) | Supported (Python: stdio, HTTP, SSE) | Not supported |
| Form elicitation (`ask_user_question`) | Supported | Supported (`--answer` / policy) | Supported |
| Local working-tree `/diff` | Supported (local connections) | Not supported | Not supported |
| Shell mode (`!<command>`) | Supported (local connections) | Not supported | Not supported |
| Published platforms | Linux x64 glibc, macOS arm64/x64, Windows x64 | Any Python 3.11+ | Any modern browser (WASM) |

## Get started

<div class="grid cards" markdown>

-   **[Getting started with the TUI](getting-started.md)**

    ---

    Install `hrns`, configure a local provider with `/providers` and `/login`, connect to remote or stdio agents, and learn everyday slash commands and shortcuts.

-   **[Configuration](configuration.md)**

    ---

    Manage `config.toml`, saved `[profile.<name>]` targets, `[providers]`, `[thinking]`, `[skills]`, `[subagents]`, secrets, and `HRNS_*` environment overrides.

</div>

## Extend & automate

<div class="grid cards" markdown>

-   **[MCP over ACP](mcp.md)**

    ---

    Export local stdio and HTTP MCP servers from your machine to local or remote agents with explicit consent and OAuth management.

-   **[Headless & Python client](headless.md)**

    ---

    Run single prompts in CI with `hrns run`, handle exit codes safely, or embed [`HrnsAcpClient`][hrns.client.client.HrnsAcpClient] in Python scripts.

-   **[Browser & releases](browser-and-releases.md)**

    ---

    Embed `@xelandernt/hrns-tui` in React/Vite apps, serve `hrns-web.zip`, and install minimal `hrns-slim` extras.

</div>
