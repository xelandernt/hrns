# ACP support

`hrns.server.acp` is this repository's own [Agent Client Protocol](https://agentclientprotocol.com)
adapter. It targets ACP 1.x (protocol version 1) and serves both
transports: `run_acp_stdio` and the FastAPI mount.

This page lists method behavior, advertised capabilities, and client interactions.
For hosting, see [agent servers](mount-acp.md).

## Status legend

| Status          | Meaning                                                                                                       |
|-----------------|---------------------------------------------------------------------------------------------------------------|
| **Yes**         | Available on every adapter                                                                           |
| **Conditional** | Available with the required configuration; other calls receive `method_not_found` |
| **No**          | Returns `method_not_found`                                               |
| **Ignored**     | The notification is accepted and discarded                                                                |

## Transport

| Transport | Entry point                                                   | Framing                                                 |
|-----------|---------------------------------------------------------------|---------------------------------------------------------|
| stdio     | `run_acp_stdio(factory, session_store=..., model_resolver=...)` | Newline-delimited JSON on stdin/stdout                  |
| WebSocket | `server.mount_acp(app, prefix="/acp")`                          | One text frame per JSON message, bridged to the adapter |

Both transports enable unstable protocol methods with `use_unstable_protocol=True`.

## What `initialize` advertises

`initialize` reports capabilities according to the adapter configuration:

| Field | Advertised when | Notes |
| --- | --- | --- |
| `loadSession` | a `session_store` is configured | every registration supplies one |
| `sessionCapabilities.close` | always | `session/close` works |
| `sessionCapabilities.fork` | always | `session/fork` works |
| `sessionCapabilities.list` | the store implements `ListableSessionStore` | `InMemorySessionStore` does |
| `sessionCapabilities.delete` | the store also implements `DeletableSessionStore` | `InMemorySessionStore` does |
| `providers` | a `model_resolver` was passed | Enables the `model` config option and `providers/*` |
| `mcpCapabilities` | `mcp_capabilities` was passed | `hrns agent` advertises `acp`, `http`, and `sse` |

## Agent methods

Every method in `acp.AGENT_METHODS`, in wire order.

| Method | Kind | Status | Condition / behavior |
| --- | --- | --- | --- |
| `initialize` | request | **Yes** | Negotiates version 1 and returns the advertisement above |
| `authenticate` | request | **Yes** | Returns `null`; admission is configured on the transport mount |
| `providers/list` | request | **Conditional** | Requires `model_resolver` |
| `providers/set` | request | **Conditional** | Requires `model_resolver`; a `ValueError` from the resolver becomes `invalid_params` |
| `providers/disable` | request | **Conditional** | Same; a `required` provider cannot be disabled |
| `session/new` | request | **Yes** | First advertised model is the session default; returns `model`, resolver setting options, and `permissions` (when enabled) |
| `session/load` | request | **Conditional** | Requires a `session_store`; attaches to live execution or restores saved state, then replays before responding |
| `session/set_mode` | request | **No** | Returns `method_not_found` |
| `session/set_config_option` | request | **Conditional** | `model`, any advertised resolver setting id, and `permissions` (when enabled); the value must be one of the advertised values |
| `session/prompt` | request | **Yes** | Steers the active turn at its next model request, or starts a turn while idle; late messages become follow-ups. Streams `session/update` and returns the consuming turn's outcome |
| `session/cancel` | notification | **Yes** | Cancels the in-flight turn and saves its progress. The prompt returns `cancelled` and the next queued turn starts |
| `mcp/message` | request | **Conditional** | The stateless binding routes registered provider requests; client-provided servers are consumed through `McpOverAcpCaller` |
| `session/list` | request | **Conditional** | Requires a `ListableSessionStore`; supports `cwd` filter and cursor paging |
| `session/delete` | request | **Conditional** | Requires a `DeletableSessionStore`; closes live state first |
| `session/fork` | request | **Yes** | Clones a session's committed history, transcript, model/settings, permissions, plan, and invoked skills into a new session ID without replaying history; works even while a turn is running by snapshotting committed state |
| `session/set_title` | request | **Yes** | Normalizes and persists an explicit title on a loaded or stored session (including mid-turn), returns `{ "title": ... }`, and emits `session_info_update` when loaded; returns `-32602` on blank titles and `-32002` on unknown sessions |
| `session/resume` | request | **No** | Restore saved sessions with `session/load` |
| `session/close` | request | **Yes** | Cancels any active turn and discards session state |
| `logout` | request | **Yes** | Returns `null` |

`mcp/message` uses the ACP SDK's native stateless `mcp_message` and `notify_mcp` handlers, adapted via `hrns_slim/hrns/shared/acp_mcp/router.py`.

## Client methods the agent calls

The adapter calls these methods on the connected client:

