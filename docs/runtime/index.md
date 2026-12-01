---
description: "Overview of the hrns Python Runtime: compose Pydantic AI agents from capabilities and deploy custom ACP + AG-UI backends."
---

# Python Runtime

Build, host, and observe custom [Pydantic AI](https://ai.pydantic.dev/) agents over ACP and read-only AG-UI.

Looking to connect to an agent using the terminal or headless CLI? See [TUI & Client](../tui/index.md).

The Python Runtime (`hrns.server`) wraps any Pydantic AI `Agent` in a server-owned conversation
runtime. Sessions, turn queues, steering, tool approvals, skills, subagents, and model routing live
on the server — so work survives client disconnects and can be driven from ACP clients, Python
code, or observed live over AG-UI.

```mermaid
flowchart LR
    tui["ACP Clients<br/>TUI · Browser · IDEs · hrns run"] <-->|"WS / stdio (single attached client)"| server["AcpServer / HrnsServer"]
    py["Python Callers<br/>submit() · steer()"] --> server
    server -->|"factory + session_config"| agent["Pydantic AI Agent<br/>+ Capabilities"]
    server <-->|"create · load · save · list · delete"| store["SessionStore"]
    server -->|"mount_ag_ui()"| agui["Read-only AG-UI<br/>Snapshots & SSE"]
```

## Choosing a hosting mode

| Hosting mode | Entry point | Best for |
| --- | --- | --- |
| **FastAPI ACP + AG-UI** | [`HrnsServer`][hrns.server.host.HrnsServer] | Production multi-user backends with interactive ACP clients and read-only web/dashboard viewers |
| **FastAPI ACP only** | [`AcpServer`][hrns.server.acp.host.AcpServer] | Lightweight WebSocket ACP services without the `ag-ui` dependency |
| **ACP stdio** | [`run_acp_stdio`][hrns.server.acp.server.run_acp_stdio] | Local editor integrations (Zed, IDEs), `hrns connect --stdio`, and subprocess tools |
| **Packaged CLI server** | `hrns serve` / `hrns acp` | Running the built-in `build_agent` immediately without writing boilerplate |

## Get started

<div class="grid cards" markdown>

-   **[Build a custom backend](quickstart.md)**

    ---

    Follow a complete, numbered walkthrough: create an agent, add auth and persistence, mount ACP + AG-UI on FastAPI, and test it with the TUI and `httpx`.

-   **[Agent servers](servers.md)**

    ---

    Configure [`add_agent`][hrns.server.acp.host.AcpServer.add_agent], async factories, `session_config`, client toolsets, [`ToolCallPresenter`][hrns.server.acp.presentation.ToolCallPresenter], permission policies, and programmatic turns.

</div>

## Compose your agent

<div class="grid cards" markdown>

-   **[Capabilities](capabilities.md)**

    ---

    Snap on [`Coder`][hrns.server.capabilities.coder.Coder], [`ApplyChanges`][hrns.server.capabilities.changes.ApplyChanges], [`Compaction`][hrns.server.capabilities.compaction.Compaction], [`SlashCommands`][hrns.server.capabilities.commands.SlashCommands], [`Plan`][hrns.server.capabilities.plan.Plan], [`AskUser`][hrns.server.capabilities.ask_user.AskUser], and [`require_approval`][hrns.server.approvals.require_approval].

-   **[Skills](skills.md)**

    ---

    Expose progressive-disclosure `SKILL.md` libraries or programmatic Python `Skill` objects with `$name` invocation.

-   **[Subagents](subagents.md)**

    ---

    Delegate subtasks to Markdown/TOML roles or programmatic `SubAgent` delegates with per-child model/effort routing and cancellation.

</div>

## Productionize & observe

<div class="grid cards" markdown>

-   **[Models & providers](models-and-providers.md)**

    ---

    Control model catalogs, reasoning effort options, and client-managed gateway routing with [`ProviderModelResolver`][hrns.server.models.ProviderModelResolver].

-   **[Authentication & stores](auth-and-stores.md)**

    ---

    Resolve principals with [`Authenticator`][hrns.server.fastapi.Authenticator] and enforce per-operation access control in [`SessionStore`][hrns.server.acp.store.SessionStore].

-   **[AG-UI observation](ag-ui.md)**

    ---

    Expose read-only snapshots and live SSE event streams via [`HrnsServer.mount_ag_ui`][hrns.server.host.HrnsServer.mount_ag_ui].

-   **[ACP protocol & MCP internals](acp-protocol.md)**

    ---

    Inspect the [ACP 1.x method matrix](acp-protocol.md), error codes, `_meta` payloads, and [MCP binding internals](mcp-internals.md).

</div>
