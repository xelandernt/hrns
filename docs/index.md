---
title: hrns
description: "Build custom ACP backends with Pydantic AI or interact with local and remote agents from the hrns TUI, browser, and headless CLI."
---

# hrns

<img src="assets/hrns.svg" alt="hrns logo" width="128" height="128">

Build, host, and interact with [Pydantic AI](https://ai.pydantic.dev/) agents over [ACP](https://agentclientprotocol.com) and read-only [AG-UI](https://pydantic.dev/docs/ai/integrations/ui/ag-ui/).

---

## Use the TUI & Client

Interact with the built-in local coding agent, external stdio ACP agents, or remote ACP WebSocket servers from your terminal, browser, or CI scripts.
[Learn about the TUI & Client](tui/index.md)

<div class="grid cards" markdown>

-   **[Getting started](tui/getting-started.md)**

    ---

    Install the native Ratatui terminal, sign in to a local provider, or connect to remote and stdio ACP agents.

-   **[Configuration](tui/configuration.md)**

    ---

    Configure providers, saved connection profiles, thinking levels, skills, subagents, and secrets in `config.toml`.

-   **[MCP over ACP](tui/mcp.md)**

    ---

    Export local stdio and Streamable HTTP MCP servers to local or remote agents with per-server consent and OAuth.

-   **[Headless & Python client](tui/headless.md)**

    ---

    Automate one-shot prompts with `hrns run` or drive ACP sessions programmatically with [`HrnsAcpClient`][hrns.client.client.HrnsAcpClient].

-   **[Browser & releases](tui/browser-and-releases.md)**

    ---

    Embed `@xelandernt/hrns-tui` in web apps, serve `hrns-web.zip`, and choose slim install extras.

</div>

## Deploy a Custom ACP Backend (Python Runtime)

If you're building your own agent service, use these guides to compose Pydantic AI agents from capabilities and expose them over FastAPI WebSockets, stdio, and read-only AG-UI streams.
[Learn about the Python Runtime](runtime/index.md)

<div class="grid cards" markdown>

-   **[Build a custom backend](runtime/quickstart.md)**

    ---

    Step-by-step end-to-end integration: define an agent, mount ACP + AG-UI on FastAPI, connect with the TUI, and test it.

-   **[Agent servers](runtime/servers.md)**

    ---

    Register factories on [`AcpServer`][hrns.server.acp.host.AcpServer] / [`HrnsServer`][hrns.server.host.HrnsServer], wire client toolsets, customize tool presenters, and drive turns from Python.

-   **[Capabilities](runtime/capabilities.md)**

    ---

    Compose [`build_agent`][hrns.server.agent.build_agent], [`Coder`][hrns.server.capabilities.coder.Coder], [`Compaction`][hrns.server.capabilities.compaction.Compaction], [`SlashCommands`][hrns.server.capabilities.commands.SlashCommands], [`Plan`][hrns.server.capabilities.plan.Plan], [`AskUser`][hrns.server.capabilities.ask_user.AskUser], and [`require_approval`][hrns.server.approvals.require_approval].

-   **[Skills & Subagents](runtime/skills.md)**

    ---

    Load progressive-disclosure [Skills](runtime/skills.md) (`$name`) and delegate subtasks to [Subagents](runtime/subagents.md) (`#name`) with per-child model routing.

-   **[Models & providers](runtime/models-and-providers.md)**

    ---

    Expose model switching, reasoning effort knobs, and client-managed provider routing with [`ProviderModelResolver`][hrns.server.models.ProviderModelResolver].

-   **[Authentication & stores](runtime/auth-and-stores.md)**

    ---

    Resolve callers with [`Authenticator`][hrns.server.fastapi.Authenticator] and enforce per-operation access in a principal-aware [`SessionStore`][hrns.server.acp.store.SessionStore].

-   **[AG-UI observation](runtime/ag-ui.md)**

    ---

    Attach read-only snapshots and live SSE streams alongside interactive ACP sessions using [`HrnsServer.mount_ag_ui`][hrns.server.host.HrnsServer.mount_ag_ui].

-   **[ACP protocol & MCP internals](runtime/acp-protocol.md)**

    ---

    Review the [ACP method matrix](runtime/acp-protocol.md), error mapping, `_meta` payloads, and [MCP binding internals](runtime/mcp-internals.md).

</div>

---

## Try it right now

=== "Use the TUI"

    === "uvx"

        ```sh
        uvx --from 'hrns>0.0.28' hrns
        ```

    === "pip"

        ```sh
        pip install 'hrns>0.0.28'
        hrns
        ```

    **Next →** [Getting started with the TUI](tui/getting-started.md)

=== "Deploy a Custom Backend"

    ```python {title="server.py"}
    from contextlib import asynccontextmanager

    from fastapi import FastAPI

    from hrns.server import HrnsServer, build_agent

    server = HrnsServer[None]()  # (1)!
    coder = server.add_agent(  # (2)!
        "coder",
        factory=lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
    )


    @asynccontextmanager
    async def lifespan(app: FastAPI):
        async with server:  # (3)!
            yield


    app = FastAPI(lifespan=lifespan)
    server.mount_acp(app, prefix="/acp")      # WS /acp/coder
    server.mount_ag_ui(app, prefix="/ag-ui")  # GET /ag-ui/coder/sessions/{id}[/events]
    ```

    1. Use [`HrnsServer`][hrns.server.host.HrnsServer] for ACP + AG-UI, or [`AcpServer`][hrns.server.acp.host.AcpServer] for ACP only.
    2. `factory` receives [`SessionContext`][hrns.server.acp.session.SessionContext] once per new or restored live session.
    3. `async with server` owns the session lifecycle and flushes persistence cleanly on shutdown.

    **Next →** [Build a custom backend (step-by-step)](runtime/quickstart.md)

=== "Python API Reference"

    Auto-generated signatures and docstrings for the public Python surface:

    - **[Server & hosting](reference/server.md)** — `build_agent`, `HrnsServer`, `require_approval`, `Authenticator`, `Observation`
    - **[ACP adapter & stores](reference/acp.md)** — `AcpServer`, `RegisteredAgent`, `Session`, `SessionStore`, `ToolCallPresenter`, client toolsets, `run_acp_stdio`
    - **[Capabilities](reference/capabilities.md)** — `Coder`, `ApplyChanges`, `Compaction`, `SlashCommands`, `Plan`, `Skills`, `SubAgents`, `AskUser`
    - **[Models & providers](reference/models.md)** — `ModelResolver`, `ProviderModelResolver`, `SettingOption`, `ProviderDescriptor`, `native_efforts`
    - **[Client & headless](reference/client.md)** — `HrnsAcpClient`, `run_headless`, `InteractionPolicy`, transports, events, `HrnsConfig`