| Method | Sent when |
| --- | --- |
| `session/update` | Always, once per streamed event: agent text, thought text, tool call start/update/completion, `plan_update` / `plan_removed` (from `Plan`, when the client advertises `plan`), `available_commands_update` (built-in `/btw` plus capabilities implementing `SupportsSlashCommands`), `session_info_update` (session title updates), `compaction_update` / `compaction_summary_chunk` (when the client advertises `session.compaction`, with an agent text fallback otherwise), and a `UsageUpdate` gauge with context tokens and session cost |
| `session/request_permission` | A tool call that is `unapproved` (see [approval](capabilities.md#approval)) needs a decision; one request per batch for `apply_changes` |
| `fs/read_text_file` | Only when the agent uses `AcpFileSystemToolset` / `acp_filesystem`, and the client advertises `fs.readTextFile` |
| `fs/write_text_file` | Same, when the client also advertises `fs.writeTextFile`; otherwise writes fall back to a local `FileSystem` bounded by the session `cwd` |
| `terminal/create`, `terminal/wait_for_exit`, `terminal/output`, `terminal/kill`, `terminal/release` | Only when the agent uses `AcpTerminalToolset` / `acp_terminal`, and the client advertises terminal support |
| `mcp/message` | When the adapter uses a client-provided (`type: "acp"`) server; the caller sends requests and receives request-scoped notifications |
| `elicitation/create` | When the model calls `ask_user_question` and the client advertised `elicitation.form`; one form per call, session-scoped to the tool call |

The native Ratatui client implements these client methods directly. It advertises
`fs` and `terminal` according to `--client-io` (`off`, `read` or `all`), always
advertises form elicitation, and keeps reads and writes inside the session workspace.
When a local or remote agent advertises `mcpCapabilities.acp`, the client declares
approved `[mcp]` servers and serves `mcp/message` directly. See
[MCP over ACP](mcp.md). The browser client advertises form elicitation only and answers
no filesystem, terminal or MCP request. Both show approvals with the tool kind and
options and render agent forms inline.

The ACP-backed filesystem and terminal are opt-in through `attachment_config` on
`server.add_agent`; the default `build_agent` runs file and shell tools on the server.
`client_io` only *advertises* the capabilities: the agent must install
`acp_filesystem` / `acp_terminal` to turn them into `read_file`, `write_file`, and
`run_command`. [Mount ACP](mount-acp.md#client-filesystem-and-terminal) shows the
wiring, and `examples/fastapi_app.py` installs it. A stock `hrns agent` does not, so
it ignores `client_io` and edits its own workspace instead.

`attachment_config` is where MCP declarations become toolsets. `hrns agent` passes
`acp_mcp_toolsets`, which turns `stdio`, `http`, and `sse` entries into ordinary
`MCPToolset`s and turns `type: "acp"` entries into `AcpMcpClientTransport`s backed by the
session's caller. The adapter advertises `mcpCapabilities` only when an `attachment_config` is
present.

In the terminal, `/mcp` opens the server picker. Select a server to see its
transport, target, negotiated protocol, and available tools or startup error.
Startup failures also appear in the transcript. The client applies saved OAuth
credentials at the next session setup.

## Session config: the `model` and setting options

Models and settings such as reasoning effort are session config options.
The adapter advertises them when a
[`ModelResolver`](mount-acp.md#the-resolver-object) is supplied:

- `session/new` and `session/load` return `configOptions` containing a `model` select
  (`category: "model"`) with choices grouped by provider via `SessionConfigSelectGroup`,
  followed by every [`SettingOption`](mount-acp.md#session-settings) `list_options(model_id)`
  returns (such as `model_config` options like Copilot `context_window` and the
  `thought_level` effort option). The bundled terminal client's `/models` picker steps
  through `model_config` and `thought_level` options in sequence, and `/effort` saves
  choices by model in Local mode and in named profiles. See
  [Saved reasoning effort](configuration.md#saved-reasoning-effort).
- `session/set_config_option` accepts `model` and any advertised setting id; a value
  outside the advertised choices is `invalid_params`. Selections are persisted with the
  session and revalidated on `session/load`, so a value that a model switch or provider
  reroute removed is dropped.
- The model is resolved per turn, so a routing change from `providers/set` applies from
  the next turn; a turn already running keeps the endpoint it started with.
- Setting selections are applied before each **model request**: `resolve_settings`
  runs before each request in the agent's tool loop, so a change made during a turn lands
  on the next request of that same turn. A request already in flight keeps its settings.
- `providers/set` and `providers/disable` can change which settings a model offers. When
  they do, resident sessions receive a `config_option_update` with the complete new state.
- When `permission_modes` is non-empty (default `("ask", "reads", "all")`), `configOptions`
  also includes a `permissions` select (`category: "mode"`). New sessions start in `ask`,
  changes persist with the session and take effect from the next tool call, and the server
  enforces `reads` (`read`, `search`, `think`) and `all` directly so detached sessions only
  enter `waiting` when an interaction actually requires a client response. Pass
  `permission_modes=()` to disable the option or pass a subset containing `"ask"` to restrict
  it.

## Built-in and capability slash commands

Every `hrns.server.acp` session advertises the built-in `/btw <question>` slash command
via `available_commands_update` (unless overridden by a capability):

- Sending `/btw <question>` through `session/prompt` runs a one-shot, strictly tool-free
  answer against a snapshot of the session's committed model history using the session's
  current model, streaming live `agent_message_chunk` updates without recording the
  question or answer in the persisted transcript or model history. Clients that want to
  ask `/btw` while a main turn is running can follow the standard ACP `session/fork`
  pattern: fork the session (which snapshots committed history even mid-turn), send
  `/btw <question>` on the fork, and call `session/close` + `session/delete` when done.

Session renaming uses the ACP `session/set_title` RPC (advertised via
`sessionCapabilities.title: {}`), which normalizes and persists `StoredSession.title` on
loaded or unloaded sessions (including mid-turn), returns `{ "title": ... }`, and emits
`session_info_update` when the session is loaded. Subsequent turns keep the explicit title
rather than overwriting it with `title_from_updates`, and `session/list`, `session/load`,
and `session/fork` preserve it.

Capabilities attached to an agent (or to per-session `AcpSessionConfig.capabilities`)
can implement `SupportsSlashCommands` (or use `SlashCommands`) to advertise ACP slash
commands via `available_commands_update`. Slash commands queue cleanly behind an active
turn rather than steering mid-turn. Model-free commands (the default
`requires_model=False`, such as `/status`) can run even before a provider/model is
configured; commands that invoke the session model (such as `/compact`) declare
`requires_model=True` so prompt admission checks model readiness upfront. When a
`session/prompt` begins with `/<name>`, the runtime records the user message and
dispatches to the matching command handler before resolving skills/subagents or invoking
the agent: the handler can emit protocol-agnostic `CapabilityEvent`s via `ctx.emit(...)`,
complete the turn directly (`CommandHandled`), rewrite it into a prompt
(`CommandPrompt`), or fall through.

The built-in `hrns` agent includes the reusable `Compaction` capability, which runs
`SummarizingCompaction` both automatically during turns and manually via `/compact [focus]`,
retaining the same recent message tail in both modes. When the client advertises
`clientCapabilities.session.compaction`, compaction streams `compaction_update` and
`compaction_summary_chunk` updates and updates the `UsageUpdate` context gauge; clients
without `session.compaction` receive a plain-text agent message fallback.

## Skills and subagents in `_meta`

When the agent has a
[`Skills`](skills.md) capability, `session/new` and `session/load` return its catalog in
the response `_meta` under `hrns/skills`, and `session/prompt` accepts a reference in a
text block's `_meta` under the same key. Clients use these payloads to offer `$name`
completion. The full payload shapes are on the [Skills](skills.md) page.

When the agent has a [`SubAgents`](subagents.md) capability, `session/new` and
`session/load` similarly return its catalog in `_meta` under `hrns/subagents`, and
`session/prompt` accepts `#name` references under the same key. Subagent execution
itself uses only standard ACP primitives (`tool_call`, streaming `tool_call_update`
progress content, and forwarded `session/request_permission` requests), so third-party
clients and servers interoperate without reading `_meta["hrns/subagents"]`. See the
[Subagents](subagents.md) page for full payload shapes.


## Errors

| Code | Raised for |
| --- | --- |
| `method_not_found` | A refused method, or a conditional method without the object it needs |
| `invalid_params` | Unknown session or config id, unadvertised model, bad cursor, a disabled provider at resolve time, or a provider configuration the resolver rejects |
| `internal_error` | A stored session that cannot be read |

A resolver's `ProviderDisabled` becomes `invalid_params` while resolving, and a
`ValueError` from `providers/set` or `providers/disable` does too. Any other exception
escapes as an internal error, so raise those two for anything a client can fix.

## Runtime scope

- MCP-over-ACP serves tools, resources, prompts, completions, progress, and input-required
  results through single exchanges. See [MCP over ACP](mcp.md) for polling, retries, and
  upstream transport behavior.
- Questions use form elicitation. A client lacking form support receives a plain
  proceed-with-an-assumption result.
- One ACP client attaches to each live session. Session list/delete depend on the store's
  interfaces.
- Provider configuration lives in memory at registration scope. Public provider payloads
  contain routing endpoints; credentials remain in request settings.

## Shared live sessions

Execution belongs to the server, so disconnecting ACP leaves accepted work alive.
Only one ACP client may attach to a session. Programmatic turns and ACP prompts use
one FIFO; cancellation/errors pause it, with inspection/resume/clear available only
in Python. Approvals and questions wait for a client and are reissued after reconnection.
The `_hrns/session/state` notification and `hrns/session/state` load metadata report
revisioned server-started turn state. [AG-UI](ag_ui.md) provides independent read-only
observation.
