---
description: "Complete ACP 1.x method matrix, session config options, built-in slash commands, _meta extensions, client requests, and JSON-RPC error codes in hrns.server.acp."
---

# ACP protocol support

`hrns.server.acp` is this repository's [Agent Client Protocol](https://agentclientprotocol.com)
adapter. It targets ACP 1.x (protocol version 1) and powers both
[`run_acp_stdio`][hrns.server.acp.server.run_acp_stdio] and
[`AcpServer.mount_acp`][hrns.server.acp.host.AcpServer.mount_acp].

## Method matrix

| Method | Status | Notes |
| --- | --- | --- |
| `initialize` | Supported | Negotiates protocol version and advertises agent/session/MCP capabilities |
| `authenticate` | Conditional | Supported on local runtime with provider login; refused otherwise |
| `session/new` | Supported | Creates a session, runs `factory` and `session_config`, returns `configOptions` and `_meta` catalogs |
| `session/load` | Supported | Reuses live session or restores from `SessionStore`, replays transcript, active-turn updates, and cursors |
| `session/fork` | Supported | Clones whole session (including completed in-flight steps) or slices before an announced forkable `cursorId` |
| `session/list` | Conditional | Advertised when `session_store` implements [`ListableSessionStore`][hrns.server.acp.store.ListableSessionStore] |
| `session/delete` | Conditional | Advertised when `session_store` implements [`DeletableSessionStore`][hrns.server.acp.store.DeletableSessionStore]. Repeated deletion succeeds. |
| `session/close` | Supported | Cancels active work, clears the queue, flushes persistence, and releases the live session. Repeated close succeeds. |
| `session/set_title` | Supported | Advertised via `sessionCapabilities.title`; normalizes and persists `StoredSession.title` |
| `session/prompt` | Supported | Starts a turn when idle, or steers the active turn via `RunContext.enqueue()` |
| `session/cancel` | Supported | Cancels the parent turn (and children), or cancels one child when passed a child `session_id` |
| `session/set_config_option` | Supported | Updates `model`, `permissions`, and any resolver `SettingOption` |
| `providers/list`, `providers/set`, `providers/disable` | Conditional | Supported when a [`ModelResolver`][hrns.server.models.ModelResolver] is registered |
| `mcp/message` | Conditional | Used when `attachment_config` includes [`acp_mcp_toolsets`][hrns.server.acp.mcp.acp_mcp_toolsets] and client exports `type: "acp"` servers |
| `session/resume` | Refused | Clients should use `session/load` for authoritative replay |

## Session config options

The built-in server advertises `code_mode` as an `off` / `on` select. Set it
through `session/set_config_option` to route task tools such as shell, file edits,
and MCP through `run_code` on the next turn. `ask_user_question`, `load_capability`,
and `search_tools` stay directly callable. Nested tool approvals use
`session/request_permission`.

When a [`ModelResolver`](models-and-providers.md) is registered:

- `session/new` and `session/load` return `configOptions` with a `model` select (`category: "model"`,
  grouped by `provider_id` via `SessionConfigSelectGroup`), followed by every
  [`SettingOption`][hrns.server.models.SettingOption] returned by `list_options(model_id)`.
- Model routing resolves **per turn**; setting deltas (`resolve_settings`) apply **before every
  model request** inside a turn.
- Provider changes (`providers/set`, `providers/disable`) push `config_option_update` to all
  affected live sessions.
- When `permission_modes` is non-empty (default `("ask", "reads", "all")`), `configOptions`
  includes a `permissions` select (`category: "mode"`). New sessions start in `"ask"`, and the
  server enforces `"reads"` (`read`, `search`, `think`) and `"all"` directly.

## Built-in & capability slash commands

- Every `hrns.server.acp` session advertises `/btw <question>` via `available_commands_update`
  (unless overridden). `/btw` runs a one-shot, tool-free answer against the session's history
  (including completed in-flight steps when invoked via `session/fork`) without recording the
  question or reply in persisted history.
- Sessions that can delegate also advertise `/tell <subagent> <message>`, which
  [messages a background subagent](subagents.md#messages-to-subagents). It is accepted during a
  running turn and does not wait for it.
- Sessions with a `shell` tool also advertise `/stop-shell <tool call ID>`, which stops a
  [background command](#background-commands) and runs at once as well.
- Capabilities implementing [`SupportsSlashCommands`][hrns.server.capabilities.commands.SupportsSlashCommands]
  (or using [`SlashCommands`](capabilities.md#slashcommands) and [`Compaction`](capabilities.md#compaction))
  automatically advertise their commands via `available_commands_update`.
- Slash commands queue behind an active turn rather than steering mid-turn.

## Background commands

A `shell` command can outlive the tool call that started it. Its tool call then stays
`in_progress` after the call has returned a result, and `tool_call_update`s carry its latest output
and final status, also after the turn has ended. When a command of the main agent finishes in an
idle session, the server starts a turn to tell the agent. Closing the session stops the commands.

This needs a local workspace or one that can be reached after the run. Elsewhere the call
completes with the PID and log path of the command.

## `_meta` extensions & standard ACP interop

- **`_meta["hrns/skills"]`** — advertises the [`Skills`](skills.md) catalog on `session/new` /
  `session/load` and carries `$name` mentions on `session/prompt`.
- **`_meta["hrns/subagents"]`** — advertises the [`SubAgents`](subagents.md) catalog and carries
  `#name` mentions. Subagent execution itself, including
  [background subagents](subagents.md#background-and-foreground), uses standard ACP subagent
  child sessions and tool-call updates.
- **`_hrns/session/state` / `hrns/session/state`** — synchronizes revisioned server-started turn
  state (`sessionId`, `revision`, `status`, `activeTurnId`, `lastOutcome`).

## Error mapping

| JSON-RPC code | Raised for |
| --- | --- |
| `method_not_found` | Refused methods or conditional methods without required wiring |
| `invalid_params` | Unknown config ID, unadvertised model, bad cursor, `ProviderDisabled`, or `ValueError` from `providers/set` / `providers/disable` |
| `-32002` (`Resource not found`) | Missing session, or a request that needs a session active on this connection |
| `-32003` (`Not authorized`) | `PermissionError` raised by `SessionStore` |
| `internal_error` | Unhandled storage or runtime failure |

## Client requests issued by the adapter

| Client method | When called |
| --- | --- |
| `session/request_permission` | For tools marked `unapproved` (e.g. via [`require_approval()`][hrns.server.approvals.require_approval]) when not auto-approved |
| `elicitation/create` | When [`AskUser`][hrns.server.capabilities.ask_user.AskUser] calls `ask_user_question` and the client advertises form elicitation |
| `fs/read_text_file`, `fs/write_text_file` | When `attachment_config` installs [`acp_filesystem`][hrns.server.acp.toolsets.acp_filesystem] |
| `terminal/*` | When `attachment_config` installs [`acp_terminal`][hrns.server.acp.toolsets.acp_terminal] |
| `mcp/message` | When `attachment_config` installs [`acp_mcp_toolsets`][hrns.server.acp.mcp.acp_mcp_toolsets] and the client exported an `acp` MCP server |
