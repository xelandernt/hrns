# Architecture

## Distribution packages

`hrns` is the default distribution: a metadata-only wrapper depending on the same
version of `hrns-slim[client,headless,server]`. Its `ag-ui` extra forwards to `hrns-slim[ag-ui]`.
`hrns-slim`, defined in `hrns_slim/pyproject.toml`, owns all code in `hrns_slim/hrns` and retains
the `client`, `headless`, `server`, and `ag-ui` extras. Both distributions expose the `hrns` command;
Python imports remain `hrns`. Runtime version reporting reads `hrns-slim` metadata.

Both packages use Hatchling with the `uv-dynamic-versioning` version source and
metadata hook, following Pydantic AI's full/slim package structure. Versioning and
same-version dependency pins are declared in TOML. The tag pattern accepts this
repository's unprefixed version tags, with a `0.0.1` fallback when Git is unavailable.
The uv workspace resolves the local slim package during development;
`just build` builds both distributions for one release.

PyPI publishing requires the Python distributions and the Linux x86-64,
macOS Intel, and Windows x86-64 native wheels. The macOS ARM64 build runs in
parallel but is optional if GitHub Actions does not assign a runner within
five minutes of creating the job. A build that starts in time must succeed.
A late ARM64 job can remain queued after PyPI publication; if it starts later,
it exits without building. Releases that omit this wheel cannot satisfy the
pinned native dependency for `hrns` or `hrns-slim[client]` in a native ARM64
Python environment on macOS.

## CLI

All command-line entry points are built with [Cyclopts](https://cyclopts.readthedocs.io/).
Do not add `argparse`, Click, or Typer parsers.

- `hrns` — `hrns_slim/hrns/cli.py` is the one Cyclopts `App`. It registers the client
  commands (`connect`, `run`, `login`), the server commands (`agent`, `acp`,
  `serve`), and the shared commands (`config`, `profiles`, `mcp`, `clean`). It is
  exposed through `hrns.cli:main`.
- `hrns_slim/hrns/client/` holds the terminal, headless runner, transports, and the
  built-in agent launcher; it never imports the server package.
- `hrns_slim/hrns/server/` holds the Pydantic AI agent, capabilities, ACP adapter, and
  FastAPI mount.
- `hrns_slim/hrns/shared/` holds the configuration document, credentials, MCP-over-ACP
  binding, errors, and URL validation used by both sides.
- `hrns.server.runtime` also exposes its own Cyclopts `App` with `run` as the
  default command, so `python -m hrns.server.runtime` remains usable.

Commands are plain functions with typed keyword arguments; Cyclopts derives
options, types, defaults, and help text from those signatures. Parameter help is
declared inline with `Annotated[..., Parameter(help="...")]`. Each module exposes
a `main()` that calls its `App`, which keeps the `[project.scripts]` targets
unchanged.

`hrns.cli` uses `types.SimpleNamespace` as an internal argument container
for its command implementations, so the codebase has no `argparse` dependency at
all.

## Inspect benchmark

`benchmark/` is launched by `just benchmark`. The gitignored TOML config
defines the shared Responses API endpoint, model, effort, sample IDs, limits,
and the environment passed to the Inspect process. Inspect runs the upstream
SWE-bench Verified scorer for all agents and uses Inspect SWE's Codex and
OpenCode adapters.

The hrns adapter launches the existing Python headless client and ACP server
inside each task's container. Its provider points at the Inspect sandbox
bridge. Each run resolves the latest published `hrns` release from PyPI and
installs it in the container. The model credential stays on the Inspect host.
The same Docker build and network policy apply to all three agents for each sample. Raw
Inspect logs and the derived summary live under `benchmark/benchmark-results/`.

## Rust terminal preview

The preview in `rust/` shares its composer, transcript and ACP v1 client across
native Ratatui and Ratzilla. The protocol uses the official Rust ACP SDK. Native
launches external stdio agents using the SDK and connects to local and remote
Harness servers with Tungstenite. The browser uses its WebSocket API through
`ws_stream_wasm`.
Both WebSocket adapters send one SDK JSON-RPC frame per text message through
the Python ACP mount. Host arguments and browser services stay outside the
shared application state. ACP work is driven on a native worker thread or
a browser task so the composer renders independently of connection setup.

Build the terminal with `cargo build --locked --manifest-path rust/Cargo.toml`
and the browser from `rust/` with `npm ci --prefix npm` followed by
`trunk build --locked --release` with `wasm32-unknown-unknown` installed.
The browser renders through Ratzilla's
canvas backend. The DOM backend stayed above 20 seconds for a 500-line stream;
canvas completed the same stream in 1.5 seconds, and synthetic keydown-to-next-
frame p95 was 13.5 ms for typing and 12.9 ms for scrolling. Canvas has no text
selection; `/copy` remains the clipboard path. The preview expects a remote ACP mount at
the same origin under `/acp/agent`. For local development, set the `endpoint`
and `cwd` page query parameters to a WebSocket URL and remote workspace.
Put any deployment authentication upstream of the browser connection. The
browser advertises no client filesystem, terminal or MCP capability and serves
no workspace callback; only its own file chooser and clipboard act on user
input. Deployments that need those capabilities use the native client.

The native TUI keeps the caret hidden during screen updates and moves it to the
composer before showing it. Click transcript HTTP(S) links to open them in the
default browser. The TUI supplies OSC 8 hyperlink metadata so compatible terminals
can provide their own link hover behavior. Drag to select transcript text and copy
with Ctrl+C on Windows and Linux, or Command+C on macOS when the terminal forwards
that shortcut. Copying reply text joins viewport wraps and preserves source line
breaks. Two Ctrl+C presses within one second open the normal quit flow.

Native clipboard actions, including transcript selection, `/copy`, and `/btw` copy,
run in the TUI client.
Local Windows sessions use the system clipboard via `arboard` and fall back to OSC 52
if that write fails. Local macOS sessions use `pbcopy`; SSH sessions and other native
platforms send OSC 52 to the terminal. The TUI distinguishes a successful native or
browser clipboard write from an unconfirmed terminal send.

The shared `/attach` command stages an embedded ACP resource when the runtime
advertises embedded context. The native frontend reads the supplied path away
from the event loop. The browser opens its file chooser, and the prompt carries
the chosen content rather than a path to the browser device.

The shared `/export [path]` command serializes the current transcript (user
prompts, agent responses, full reasoning blocks, and tool calls with full
details and diffs) as Markdown. The native frontend writes the file away from
the event loop (auto-naming a non-colliding `.md` file when no path is given)
and reports the written path in the command status bar. The browser triggers a
`.md` Blob download with the chosen or auto-generated filename.

The native TUI's `/diff` command (no arguments) collects the local session
workspace's git worktree on a worker thread and appends a dedicated `Diff`
transcript entry. Clicking the diff label or its summary header collapses or
expands its details, showing `▾ Diff` or `▸ Diff`; `/find` expands it when a
match is only in the diff body. It resolves the repository root with `git
rev-parse --show-toplevel`, so changes from a subdirectory still cover the whole
worktree.
Staged and unstaged tracked files are read with per-file `git diff` runs in the
repository root; untracked files are read directly. Each file section is
syntax-highlighted with the existing diff renderer and tagged `staged`,
`unstaged`, or `untracked`, with notes for binary, empty, symlink, mode-only,
oversized, unmerged, or failed per-file diff entries. Output is capped at 100 files, 2,000 diff lines,
and 128 KiB per untracked file, with note rows when capped. It is available only
on local native connections (`--local`/built-in and `--stdio`); remote
connections report that workspace diff is unavailable, and the browser and
`hrns run` do not collect diffs. The result is client-local and does not enter
the session history or require any server or ACP extension.

Shell mode runs a command the user types after `!` in the session workspace
(`rust/src/app/shell.rs` for state, `rust/src/native/shell.rs` for processes).
Typing or pasting `!` into an empty composer enters it; the mode is part of the
draft, so history, queued commands and per-session drafts keep it. Like `/diff` it
needs a local native connection. It is not available in the browser, and running
commands on a remote server would need a server opt-in and an ACP extension.

- The agent learns about a command only through ordinary `session/prompt` text blocks,
  so any ACP agent works. When a command exits, its result is sent as a prompt and the
  agent responds. `[tui] respond_to_shell_commands = false` holds the result for the
  next message instead, as do a user stop, a move to the background, and a background
  command finishing. A message already queued carries the result itself. Held results
  stay with the session the command ran in, like its draft and queue: a fork does not get
  them, and connections without per-session input drop them with a note on a switch. They
  are lost when the TUI exits, and wait past slash commands, which agents recognize by how
  the prompt starts. A closing tag inside the output is escaped, so output cannot end its
  block and pass for the user's words.
- A result block is recognized when the server echoes or replays it, so it renders as
  the command rather than as a user message. The client that ran it skips the echo,
  and shows the command again when it sends a result whose entry a replay dropped.
- Only one command runs in the foreground, and only between turns: `!` commands and
  messages share the FIFO queue. It must be stopped or moved to the background before
  the session or connection changes. `Ctrl+B` moves it to the background while it runs
  and toggles the sidebar otherwise. `/shells` lists, shows and stops background
  commands, which outlive a session switch but not the TUI. It also lists the
  [agent's background commands](#background-commands-of-the-agent).
- Commands run through `$SHELL -c` (PowerShell on Windows) without approval, stdin or
  a controlling terminal, so interactive programs fail instead of drawing over the TUI.
  Each command starts in the workspace; a `cd` does not carry over. Stopping sends
  SIGTERM to the process group and SIGKILL after two seconds.
  On SIGTERM and SIGHUP the TUI stops every command before it exits, because a command in
  its own session would otherwise outlive a closed terminal. On Windows each command runs in
  a job object, which ends the tree at once when stopped and when the TUI exits for any
  reason. Children a finished command left behind (`server &`) are not tracked and keep
  running.
- The TUI keeps the last 256 KiB of output and shows the last ten lines until expanded.
  The agent gets at most the first 10 kB and last 20 kB, with a marker in between.

The shared `/fork` command (no arguments) sends native ACP `session/fork` on the
open connection when the agent advertises `sessionCapabilities.fork`. When idle,
it omits `cursorId` to fork the full session; when a turn is running and the
agent has announced a forkable turn-boundary cursor (`cursor_update` anchored
`before` the active turn's `user_message` or `after` the previous turn's
`agent_message`), `/fork` passes that `cursorId`, switches immediately to the
new idle fork, trims the in-flight turn's partial output from the TUI
transcript, and leaves the original session running untouched in the background.
It rebinds session routing and native client I/O in-place to the returned
session ID without reconnecting, leaving the original session intact in the
store.

On the server, `SessionRuntime` implements the ACP v1 Session Cursors RFD:
clients advertising `clientCapabilities.session.cursors` receive `cursor_update`
notifications with `capabilities: { fork: {} }` anchored `before` each turn's
`user_message` (giving every user/agent/thought chunk a stable `messageId`),
`after` each completed tool-call step's last `tool_call`, and `after` each
completed turn's final `agent_message`. Cursors are persisted in
`StoredSession.cursors` and replayed on `session/load` (and post-attach on
`session/fork`). In `session/fork`, omitting `cursorId` forks the whole session
— including completed provider-valid steps from any in-flight turn via
`SessionRuntime.fork_snapshot()` while trimming any unfinished response or
still-running/unapproved tool calls — whereas passing a `cursorId` slices
history, transcript, subagent updates, and cursors strictly before that cursor.
Unknown or non-forkable `cursorId` values are rejected with `-32602` (`Invalid
params`) without falling back to forking the whole session.

Pydantic AI records tool retries as tool returns with outcome `retried`. They
answer the corresponding calls in fork and cancellation history, and the ACP
transcript reports them as failed tool calls. Retry feedback without a tool call
does not close a pending call.

When the connected ACP server advertises both `sessionCapabilities.fork` and the
`/btw` slash command, submitting `/btw <question>` in the TUI opens a dismissible
modal overlay (`rust/src/app/btw.rs`) and runs the question on an ephemeral
`session/fork` (`rust/src/acp/btw.rs`) using standard ACP primitives only
(`session/fork` → `session/prompt("/btw ...")` → `session/update` → `session/close`
and `session/delete`). Because the fork has its own `sessionId`, `/btw` streams
cleanly while a main turn is active without interleaving output or disrupting the
main turn; when the reply completes, the modal displays the one-time cost from the
fork's `UsageUpdate` in its top border (matching the status-bar cost format); pressing
`Esc` cancels and cleans up the fork, `c` copies the completed reply, and
`↑`/`↓`/`j`/`k`/`PgUp`/`PgDn` scroll.

Native advertises `clientCapabilities` from one mode: `off` offers nothing,
`read` serves `fs/read_text_file`, and `all` also serves writes and the
`terminal/*` lifecycle. Elicitation form support is always advertised on both
targets. Reads and writes are confined to the session workspace; version
control, `.hrns`, `.env`, secret and key paths are read-only. A terminal retains
the latest output within its byte limit and runs in its own process group on
Unix. Native client I/O holds one workspace root for the active ACP session.
Switching or dropping the connection releases its terminals. Exit waits run
alongside other requests and honor request cancellation. Both targets treat
unsupported client requests as `method_not_found`, and the browser's absent
capabilities are never advertised.

The Python dispatcher always launches the installed native wheel; the release
installs it with the Python client. A source checkout without the wheel reports an
install hint instead of opening a Python terminal. The dispatcher resolves the target
and existing credential references before replacing the Python process on POSIX.
The CLI flag takes precedence over the profile's `client_io`. Local and stdio
launches fall back to `[tui].client_io`, and remote launches fall back to `off`.
The native client uses `off` when changing to a remote endpoint other than its
launch target. The client advertises and enforces the same mode for each connection.
The native process
inherits the terminal and owns terminal restoration and the ACP connection.
The Rust state file is authoritative only for values the user changes in the
native UI; unchanged values keep following the Python document. The default uv
development group resolves `hrns-tui` from `rust/`. Maturin builds the local
wheel. uv tracks the Cargo manifests and Rust sources when deciding whether to
rebuild it. The local binary reports the crate's preview version.

The published `hrns-slim[client]` extra declares `hrns-tui==<version>`. The wrapper
uses `hrns-slim[client,headless,server]`. Requests for the native client need a
compatible wheel from the release matrix. The `headless` extra owns the Python
ACP and MCP stack for `hrns run`, and the `server` extra owns the Python runtime.
The publish workflow sets the pin in the slim metadata after `just check` and
verifies the resulting wheels and source
distributions. The Apple Silicon wheel uses GitHub's `macos-latest` runner;
the Intel wheel still builds on `macos-15-intel`. The development workspace
resolves the local Rust crate.
See [the release guide](docs/tui/browser-and-releases.md#artifacts--install-extras).

The release also ships `@xelandernt/hrns-tui` as compiled ES modules with
generated TypeScript declarations and prebuilt browser Wasm.
`mountTerminal` embeds Ratzilla's canvas in the
host element and returns a handle for focus and disposal. Resizing recreates the
canvas while keeping the terminal session. Disposal stops drawing, removes input
listeners, and ends the ACP connection. Both builds share the Rust browser
client and the TypeScript wrapper for the DOM lifecycle. Trunk compiles the
wrapper before copying its JavaScript into the standalone bundle. The npm build
compiles the package entry point against the generated Wasm bindings.

The approval panel takes the composer's place while a tool approval is in
focus. It shows the tool kind and a scrollable preview above numbered choices.
Up and Down move the selection, Enter confirms it, and `1`–`9` select by
position. Page Up and Page Down scroll details. `Esc` cancels the request. Modes `ask`,
`reads` and `all` auto-approve nothing, read/search/think calls, or any request
that offers an allow option; the decision uses the kind reported by the agent,
never a tool name. Pending approvals and forms are cleared when their turn ends
or the connection drops, so a request resolves exactly once.

The transcript marks a pending manual approval with `◈` in the approval
panel's warning color. A solid diamond marks approval and a hollow diamond
marks rejection. Expanded calls show the approval state in words. Automatic
approvals and cancelled requests carry no diamond.

Syntax highlighting for fenced Markdown code blocks (in agent and expanded
reasoning entries) and file diffs/writes (`edit_file`, `write_file`,
`apply_changes` in expanded tool details and approval previews) uses pure-Rust
`syntect` (`regex-fancy`) with `two-face`'s extended grammar set and `diffy`
for unified hunks. Choosing `regex-fancy` over Oniguruma or C Tree-sitter
grammars keeps both the native Ratatui binary and the Ratzilla WASM browser
bundle free of C toolchain dependencies. Syntax themes automatically follow the
active `dark` (`OneHalfDark`) or `light` (`OneHalfLight`) palette, diff lines
carry dark/light-aware addition and deletion background tints alongside `+`/`-`
gutters, oversized inputs fall back gracefully to plain text, and user-message
highlighting (`@file`, `$skill`, slash commands, message styling) remains
unchanged.

### Native MCP export

The native TUI owns the `[mcp.servers.*]` configuration, consent, and upstream
connections for local and remote agents. It opens configured stdio and
Streamable HTTP servers with the Rust MCP SDK. HTTP headers and subprocess
environment values resolve on the client. Approved servers are registered
before `session/new` or `session/load` and declared as `type: "acp"`. Agents
must advertise `mcpCapabilities.acp`. They use standard `mcp/message` on the
existing ACP connection. The Rust provider uses ACP's cancellation marker,
correlates progress with the originating request, and reports startup and
protocol errors through the MCP health view. A server that fails to start is
omitted from the ACP declarations while the other servers and session continue.
The native client drains subprocess stderr through a pipe and retains a bounded
startup diagnostic. On failure the transcript shows a short reason and `/mcp`
opens a searchable server picker with wrapped diagnostics or the selected
server's filtered tool list.

The native client uses the Rust MCP SDK to probe for MCP 2026-07-28 and fall
back to `initialize` with handshake-era upstream servers. For a legacy
upstream, the provider builds ACP-facing discovery from the negotiated
capabilities and translates supported operations to MCP 2026-07-28. It
omits reverse requests, subscriptions, and multi-round-trip interactions
for legacy servers. The negotiated upstream revision appears in `/mcp`.
Review the adapter as part of [release maintenance](MAINTENANCE.md#mcp-protocol-compatibility).

Configured HTTP authorization headers take precedence. When an upstream requires
OAuth, the native client uses the Rust MCP SDK for authorization server discovery,
registration, PKCE, and token refresh. The
`/mcp` menu opens an authorization page in the browser and receives the callback
over loopback. Native credentials use the configured file or OS keyring backend
under a dedicated namespace. The file backend publishes token updates atomically,
and the store coordinates refreshes between terminal processes. A credential
write or delete retains the lock through its blocking operation. Signing out
in `/mcp` clears the native credentials even when the server is offline and
drops any active upstream from the session.
The Python MCP commands and headless sessions use the Python credential namespace.

A later session setup, including reopening a saved session, can attach the
newly authorized server. The native client asks before starting an enabled
server unless its configuration already grants consent. `always allow`
updates the local TOML file. Local and remote Harness servers consume the same
declarations. Browser sessions omit client MCP capabilities.

Agent elicitations (`elicitation/create` in both `form` and `url` modes) render
as a dock above the composer. A form walks its fields in order: typing edits text
and number fields, `1`-`6` choose, toggle or advance a choice field, `y`/`n` answer
booleans, `Enter` moves on and submits the last field, `d` declines (when not in a
text input), and `Esc` cancels. Multi-select fields toggle without advancing.
Required fields that are unanswered block submission with an inline error. A URL
elicitation shows the agent's message and URL, opens the browser on `Enter`/`o`
(responding `accept` and waiting for `elicitation/complete`), copies the URL on
`c`, declines on `d`, and cancels on `Esc`; `elicitation/complete` automatically
closes the matching dock. An elicitation mode the client cannot render is declined
rather than ignored, so the agent receives a result instead of waiting forever.

Both native and web clients inspect `initialize.authMethods` and support standard
ACP authentication: if `session/new` or `session/load` returns `auth_required`
(`-32000`), the client opens an authentication method picker, runs the chosen
`AuthMethod` (`authenticate` for `agent` methods; suspending the TUI to invoke the
agent command with `args`/`env` for `terminal` methods on native stdio/local
connections where `clientCapabilities.auth.terminal` is advertised), and retries
opening the session. After terminal authentication the native client reconnects
before retrying. `/login` opens the same picker on demand for any ACP agent.

Both frontends keep one action queue for the process lifetime and can retry the
transport after a disconnect. `Ctrl-R`, or the `/reconnect` command, starts
another attempt with the same transport options and connection identity.
Both frontends remember the session ID and workspace from the Ready event when
the agent supports session loading.
`Ctrl-R` edits nothing, so the draft survives; `/reconnect` is an ordinary
command and therefore consumes the current draft line. The transcript and
queued items survive a reconnect to the same session. The next `Ready`
refreshes the session, workspace and agent capabilities after the client
discards connection-scoped state, approvals and in-flight turns. The local
queue holds both prompts (`QueuedEntry::Prompt`) and delayed slash commands
(`QueuedEntry::Command`, including local commands, `/btw`, and nested `/queue`),
as well as shell commands (`QueuedEntry::Shell`).
Once the session is idle and no modal, picker, or async transition is active,
the client drains the queue in FIFO order: non-blocking local commands run and
draining continues, while turns, pending model/session changes, or interactive
pickers pause draining until they finish or close. Submitted prompts are tracked
by the server.

The same supervisor replaces a live connection when the composer asks for a new
or saved session. `/new` uses the current workspace and `/new <path>` selects
another workspace on a Harness server. `/load <id>` resolves the workspace
through paginated `session/list` when no workspace is supplied. `/close` and `/delete`
use the capabilities advertised at initialize; closing or deleting the current
session starts a new one, while acting on another session leaves the current
one attached. A switch opens a replay window: the client keeps the old
transcript until the new connection's `Ready`, then drops the old prefix so
restored history is not duplicated. The native supervisor returns to the prior
session when a switch on a persistent server fails. Each session's draft, staged
attachments, and unsent local queue stay in the TUI until it exits.

Transcript entries keep their plain text for search and copy. Agent and thought
entries render a small Markdown subset at draw time: fenced code, inline code,
emphasis, links, headings and GitHub Flavored Markdown tables. Table cells wrap
within aligned columns and use labeled rows when the viewport is too narrow.
User entries and system notices stay literal. The `System` heading and body
align with the `User` and `Agent` entries. The heading, gutter border, and
highlighted slash commands share the theme's system, warning, or error color
according to severity. The rest of the body uses the normal text color.

ACP tool calls are keyed by `tool_call_id`, merged from start and progress updates, and
shown as compact rows with status markers and disclosure arrows. The server populates
ACP's `ToolCall.name` (`name=call.tool_name`) on every `tool_call` start and
`session/request_permission` payload alongside a human-readable `title`, `kind`,
`locations`, and `diff` content (including `apply_changes` batches and capability tools).
For `shell` calls, the server consumes `CommandFinishedEvent` to mark non-zero exits
`status="failed"`, strip the supervisor handle trailer into clean text `content`, and
attach `_meta["hrns/shell/exit_code"]`; the Rust TUI matches built-in renderers against
`name` (falling back to `title` for third-party ACP agents) and relies on the server's
status and metadata rather than parsing raw output text. Click a tool
header to expand or collapse its output. `Ctrl-O` toggles details in bulk for
the current transcript. New tool calls start collapsed. A collapsed call shows
a short result under its header and an exact `… +N lines` counter for the rest.
Read, list and search calls show only the line count, shell and other calls
show up to two output lines, and edits show their addition and removal counts
with up to four changed lines. A failed call shows the first two lines of its
error. A one-line result is shown in place of a count. Expanding shows the
whole result. A finished edit shows its diff and leaves out the text the tool
printed, which stays visible when the edit fails. Any other tool that reports a
diff keeps its text.

#### Background commands of the agent

A `shell` command that outlives its tool call, because the model asked for that or the call
timed out, is shown with plain ACP tool-call updates and no extension
(`acp/runtime_shells.py`):

- The call's result has `rawOutput` but stays `in_progress`. Further `tool_call_update`s replace
  its content with the last 16 kB of output, and a final one sets `completed` or `failed`, also
  after the turn has ended. The transcript records only the result and the final update; a client
  that attaches gets the current output again. A subagent's command updates its child session.
- `SessionShells` polls the Harness job of each command (`shell._jobs.Job`, which is private) at
  growing intervals up to two seconds, and checks every ten seconds and before each model request
  whether the process still exists. Values of `Shell.secret_env` are masked.
- The end of a main agent's command is reported with the next model request (`ShellEndedPart`).
  When the session is idle it starts a turn, under the same rules as a background subagent's
  result: once per result, within the usage limits of the last prompt, and reported again if that
  turn's history is dropped. HRNS does this itself instead of using Harness's `ShellJobWatcher`,
  which would poll every job a second time and could not follow these rules. The end of a
  subagent's command is only shown.
- `/stop-shell <tool call or job ID>` is advertised like `/tell` and runs at once. The agent
  learns about a stopped command with its next turn, because the user did not ask it to react.
- Cancelling a turn leaves its background commands running. Closing the session or stopping the
  server stops them (SIGTERM, then SIGKILL after two seconds). They keep the local daemon alive.
  `hrns stop --force` and a crash leave them running: loading the session marks them as failed and
  tells the agent that they are no longer followed. A fork does the same for its copy.
- Workspaces that end with the run keep the old behavior: the call completes with the PID and log
  path. So do commands of the `start_command` tool, which has its own tools to check and stop.
- The TUI treats a `shell` call with a result that is still `in_progress` as a background command.
  It counts them in the status bar and derives the `/shells` rows from the transcripts, so a replay
  restores both.
The transcript tracks
the visible entry and byte offset through streaming, resize and expansion.
The wheel scrolls by rows, Page Up and Page Down move by the viewport height,
and follow mode is derived from position: any move that leaves the viewport at
the latest output resumes it, and a scroll, expansion or search that does not
move the viewport away from the tail never leaves it. A one-column
scrollbar sits in the composer's right-border column when rows overflow; its
thumb shows the visible share, lights up under the pointer, and a press or drag
on it moves the viewport, as OpenCode's scrollbar does. While the reader is
away from the tail, a centred, clickable `↓ Back to bottom` label takes a
reserved row above the composer, as in Codex. It reverses under the pointer,
names new activity, disappears once the transcript follows the tail again, and
`Esc` returns there when no turn is running.

The transcript and optional sidebar sit above a rounded, full-width composer
and a single-row status bar. Prompt and reply text share the composer's typing
column, including wrapped lines. The `User` and `Agent` labels share that
column. User prompts use the theme's surface background, and tool calls and
reasoning are indented within the transcript.
`/previous` and `/next` select earlier and later user prompts; no key chord is
bound to them, because terminals such as PyCharm's do not deliver `Alt`+arrow.
A selected prompt keeps the `↓ Back to bottom` label up even when the transcript
fits, as the way out of the selection. Incoming output stays below the selected
prompt or scrolled viewport and shows a footer notice until the reader returns
to the bottom or presses `Ctrl+End`.

Composer completion reads the draft. A slash in the first character starts a
command. Recognized names use the theme accent (or the agent-command color).
Partial and unknown names stay in the composer on Enter, including after one or
more `/queue` prefixes. Slashes elsewhere in a message are literal. Command
completion, argument suggestions, input hints, and command highlighting also
operate on the command after leading `/queue ` prefixes, while a `$token`
offers user-invocable skills from the agent's `hrns/skills` metadata. Suggestion
labels pad to the widest row so descriptions start on one column. `Tab` accepts
the selected row, Up and Down move the selection while it is open, and Escape
dismisses it before cancelling a turn.
On local native connections, `@` at the start of the token under the cursor
starts a file search in the active session workspace. A background walk indexes
regular files, respects ignore rules, and skips hidden entries and symlinks.
Up and Down browse the ranked paths. Tab or Enter replaces the active token
with an `@` reference to a workspace-relative path, quoting the path when
needed. The composer uses separate theme colors for recognized commands,
exact file matches, and user-invocable skill mentions.
The reference travels as ordinary prompt text so the agent can read the file on
demand. Remote sessions accept manually entered paths.
`/skills` uses the shared picker to browse the user-invocable catalog with Up and
Down. The detail area shows the selected skill's description and the directory
from its ACP `path` on local connections. Remote connections show a remote
source label. Enter inserts the `$id` mention into the composer for the next prompt.
Submitting a draft that names a catalog skill attaches the skill id and mention
span to the first text block's `_meta`, leaving the typed text unchanged for
the agent to expand. Paste, draft history and attachment staging stay shared;
native reads paths while the browser opens its file chooser.

The main composer collapses plain-text pastes over 1,000 characters into inline
`[Pasted Content N chars]` placeholders. Each placeholder is a single editing
unit with a byte range and its own payload stored in the draft and input
history. Send and `/queue` expand the placeholders in place before building the
ACP prompt. Command recognition uses the visible draft so a collapsed paste at
the start of a prompt stays literal.

`Ctrl-B` opens a sidebar with the connection identity, client I/O mode,
session title, model, mode, permission mode, usage, cost, local queue,
skills and recent activity. `Ctrl-O` expands tool details and the sidebar
records tool transitions and turn outcomes. Both frontends persist sidebar,
width, reasoning visibility, details default, and theme: native stores them under
`[tui]` in `config.toml` and the browser uses local storage. The activity sidebar is suppressed below 96 columns. The status
bar shows the connection and contextual keyboard hints. When space allows it
also shows the session, model, context usage, cost, effort and approvals.
In-progress states (running, cancelling, connecting, reconnecting, forking)
animate their status-bar label: a rotating half-circle replaces the dot and a
wave travels left to right through the word, capitalising the crest letter and
brightening the letters near it. `Waiting`, `Connected` and `Disconnected` stay
still, so a pause that needs the user reads differently. While the agent runs,
the label is a word from `STREAMING_WORDS` in `rust/src/app/status_words.rs`,
picked from the clock when a turn starts from idle and kept until it ends.
`App::status` keeps the literal `"Streaming"` because other code branches on
it. The native loop redraws on the 100 ms animation tick while such a state is
active.
Routine slash-command feedback appears in the status bar until the next
submission. Warnings, errors and command output can appear in the transcript.
`/theme`, `/settings`, and the `theme` page parameter expose theme settings.
Approval mode starts in Ask for each new session. `/permissions` and `/yolo`
change the current session only. When the agent advertises a `permissions`
select option in ACP `configOptions` (category `mode`), the server owns and
persists the mode per session (`StoredSession.permission_mode`) and enforces
`reads` (`read`, `search`, `think`) and `all` before requesting client
permission — so detached background sessions keep running unattended and only
enter `waiting` (`Needs input` in Agents view) while actually blocked on a
client permission request or `ask_user_question` elicitation. Changes via
`session/set_config_option` take effect starting from the next tool call. For
agents that do not advertise `permissions`, the TUI falls back to client-side
auto-approval and saves the mode on the device under a key derived from the
connection identity and session ID (native writes each entry atomically under
`$XDG_STATE_HOME/hrns/approvals/`, and the browser uses local storage in its current
origin; local daemon identity uses the session store instead of the daemon's
transient port). The built-in themes are `dark` and `light`.

The Ratatui transcript groups tool calls and reasoning between user and agent
messages. The default `off` mode shows one live, expandable line per block,
counting finished tools by type using their ACP kinds. The `less` mode shows
the latest two actions in the active block and collapses the block when it
finishes. Its heading keeps the action count and, for client-initiated live
turns, the elapsed time. The `on` mode shows actions inline.

Pending approvals and transcript notices stay visible. Both collapsed modes
retain actions for expansion and search. Bare `/details` opens a picker with
session choices (`on`, `less`, `off`) and saved defaults (`always-on`,
`always-less`, `always-off`). `/yolo` selects `off` for the current session.

ACP `plan_update` (`items` and `markdown`, with optional `path`) and `plan_removed`
notifications populate the Plan panel. Plans are tracked by `planId`, displaying
the most recently updated non-empty plan with completion counts, item status and
priority for checklists or formatted Markdown (with `path` in the header when set)
for Markdown plans. The first non-empty plan update for a session opens the Plan
panel, and removing all plans closes it unless manually opened via `/plan`.
`/plan` toggles the panel open or closed (`Esc` never closes it), and narrow
layouts render it as a drawer. Whenever the Plan panel is open, its footer shows
`PgUp/PgDn scroll · /plan toggle`; `PgUp`/`PgDn` scroll the plan (falling back
to the transcript when closed) while `Shift+↑`/`Shift+↓` scroll the transcript.

Form elicitation uses a question dock with a tab per field and a confirmation
view for multiple questions. Its height is based on wrapped terminal rows, and
when the available height is capped, the view follows the focused choice.
Harness choice fields and their `_text` companions share a tab and submit an
ordinary ACP form response.

The native client opens its local provider editor with `/providers` or
`/provider`. The popup owns add, edit, delete, and selection. `/login` uses the
explicit provider selection when present, then the active model's provider ID
from its ACP metadata. The picker is the fallback when neither resolves to a
local provider. Models and effort are ACP session
config options. The browser client and remote connections use ACP session
options to present the agent's available models. Agents that advertise the ACP
provider-routing capability expose their routes through `providers/list`,
`providers/set`, and `providers/disable`.

### ACP SDK pin and extension surface

The Rust client pins `agent-client-protocol = 5.4.0` (schema 1.19.0) and uses
the stable v1 types plus the unstable `session.compaction` and `plan` client
capabilities and the `unstable_llm_providers`, `unstable_plan_operations`,
`unstable_session_fork`, and `unstable_session_set_title` Cargo features. It sends
`clientCapabilities` (including `session.compaction` and `plan: {}`) and reads the
agent's `loadSession`, prompt, MCP and session capabilities at initialize. It handles
`session/update` for user, agent and thought chunks (including non-text blocks
as labels), tool calls and updates, `plan_update` (`items` and `markdown`) and
`plan_removed`, session titles, current mode, config
options, available commands, compaction updates (`compaction_update` and
`compaction_summary_chunk`) and usage with cost. It reads `_hrns/session/state`
as a notification and from the `session/new` or `session/load` `_meta`, along
with `hrns/skills`. It sends `hrns/skills` mentions on the first prompt text
block. It answers `session/request_permission`, `elicitation/create`, `fs/*` and
`terminal/*` through the active session stream, which is where the SDK routes
session-scoped requests. Provider methods and extension requests use the SDK's
untyped message type because the stable schema does not expose them.

The built-in server supplies session titles through `session_info_update`, accepts
client-set titles through `session/set_title` (`sessionCapabilities.title: {}`), and
advertises built-in (`/btw`, `/tell`, `/stop-shell`) and capability-declared slash commands through
`available_commands_update`.
In the TUI, non-colliding agent-advertised commands are invocable and completed
directly as `/<name>` with a dedicated `agent_command` theme color and `[agent]`
marker; local TUI commands always win on name collision, and `/agent <name>` lists
and invokes any advertised agent command (including overlaps).
The built-in `hrns` agent uses `Compaction` to add threshold-triggered compaction
and `/compact [focus]` to Pydantic AI Harness's `SummarizingCompaction`. Both
paths use Pydantic AI's public `compact_history` lifecycle to commit the rewrite
and track the retained tail. Harness adds
protocol-agnostic `CapabilityEvent`s (`CompactionStarted`, `CompactionSummaryChunkEvent`,
`CompactionCompleted`, `CompactionFailed`, `CompactionCancelled`), which `SessionRuntime`
translates into ACP `compaction_update` and `compaction_summary_chunk` updates
(falling back to a `[Context compacted]` agent message with the summary for v1 clients
that do not advertise `session.compaction`), refreshes the context usage gauge, and
renders as an expandable transcript banner with live spinner and summary.

Compaction updates carry only the standard ACP fields (`compactionId`, `status`,
`summary`, `error`) and no `_meta`, so any ACP client renders them the same way and the
TUI treats every agent's compaction alike. The client never infers compaction from the
`/compact` command name: slash commands are opaque prompt text in ACP, and a banner
appears only when the agent reports a compaction. ACP has no field for the trigger,
token counts, message counts or focus, so the banner has one label for automatic and
manual compaction. The TUI derives the token saving from the standard `usage_update`:
the context size last reported before a compaction first appears, and the one reported
directly after it completes, counted only while the banner is still the last transcript
entry. A replayed transcript has no usage history, so reloaded sessions show the banner
without numbers.

Compaction is announced when the summary run starts, not when its first output arrives.
Pydantic AI holds events emitted during `compact_history` in the run's event stream
until the hook returns, which is after the summary is written. The compaction events
therefore share the `CompactionLifecycleEvent` base, declared with
`dispatch="immediate"`, and are delivered through `on_event` listeners: one on the
turn's run for automatic compaction (which skips the same events when they later reach
their stream position), and one on the compaction-only run behind `/compact`.
`CompactionStarted` is emitted from a `before_run` hook on the summary agent
(`summarization_capabilities`), which only runs once the summarizer has found something
to summarize, so a `/compact` with nothing to compact produces only its notice and no
compaction update.
`hrns.server.capabilities.commands` and `hrns.server.capabilities.compaction` have no
`acp` or `hrns.server.acp` imports: `CommandContext` exposes protocol-agnostic helpers
(`emit(CapabilityEvent)`, `emit_text`, `replace_history`), and
ACP formatting (`available_command`, `update_compaction`) lives in
`hrns.server.acp.updates`. Capability slash commands skip mid-turn steering (queueing
behind an active turn), skip skill/subagent resolution when handled directly, keep the
raw `/<command>` `user_message_chunk` in the persisted transcript to match live ACP
rendering, and only require model readiness at admission when `SlashCommand.requires_model`
is set (letting model-free commands like `/status` succeed before a model is configured,
while commands that fall through to the agent validate model setup before running).
The built-in server omits `session/resume`.
`session/delete` returning `-32002` is treated as success. Listing defaults to
the current workspace.

### Terminal command workflows

`/connect` switches the active ACP transport. Native accepts a WebSocket URL
or `local` and an optional workspace. The browser accepts a WebSocket URL.
WebSocket connections use TLS outside loopback. Native startup bearer
credentials stay scoped to the startup endpoint. Switching creates a session;
prompts queued while the switch was pending are sent there. Native `wss://`
connections support HTTP CONNECT proxies selected from `HTTPS_PROXY`,
`HTTP_PROXY`, then `ALL_PROXY`, preferring the lowercase variant of each.
`NO_PROXY`/`no_proxy` and loopback endpoints bypass the proxy. Proxy URL
credentials are sent as Basic authentication on the plaintext HTTP connection
to the proxy. The ACP bearer token is sent only inside endpoint TLS.

`/agents`, `/sessions`, and Ctrl+G open the full-screen Agents view. The view
shows a session list and details for the selection. Escape or Ctrl+G returns to
the chat. The list groups sessions by workspace, ordered by each workspace's
latest session activity. Search filters paged ACP summaries by title, ID, and workspace.
The list always covers every accessible workspace.

The header carries one tab per connection profile: `local` (the built-in runtime), each
`[profile.<name>]` in the configuration document, and the chat's own connection when it
belongs to no saved profile (an ad-hoc `--server`, `--stdio` or `/connect` target, named by
host or program), in document order. A dot marks the chat's tab, a name shared by two tabs
is qualified by kind (`local (built-in)`, `local (profile)`), and a row too wide for the
terminal scrolls to keep the shown tab visible. Tab and Shift+Tab move between tabs. The
chat's tab lists through the chat connection while that connection is open or opening;
once it has closed, the tab browses like any other, so the profile's sessions stay
reachable. Any other tab immediately opens a separate,
list-only browsing connection (`acp::browse`): it initializes, reports list and activity
support, and answers `session/list` pages; it never opens a session and advertises no client
capability, so the agent asks it for nothing. Only one browsing connection exists at a time. It closes when the view closes or shows
another tab, so Escape returns to the unchanged chat. Ctrl-R in a browsed tab reopens its
connection; on the chat's tab it re-lists, moving the tab to a browsing connection when the
chat connection has closed and back once it is open again. Opening a session or creating one (Ctrl+N) in a browsed tab moves the chat
connection to that profile and makes it the connection a bare `hrns` reopens. Rename and
delete work only on the chat's tab; other tabs explain that a session must be opened there
first.

A launch that has not opened a session yet has no chat to show. When a connection attempt
ends in that state (the agent cannot be reached, or rejects `session/new` or `session/load`,
for example a sandbox server refusing the launch directory as workspace), the worker's
`SessionConnection` sends `Event::StartFailed` instead of `Error` and `Disconnected`. The
app then opens the Agents view on the chat's profile through a browsing connection and shows
the JSON-RPC error text in the view's notice line, not in the transcript. The user opens a
listed session, creates one with another workspace path (Ctrl+N), or moves to another tab.
This holds for every attempt until the first session opens, whichever target the launch
named; later failures are reported in the chat. Recovery uses only `initialize` and
`session/list` behind the agent's advertised `sessionCapabilities.list`, with no ACP
extension. The web client cannot browse, so it reports the failure in the chat.

The native client reads profiles from the same document the launcher does, re-reading the
profile names each time the view opens. It resolves a profile when its tab is shown or the
chat moves to it, on a thread of its own, because a keychain read may wait for the user; the
keyring cache is locked only to read or store an entry, so one pending prompt holds up no
other profile, a second lookup of a secret being read waits for that read's answer instead
of prompting again, and nothing waits for a pending read when the TUI quits. These threads
are named `profile-resolver`; the terminal's panic hook skips them, so a panic there becomes
an error in the transcript and leaves the screen intact. A connection change
(`/connect`, or opening a session on another tab) gets a request id. The terminal loop applies
the prepared endpoint only if it is still the latest request and no turn, fork or switch has
started meanwhile. A superseded request is dropped silently; a blocked one is dropped with a
warning. From the request until the new session is ready (or the change ends otherwise) the
prompt queue holds, and a prompt sent meanwhile joins the queue instead of going to the old
session; it is checked against the new connection's model setup when it is sent, not against
the old one's. While the change is being prepared the status keeps naming it. The connection
change keeps the queue, so those prompts go to the new connection once its session is ready,
or to the current one when the change fails, is blocked, or the stdio profile's workspace
cannot be entered. If the new connection itself closes before its session is ready, the
queue is cleared with a note, so the prompts never reach a session opened later elsewhere.
`/clear-queue` also cancels a change still being prepared, such as one waiting on an
unanswered keychain prompt. A lookup that fails
unexpectedly still answers, so a change never stays pending. All connection state (the active
target, the working directory of a stdio chat, `last_connection`) changes on that loop.
Parsing follows the launcher's `Profile` model: unknown keys and an unknown `transport` or
`client_io` are errors, text is trimmed, and `token`/`env` values resolve like
`secret_value` (literals, `env:VAR`, `keyring:service/account`; an empty value is none, so
an empty token sends no credentials). Successful keyring reads are kept for the life of the
process because macOS may ask permission for each read. Each profile table is read on its
own, so errors (a malformed table, a missing secret, an unreachable server) appear in that
tab only. A profile's `client_io`, `cwd`/`remote_cwd` and `model_options` apply when the
chat moves to it; the `local` tab uses `[tui].client_io` and `local_model_options`.
`/connect local` reconnects to the startup connection when it is local (the built-in runtime
or a stdio agent, under its own tab and identity), and opens the `local` tab's endpoint when
the terminal started on a remote server. Built-in-style stdio profiles (`hrns agent`, `-m hrns.server.runtime`)
are reached through the local endpoint, like the launcher.

The launcher tells the TUI what it cannot know on its own. `--connection` names the startup
connection's tab. `--builtin` is this installation's local-server command
(`python -m hrns.local_server`), so the `local` tab never depends on `hrns` being on `PATH`.
`--launch-cwd` is where the user ran `hrns`, the default directory of local tabs, since the
launcher moves into a stdio profile's directory before starting the TUI. The startup
profile's resolved `env` values that differ from the user's environment are passed as
`HRNS_TUI_STARTUP_ENV_<NAME>`, leaving the user's own variables untouched. At startup, before
any thread exists, the TUI moves those variables (non-UTF-8 values are reported, not passed)
and `HRNS_TUI_TOKEN` out of its environment and onto the startup target, so agents, servers
and MCP servers it starts for other profiles never inherit the startup profile's secrets or
overrides. Because that edit is only sound with a single thread, `hrns_tui::run` is an
`unsafe fn` that `main` calls first. `~` and `~user` in a profile's `cwd` expand like
`os.path.expanduser`, including the password-database fallback when `HOME` is unset, and a
remote workspace, from a profile or `/connect`, must be absolute by the platform's
`Path::is_absolute`. The web client has
no profiles; its Agents view shows only its own connection.

The chat connection's targets and worker loop live in `native/connect.rs`, profile reading in
`native/profiles.rs`, and the browsing worker in `native/browse.rs`. A browsed stdio agent
starts in its profile's working directory (checked first, so a missing directory is named as
such) and leads its own process group. Its last standard-error line is added to a connection
error. When browsing ends, the group, agent included, receives SIGTERM and, if any member is
still alive two seconds later, SIGKILL; the terminating thread holds and reaps the agent, so
its id stays reserved until then and no zombie outlives it; on Windows `taskkill /T` ends the tree from a thread that holds the
agent's handle. The TUI waits for these before it exits. A chat disconnect marks only the
chat's tab as disconnected, and a chat that moves to another profile while the view shows
the old or the new chat tab re-reads that tab, waiting for the new connection. On a Harness server the view refreshes
while open, showing running, waiting for input, and attached-elsewhere states.
Selecting a session loads it and releases the previous attachment. Native
WebSocket and browser clients reattach the previous session if the switch fails
and the server supports loading that session. Background
status is visible in this view. Ctrl+N opens an editable workspace path when the tab's
agent manages sessions, prefilled with the chat's workspace or the browsed profile's
default; otherwise it creates a session in that workspace directly.
Path completion matches local directories on local connections and known
workspace paths on remote connections. Delete confirms the selected session's
name and workspace before requesting deletion. Deleting the current session
opens a fresh session in its workspace. When quitting with only the current session active,
the native TUI offers to detach, close that session and quit, or stay. Quitting deletes the
current session when it never received a prompt, then sweeps its workspace for untitled sessions
that no client holds or runs.
Before switching or checking whether to quit, the terminal uses
`_hrns/session/flush` to let earlier prompt requests finish admission to the
server queue. The call returns before the prompts finish running.

The built-in terminal starts or joins one local server per configured SQLite
store. A detached Python process holds a per-store lock, binds a random loopback
port, and writes its endpoint and bearer token into a private runtime directory.
The launcher reads the normal configuration, checks the authenticated endpoint
before reuse, and starts the runtime in a separate process on a cold launch.
Endpoint discovery uses only the base Python package. The server owns
the runs independently of terminal connections. The local daemon shuts down
after five seconds without ACP clients, active or queued runs, or background work. `hrns stop`
requests shutdown over authenticated loopback HTTP. Shutdown disconnects
clients, cancels unfinished runs through the ACP server lifecycle, and releases
the store lock. The daemon publishes its PID and creation time while holding
the store lock. `hrns stop --force` verifies that process identity and terminates
it directly, bypassing HTTP and graceful cleanup. The CLI removes stale daemon
metadata once it acquires the store lock. `hrns clean` takes the same lock before
removing session files.
The packaged WebSocket servers accept ACP messages up to 64 MiB on the wire
and report oversized messages with WebSocket close code 1009. The packaged `hrns serve`
command accepts session workspaces within its configured `--cwd` root.

`/models` searches the advertised model choices and marks the current model.
In the built-in terminal session, submitting a draft before model setup opens
the provider picker. The composer restores the draft after provider editing,
and Enter submits it once a model is ready. The ACP prompt endpoint rejects
missing setup and reports credential errors to clients.
The reasoning picker opens after model selection when the agent advertises
effort choices. The composer completes `/model` and `/effort` arguments from
the current ACP config options, and offers built-in options for `/theme`,
`/permissions` and `/provider`. The status bar's model field shows the active
model or the selected provider ID while its model is unavailable or switching.
The status bar also shows the session's reasoning effort and the client's
current approval mode.

Tool entries follow Claude Code's layout. The header writes the whole call as
`Name(arguments)`, and the result hangs under a `⎿` corner, without section
headings or a gutter. Built-in tools have short names (`Read`, `Search`,
`Bash`, `Edit`, `Write`, `Python`, `Agent`, `Plan`) and write their arguments
compactly, such as `Search("ToolState" in rust/src · glob *.rs)`. Any other
tool keeps its own name and lists its input as `key: value` pairs. An agent
that sends no tool name is shown by its title, with its input listed on
expansion. Arguments are never repeated below the header. A header that is
long or spans lines is cut to one line while collapsed and shown in full,
wrapped between arguments, on expansion. Argument content that does not fit a
header, such as a `run_code` script, a plan's steps or a question list, appears
above the result on expansion. JSON output is syntax-highlighted. It is put on
one line when short and pretty-printed when long, where a long value previews
as the start of its one-line form. Output that reformatting would alter beyond
whitespace, such as an integer too large to keep exactly, is shown as the tool
wrote it. A `run_code` result shows what the script printed, followed by the
value it returned, without Code Mode's `output` and `result` wrapper. The
approval prompt uses the same layout and always shows the full call with its
complete diff or script. The shell's exit record supplies the failure status
when available, and a non-zero exit code leads the result.
Reasoning headers are always visible. Click a header to
expand or collapse its text. `/thoughts` controls whether new reasoning streams
expanded; switching it off collapses existing reasoning blocks. The transcript
uses titled panels for command output such as `/help` and `/settings`.

## ACP dependency

Both the client and server extras require the stable 1.x `agent-client-protocol`
SDK (`>=1.0.0,<2`), which provides the full ACP v1 method table, including
`session/delete`.
`hrns` implements the adapter itself in `hrns_slim/hrns/server/acp/`, derived from the design
of `pydantic-ai-harness`'s experimental ACP adapter but targeting ACP 1.x directly.
Stdio and WebSocket connections select an ACP version on `initialize`. The ACP v2
schema and bridge load only when a client selects v2, so the daemon starts and
serves native v1 clients without loading them.

`pydantic-ai-harness`'s `[acp]` extra still declares `agent-client-protocol<0.12`,
so `hrns` depends on the base package and declares ACP directly; the extra
contributes only that one dependency. Harness is still used for the coding
capabilities (`Coder`, `FileSystem`), not for ACP. Remove the split once harness
supports 1.x.

The adapter implements the complete `acp.Agent` protocol. `session/list` and
`session/delete` are backed by `ListableSessionStore`/`DeletableSessionStore`, and
`providers/*` plus the `model` and setting config options are backed by a `ModelResolver`
the caller supplies. MCP-over-ACP is opt-in through attachment configuration; NES is unsupported.
ACP's own `fs/*` and `terminal/*` are the same kind of opt-in: the client's
`client_io` only advertises them, and an agent installs `acp_filesystem` /
`acp_terminal` through `attachment_config` to expose `read_file`, `write_file`, and
`run_command`. `examples/fastapi_app.py` wires both; the default `hrns agent` does
not, so its `Coder` works on the server workspace instead of the client's.

## Code Mode

The built-in HRNS server advertises the independent ACP `code_mode` select option.
`code_mode = true` in its configuration, or `HRNS_CODE_MODE=true`, sets the initial
value for new sessions. The session snapshot saves its own value. A resumed or
forked session takes the saved value, and each turn captures it once for the
main agent and its delegates. An embedding can opt into this setting with
`AcpSessionConfig.code_mode_default`.

In the TUI, `/code-mode` opens a picker (or accepts `on`, `off`, `always-on`, or
`always-off`). `on` and `off` change only the current session for the next turn;
`always-on` and `always-off` also persist top-level `code_mode = true|false` in
`config.toml` (native TUI only). On new sessions, the native TUI reads `code_mode`
from `config.toml` when present and applies it through the advertised ACP option
before the session is ready for prompts; when unset in `config.toml`, the agent's
own default stands. Loaded and forked sessions use their stored values. The status
bar shows the session's confirmed Code Mode state.

The Pydantic AI Harness `CodeMode` capability exposes task tools through `run_code`,
including file reads and edits, shell commands, MCP tools, planning, and delegation.
`ask_user_question`, `load_capability`, and `search_tools` stay directly callable.
Tools whose sandbox names collide with Python builtins also stay directly callable.
Pydantic AI Harness also keeps provider-native tools and framework-required direct
tools outside the script. The Monty sandbox uses the Harness defaults, including
its run-scoped REPL and execution limits. MCP tool names include a namespace derived
from the server declaration so remembered approvals distinguish MCP servers.
Client-served MCP tools use a fresh namespace on attachment because their
server IDs are local to the connection.

HRNS resolves approvals from within a script through the same ACP
`session/request_permission` interaction it uses for direct calls. The approval
continues to identify a specific tool call and its arguments. The script and its
tool updates use standard ACP fields. A completed nested call keeps its status
if a later statement makes the script fail. `hrns/code_mode/call` optionally associates
a nested invocation with its script and inferred source ranges for direct calls.
Harness 0.80 does not pass Monty's runtime source range to approval hooks.
The TUI resolves the parent script from the tool-call update for the same ACP
session. The approval view shows the numbered source and the pending invocation
in independently scrollable panes. It highlights every candidate when several
direct calls match the pending tool and indicates when the source is unavailable
or truncated by the transport. In a short terminal it reserves room for tool
details and requires a visible tool preview before confirming Allow. The approval
stays scoped to the nested invocation ID.

## Saved workflows

The built-in agent and local daemon expose `create_workflow`, `list_workflows`,
`run_workflow`, `replace_workflow`, and `delete_workflow` with Code Mode on or off.
The default SQLite catalog is `workflows.db` beside the configured session database
and is shared across workspaces. Embeddings can add the `Workflows` capability
with their own path and a `principal` callback. The callback receives the
authenticated principal that submitted the turn and returns a stable catalog key.
Returning `None` selects the shared catalog. A turn retains its principal while
queued and through approval continuations.

Each definition contains a name, description, object JSON Schema, script, and
required tool names. Listing can also read a named definition's source. Listing and
source reads are available without approval by default. Create, run, replace, and
delete follow the session approval policy. Running requires the revision returned by
the catalog, so an approval for one definition cannot execute a replacement.

The capability advertises `/workflows` through ACP `available_commands_update`.
The command reads the same scoped catalog and returns names and descriptions as
standard agent message text without calling the model. The user can then ask the
agent to run a workflow by name in a regular prompt. Listing and invocation
responses, and approvals for tools called by a workflow, use standard ACP fields.

Each invocation validates the inputs and checks that every declared tool is callable
by the current agent. The script starts in a fresh Monty sandbox with arguments in
the `inputs` dictionary. Only the declared tools are exposed. A tool call uses the
calling session's workspace and the same dispatch, approvals, and delegation as Code
Mode. The sandbox returns the final expression. Workflow tools stay direct and
workflow invocations cannot nest.

## ACP runtime conformance tests

Run `just test` from the repository root. The suite uses pytest with pytest-asyncio
in auto mode. Each stdio test gets its own event loop, subprocess, and workspace
through a function-scoped fixture. The fixture launches the production ACP stdio
server with a deterministic model and a temporary session store. Tests use the
shared JSON-RPC peer to inspect messages directly on the wire. The `test_v1*.py`
modules and v1 request helpers describe version-specific behavior. Assertions cite the
[ACP v1 specification](https://agentclientprotocol.com/protocol/v1/overview) and the
applicable [ACP RFDs](https://agentclientprotocol.com/rfds/about). The conformance
baseline was reviewed against [ACP revision 69b215b](https://github.com/agentclientprotocol/agent-client-protocol/tree/69b215b69a45d4fad91a767aefe0cd3cbda7b8bb/docs).

## Built-in coding agent

`build_agent()` uses `Coder(sub_agents=False)` by default. The ACP prompt
runtime handles deferred tool approvals for the parent run, and the delegated
run has no way to request those approvals. Callers can supply a custom
`Coder` when they manage delegation and approvals themselves.

Built-in shell commands use the hrns host workspace. At agent construction, hrns passes a
snapshot of its process environment to the workspace capability, or just the named variables
when `[workspace].inherit_env` is configured. The platform backend adds its normal startup
variables in either case. The setting does not affect client-owned ACP terminals or change
the hrns process environment. Workspace capability representations redact inherited values.
The unauthenticated `hrns serve` CLI refuses to bind to anything other than a loopback IP
address unless the operator has explicitly configured `inherit_env` (including `[]`).

The harness shares the workspace command environment with its detached shell supervisor.
The limitation and upstream follow-up are tracked in [MAINTENANCE.md](MAINTENANCE.md#detached-shell-supervisor-environment).

The built-in agent saves tool results that reach the upstream 10,000-character
threshold under `.pydantic-ai-harness/tool-output` in its workspace. The spill
hook runs before `Coder` truncates results. The model receives a preview and can
search or page through the saved result with `grep_tool_result` and
`read_tool_result`, including byte-range reads. `prune_tool_result` lets the
model replace a result from the previous step with a shorter summary in its
history. These tools run without an approval prompt. `Coder` continues to
clear older results when estimated context usage reaches its threshold.

## Server-owned sessions

`AcpServer` (`server/acp/host.py`) owns factory-only registrations. A factory runs
once for each new/restored live session, receives `SessionContext(agent_id,
session_id, cwd)`, and returns an `AbstractAgent` directly or through an awaitable.
The registration assigns new session IDs before invoking the factory; restoration
uses the stored ID and cwd. The registration validates cwd before running the agent
factory and `session_config`; both setup hooks also wait for store authorization.
By default the registration resolves the host directory and checks `workspace_root`.
Sandbox registrations instead provide a side-effect-free `cwd_validator` that checks
confinement in the workspace namespace and a `session_config` that returns a custom
backend or ref. hrns keeps an accepted sandbox path verbatim and requires an exact
match on ACP reconnect. These rules apply to new, restored, and forked sessions.
See [ACP workspace paths](MAINTENANCE.md#acp-workspace-paths) for release checks.
`RegisteredAgent` provides typed session
handles; each `Session` owns its agent runtime, shared FIFO, turn handles, history,
configuration, and pending decisions. Registration freezes at startup. Explicit
`async with server` owns shutdown: reject new work, cancel/join active work, resolve
queued handles, close attachment delivery and observers.

`SessionContext`/`AcpSessionConfig` configure server dependencies, capabilities,
toolsets, and workspace once, without a client. `AcpSession`/`AcpAttachmentConfig`
configure only connection-owned toolsets on each ACP attachment. The wire adapter
in `acp/adapter.py` delegates to the session runtime in `acp/runtime.py`; stdio,
network ACP, and programmatic submission use this same execution path.

`server.mount_acp(app, prefix=...)` mounts `WS {prefix}/{agent_id}`. There is one
active ACP attachment per session. Its owner may reload and replay on the same
connection; another connection remains rejected. Reload serializes attachment setup
and retires the old delivery task before replay, retaining the owner's connection generation
and pending interaction requests while refreshing its declared toolsets. Load reuses a live session or restores it once
under the registration lock, checking the attachment cwd before initializing a cold
session. It installs a delivery queue before replaying completed/current-turn updates.
ACP client I/O is not performed under the registration lock. Disconnect removes the attachment, documents, and
client toolsets; accepted work survives. Close explicitly cancels and closes the
session. The default store is separate per registration; the same store instance
cannot be registered twice. Shared persistence requires explicit agent partitions.

`Session.submit()` queues a separate turn. `Session.steer()` and existing ACP
`session/prompt` requests join an active turn at the next model request. A per-run
`Hooks.before_node_run` hook forwards pending content before `ModelRequestNode`
through Pydantic AI's native `RunContext.enqueue()` with its default `asap`
priority. Ongoing tools finish before that boundary; native delivery stamps and
persists the injected messages. Consumed steering handles share the active turn's
result, usage, cancellation, or error.
Messages left unconsumed at normal turn completion become separate follow-ups ahead of
explicitly queued work. Cancelling or failing the active turn also cancels any unconsumed
steering messages (leaving explicitly queued turns intact). Idle steering starts a
normal turn.

The runtime unconditionally echoes `user_message_chunk` (with a per-prompt `messageId`)
when a prompt starts executing or a steering message is injected at `ModelRequestNode`,
satisfying ACP v2's live-echo requirement and keeping v1 live transcripts chronologically
aligned with persisted history. `initialize` advertises `_meta["hrns/prompt/echo"]: true`,
and v1 `PromptResponse` carries `_meta["hrns/prompt/messageId"]` (which the v2 bridge
surfaces directly as `PromptResponse.messageId`). When connected to an agent that
advertises `hrns/prompt/echo`, the TUI holds sent messages in a `Pending` section of the
strip above the composer (distinct from locally `/queue`d items) until the echoed
`user_message_chunk` lands in the transcript, drops notice-only command entries cleanly
when their `PromptResponse` arrives without an echo, restores unconsumed pending prompts
and attachments back into the composer on `Esc` cancel, and clears pending state on
error/disconnect/session switch. Third-party ACP v1 agents that do not advertise
`hrns/prompt/echo` fall back to immediate local insertion.

Cancelling an awaiter never cancels execution. Cancellation waits for the active
turn to settle (cancelling unconsumed steering messages alongside it), and the worker
starts separate queued turns after cancellation or an error. Python provides inspection
and clearing for separate queued turns.
Accepted prompts survive disconnect, their JSON-RPC associations do not, and no
reconnect resubmits them. The TUI sends concurrent prompts without cancelling
earlier request workers. `/queue <message>` holds a follow-up and staged attachments
in the TUI until idle. A bounded preview above the composer shows pending and queued
message text in distinct sections until each prompt is inserted or submitted. `/edit-queue` or
`Shift+Left` from an empty composer moves the last locally queued message and its
attachments into a `/queue` draft for editing.

`RegisteredAgent.cancel_session(session_id)` resolves a session through `get_session`
and delegates to `Session.cancel()`. It shares lookup/restoration and unknown-ID
errors with `get_session` and cancels the active turn. Any pending prompt can
start in the same session as soon as the active turn settles.

`RegisteredAgent.close_session(session_id)` resolves through `get_session` and
delegates to `Session.close()`, sharing its lookup/restoration and unknown-ID errors.
Closing cancels active work, clears queued prompts, detaches delivery, closes observers,
and removes the live session and view. Stored history remains available for restoration.

`interactions.py` retains unanswered decisions while disconnected, reissues after
attachment replay, and ignores responses from departed generations. A connected
client without form support gets the existing unavailable-question result. Client
toolsets are selected through upstream `DynamicToolset` at each model step;
`AttachmentToolset` rejects dispatch against an old attachment. An uncertain lost
result is reported rather than automatically replaying side effects. Provider
resolver mutations apply to the registration and notify every affected live session.
A resolver instance cannot be reused by two registrations.

Initialize advertises `_meta["hrns/session/state"]`. Load metadata and the
`_hrns/session/state` notification carry revision, active turn, running/waiting/idle,
last outcome, and last usage. The existing client uses them for server-started turns
and suppresses duplicate lifecycle events from its own prompt response. They do not
expose queue management. Successful close/delete clears that session's client revision
and active-turn caches, so restoring its saved state can begin a new revision sequence.

Listable registrations advertise `_meta["hrns/session/activity"]`. Every result
in `session/list` carries the same key in its own metadata with `status`
(`idle`, `running`, or `waiting`) and `attachedElsewhere` relative to the caller.
The adapter combines live state only with sessions returned by the principal's
store query. The native TUI consults the same metadata when deciding whether
quitting requires a choice.

## Read-only AG-UI

`HrnsServer(AcpServer)` composes `server/ag_ui.py` observation with the native runtime.
The base server has no AG-UI imports. The `ag-ui` extra installs Pydantic AI's public
AG-UI APIs (minimum 2.57.0, exercised offline at that version).

`mount_ag_ui` independently mounts GET snapshot and SSE routes under
`{prefix}/{agent_id}/sessions/{session_id}`. They observe resident sessions and never
start execution. HTTP and WebSocket admission use the same `HTTPConnection` callback
contract; AG-UI handlers accept `HTTPConnection` for authentication. Read-only semantics are
application/OpenAPI metadata, not an invented AG-UI capability; mutations return 405.

Authentication resolves an application-owned principal once per ACP connection and
once per AG-UI HTTP request. Session access and visibility belong to the registration's
store: `create`, `load`, `list_sessions`, and `delete` receive the principal directly.
`AcpServer[PrincipalT]`, registrations, adapters, and `SessionStore[PrincipalT]`
preserve its type. Store inputs use `PrincipalT | None` to model anonymous admission;
authentication returns `PrincipalT | None`, with `None` rejecting a configured callback.
The runtime depends only on the trusted `SessionPersistence.save` protocol.
`load` also receives a `SessionAccess` operation, allowing separate permissions for
loading, prompting, cancellation, settings, deletion, document changes, and observation.
It runs before resident-session lookup as well as restoration, so the in-memory cache
cannot bypass the application's permissions. Session creation passes the assigned ID,
resolved cwd, and principal to `store.create` before invoking the agent factory.

Listing delegates to the principal-aware store, which filters before pagination and
returns its own cursor. Harness performs no per-result authorization pass. `save` is
trusted runtime persistence without a caller principal: accepted work and persistence
outlive ACP connections. Direct Python session handles are trusted server objects;
registration creation/lookup and explicit ACP adapters can supply a principal. Stdio
also accepts a host-provided principal. The default in-memory store permits access
for every principal; ownership, roles, and database queries belong to the application.

A store `PermissionError` returns Harness ACP error -32003 or HTTP 403. Returning
`None` from `load` hides a session as unavailable (ACP invalid parameters / HTTP 404).
Failed HTTP authentication returns 401. The ACP WebSocket refuses an upgrade with an
HTTP status rather than a pre-accept close, because ASGI servers report every such close
as 403 and clients could not tell the causes apart: 401 for failed authentication, 404
for an unknown agent id, and 503 when the server is not running or the local daemon is
shutting down. Denial responses omit exception details. Permissions are checked
when each operation is accepted; accepted prompts and open observation streams continue
if permissions later change. Unsupported operations stay unsupported, and provider
routing retains registration scope. See `docs/runtime/auth-and-stores.md` for the public contract.

Each native run passes through one `AGUIEventStream` converter and encoder, with
server-assigned conversation/native-run IDs. Its native events also feed ACP.
Deferred decisions split a turn into native runs; session-level `STATE_SNAPSHOT`
reports waiting without claiming application-turn completion. No request adapter or
`RunAgentInput` is mounted.

A join atomically captures the current-run converted prefix and installs its live
queue on the event loop. Each native run starts with `RUN_STARTED`, then its message
baseline and session state, followed by converted events. The final reconciled message
snapshot precedes `RUN_FINISHED` or `RUN_ERROR`; no snapshots escape that run boundary.
Active subscribers replay this same sequence before reading their live queue. Idle
joins receive messages and state within a short observation-only `RUN_STARTED` /
`RUN_FINISHED` envelope with a fresh run ID. Idle state updates use the same envelopes;
these protocol runs hydrate observers and never execute an agent.

History conversion uses `AGUIAdapter.dump_messages`. Observer-only response-order
and tool-call identity tables reconcile live IDs with dumped messages. Display
history includes cancelled turns. On cancellation, the ACP runtime commits the
available model messages and transcript before the next turn starts. Pydantic AI
repairs dangling tool calls with interrupted outcomes, and a runtime notice tells
the next model that the preceding turn was interrupted. The transcript
replays the output streamed up to cancellation and closes outstanding calls using
the ACP `failed` status with an explanation.

The current native-run encoded prefix grows with event volume and is released at
completion. Subscriber queues hold 256 events; overflow closes the subscription for
snapshot/replay reconnect instead of dropping deltas or blocking execution. ACP delivery uses a separate queue of transcript-update references. Idle SSE emits keep-alive comments.
Server/session shutdown closes subscribers and pending deliveries.

Deployment is one process/worker per runtime. Stores may recover committed state
after restart. Live tasks, queues, pending decisions, live updates from turns
that have yet to settle, and subscriptions are process-local. Cross-worker
ownership/fan-out is outside this API.

## MCP over ACP

`hrns_slim/hrns/shared/acp_mcp/` implements the stateless MCP-over-ACP binding for MCP
2026-07-28. It targets the current ACP RFD, not the Python SDK's older
`mcp/connect` / `connectionId` prototype: every `mcp/message` carries a
`serverId` and a logical `requestId`, and each request carries its MCP version
and client capabilities in inner `_meta`. The binding is standard ACP; no
`_hrns/*` extension is used.

The module has two roles. `McpOverAcpProvider` is the client side: it owns
`serverId` registrations, validates envelopes and inner metadata, dispatches
requests, tracks active IDs, maps inner MCP errors to the response carrier and
binding failures to outer ACP errors, and forwards request-scoped
notifications. `McpOverAcpCaller` is the agent side: it sends requests, adds
the required per-request metadata, routes notifications by `(serverId,
requestId)`, and turns cancellation into `$/cancel_request`.
`from_mcp_server` adapts an official `mcp` SDK server (`MCPServer` or the
low-level `Server`) through `mcp.server.runner.serve_one`, so the MCP SDK owns
discovery, capability checks, tool/resource/prompt handlers, and
input-required results.

`agent-client-protocol` 1.1+ exposes the stateless `mcp/message` request and
notification surface natively (`Client.mcp_message`, `Agent.notify_mcp`,
`AgentSideConnection.mcp_message`, `ClientSideConnection.notify_mcp`).
`router.py` adapts those public SDK methods to `AcpChannel` and converts
`McpOutcome` values to SDK response models (`outcome_to_sdk`) without touching
private connection or router internals.

The Python headless client's `ClientMcpProvider` reads enabled `[mcp]` servers,
launches the stdio command or connects to the HTTP/SSE URL,
and serves the upstream session through `from_mcp_server`; the client includes
the resulting declarations in `session/new`. On the agent, `acp_mcp_toolsets`
turns every client declaration into an ordinary `MCPToolset`: standard
stdio/HTTP/SSE entries connect directly, while `type: "acp"` entries use
`AcpMcpClientTransport` over the session's caller. `hrns agent` installs that
attachment config and advertises `mcpCapabilities.acp`.

Upstream revision is best-effort, not a second supported binding.
`build_client` connects with `mode="auto"`, so FastMCP probes
`server/discover` and falls back to the `initialize` handshake; a
handshake-era upstream keeps working for the methods the proxy translates.
The proxy mirrors the upstream's advertised capabilities, so a server without
resources, prompts, or completions is not advertised with them downstream, and
the negotiated revision is logged (legacy with a warning). Reverse requests
(`sampling/createMessage`, `elicitation/create`, `roots/list`) are not
bridged: they are not advertised, and the MCP SDK answers them with
`INVALID_REQUEST` because MCP 2026-07-28 replaced them with MRTR.

The client asks for consent before starting a server and including its declaration
in session setup. The native TUI shows allow once, allow for the connection,
always allow, and deny in a vertical list. Up and Down move the highlight,
Enter confirms the highlighted choice, and Escape denies. The first choice is
allow once. The headless client (`hrns run`) uses only servers configured with
`always_allow = true`.


Binding internals and subscription requirements are documented in
`docs/runtime/mcp-internals.md`; remaining work is tracked in `TODO.md`.

## ACP models and provider configuration

One object answers everything ACP asks about models: `ModelResolver`
(`hrns_slim/hrns/server/acp/models.py`). ACP has no model methods — models are a session config
option — and provider routing is three methods that reroute them, so the two live
together. `list_models()` supplies the `model` option and the ids a client may select,
`resolve()` turns a selection into a runnable model and the settings that choice needs,
and `list_providers()`/`set_provider()`/`disable_provider()` back `providers/list`,
`providers/set`, and `providers/disable`. `resolve` reads the same state `set_provider`
writes; a resolver that did not would make a configured route a lie. `ResolvedModel`
carries the model plus model settings because client-supplied headers reach a request as
`extra_headers` rather than provider constructor arguments.

The adapter advertises both the model option and the `providers` capability exactly when a
resolver is supplied. `ProviderModelResolver` is the base a resolver subclasses: it owns
the provider state (`InMemoryProviderRegistry`) and implements `resolve` so the model's own
provider config is what builds it, leaving `list_models` and `build_model` to the subclass.
`RuntimeModelResolver` in `hrns agent` seeds it from the TOML provider entries, derives model
ids from `settings.model_targets()`, and raises `ProviderDisabled` instead of silently
falling back to a configured endpoint.

The ACP `model` config option carries `category: "model"` and groups models by
provider using standard `SessionConfigSelectGroup` entries (including empty groups for
configured providers that currently advertise no models). The native client also
advertises `clientCapabilities.session.configOptions.boolean: {}` during `initialize`
so agents may expose boolean config options alongside selects.

The built-in agent advertises `hrns/providers/manage` and exposes configured
provider sign-ins via standard ACP `initialize.authMethods` (`<provider>:<method>`).
The native client enables `_hrns/providers/list`, `_hrns/providers/save`, and
`_hrns/providers/remove` for persistent local TOML provider CRUD. API-key entry uses
`AuthMethod::Terminal` (`--terminal-login <id>`) with hidden input. Clients without
terminal support can use `hrns login <provider>` on the agent host. Copilot
device flow and Codex OAuth use request-scoped `elicitation.url` with
`elicitation/complete`. AWS SSO uses terminal authentication when the client
advertises `clientCapabilities.auth.terminal`, with server-side execution
available otherwise. The native client reconnects after terminal sign-in, and
the local daemon drops cached API-key lookups on a new connection so it reads
any replacement keys from the OS keyring. Saving provider settings and
authenticating are separate operations.
`ModelResolver`, `SettingOption`, `ModelChoice`, `ResolvedModel`,
`ModelSetupError`, and provider registry types (`ProviderDisabled`,
`ProviderRegistry`, `InMemoryProviderRegistry`) live under `hrns.server.models`
and `hrns.server.providers` so server capabilities do not depend on
`hrns.server.acp`.
The built-in agent caches live Copilot and Codex catalogs in the local session
database (scoped to the active configuration file, provider entry, provider type,
and base URL) so startup serves cached models immediately without blocking on
network I/O. On every local start it still refreshes those live catalogs in the
background, updates the cache, and pushes `ConfigOptionUpdate` notifications to
open sessions if the advertised options change; a failed refresh keeps the cached
catalog in place, and editing a provider's type/base URL or removing the entry
invalidates its cache row. If a prompt targets a live-catalog provider whose
cache is still cold while the initial refresh is in flight, the runtime awaits
that provider's refresh before resolving the model. `--env-only` and `--catalog`
bypass the SQLite cache and fetch live catalogs synchronously. For Copilot it
keeps each model's Chat Completions or Responses endpoint in memory for its
provider entry; for Codex it keeps selectable model IDs in catalog priority order
alongside configured custom IDs. Provider SDKs (`anthropic`, `openai`, `botocore`)
and MCP client/server transports (`mcp`, `fastmcp`) are imported lazily so daemon
startup only pays for providers and MCP servers that are actually used. The model
picker reads the `model` option's `SessionConfigSelectGroup` entries to build provider
tabs (switched with Tab and Shift+Tab) and steps through any advertised `model_config`
options and then `thought_level` after selecting a model.
The ACP runtime reports the latest provider-supplied reasoning token count at
model-response boundaries, including when the model's context window is unknown.
The built-in agent remembers explicit model selections in its local session
database, scoped to the active configuration file and provider entry. Fresh sessions
prefer the most recent explicit selection when it is available. Saved sessions
restore their own model, and environment model overrides govern startup. For each
provider entry, ACP advertises the last available explicit selection, the configured
model for that entry, or the first catalog choice, in that order of preference.
The TUI activates the preferred model for the session when selecting a provider and after sign-in,
using `session/set_config_option` with `hrns/model/automatic` metadata to preserve
explicit preferences. The TUI keeps drafts and queued prompts from sending while a
model switch is pending or the selected provider has no usable active model.

The built-in agent uses Pydantic AI's `RetryOnModelErrors` for connection
failures. The capability defaults to three attempts per model request and retries
a streamed request only before output reaches the client.
When a prompt ends with Pydantic AI's `ModelConnectionError`, the session saves
the captured history, including completed tool results, and the visible transcript.
The next prompt is added as a new user message to that history. The ACP adapter
returns a short provider connection message and logs the exception with the session ID.

API keys and Copilot tokens are stored in the OS keyring. The Codex provider
loads and saves its rotating credentials through the same keyring. Accounts
are scoped to the provider entry, type, and base URL. A login attempt runs in
the runtime and exposes progress and public browser or device instructions to
the client. Bedrock uses boto3's credential chain and the AWS CLI's SSO cache.

### Remote provider API-key sign-in

A FastAPI host can pass an `ApiKeyLogin` policy and an authenticator to
`AcpServer.mount_acp()`. The policy lists eligible providers for a principal
and agent, and saves the submitted key using the host's credential store.
The authenticator runs on both the ACP WebSocket and the HTTPS request.
The unauthenticated `hrns serve` command does not enable this flow.

The native TUI opts in with `clientCapabilities._meta["hrns/providers/api-key-login"]: true`
when connected over WSS with bearer authentication. Eligible auth descriptors include
`_meta["hrns/providers/api-key-login"]` with `providerId` and an absolute URL path.
The client joins the path to the HTTPS origin of the configured WSS endpoint and rejects
a different origin or a redirect. ACP carries endpoint discovery only.
The TUI masks input and sends `{"providerId": "...", "apiKey": "..."}` in the
HTTPS POST body with the same bearer authentication used for the WebSocket.
The server rechecks provider access and calls the host's storage policy.
HTTP 204 means the key was saved. The TUI reconnects to refresh the agent's state
after a successful update from an open session. Credential entry keeps input focus
while other ACP prompts are queued, and a connection interruption discards any
unsubmitted key. Provider discovery during initialization is bounded and fails
independently of the ACP connection.

## Session settings

Settings are the same object's second surface, because they have the same owner as models
and routing. `list_options(model_id)` advertises the non-model options a deployment allows
for a model — the shipped effort ladder is a `thought_level` select built by
`RuntimeModelResolver` — and `resolve_settings(model_id, setting_selections)` turns session
selections into a `ModelSettings` **delta**. The adapter merges that delta over
`ResolvedModel.settings` and the agent's own settings on every model request: passing a
callable `model_settings` is what lets `session/set_config_option` land on the next request
of a running turn. A model change or a route change that alters the available options takes
effect with the next model resolution. The delta shape also keeps the client out of
credential-bearing keys such as `extra_headers`, which routing uses.

Selections live in `SessionState.setting_selections`, are persisted in `StoredSession`, and
are revalidated whenever the model or a provider route changes; a value that disappeared is
dropped so the option falls back to its `default`. `providers/set` and `providers/disable`
snapshot the options before mutating resolver state and send `config_option_update` to any
resident session whose list changed, because nothing else tells such a client its choices
shrank.

`hrns agent` intersects its `[thinking]` policy with verified effort settings for the
effective provider route and model. Copilot supplies its effort levels through
`capabilities.supports.reasoning_effort` on the authenticated model catalog. Native routes use
provider-specific levels and Pydantic AI settings so the selected effort reaches the
provider with its intended value. Pydantic AI's unified thinking setting can map
different input levels to the same provider value. Routes without verified levels use the provider
default. The same allowed values drive advertisement and validation. An explicit
session choice takes precedence over `[model_settings].thinking`, and the adapter
validates the effective setting before inference.

The terminal saves selected reasoning effort (`thought_level`) and model configuration
(`model_config`) options in `[local_model_options.<model>]` for Local mode and
`[profile.<name>.model_options.<model>]` for named connections. Each model key is the
model id advertised by the agent, such as `"work-openai:gpt-5.2"` for the built-in
runtime, and each inner key is the ACP config option id (such as `effort` or
`context_window`). The terminal restores saved values through ACP after creating a session
or switching models if the agent still offers each value. Switching to a different model on
the built-in server clears session setting selections so options reset to the new model's
defaults before saved preferences are applied. Loaded sessions retain their stored ACP
selections, and external agents supply the session's defaults when there is no applicable
saved preference. The Python launcher supplies the resolved profile and its configuration
file to the native client via `--model-options-profile`. Rust updates the profile's TOML
table after a successful ACP option response. An in-app switch to a different transport
has no saved profile.

## Usage reporting

Two channels carry usage, and they answer different questions. `PromptResponse.usage`
is per-turn token totals — the protocol has no field there for a context percentage or a
price, because `acp.schema.Usage` is tokens only. The context gauge is
`session/update` `usage_update`, whose `used` and `size` the native client renders
as `ctx 12000/200000` alongside the estimated session cost, when available.

It also emits it as the turn progresses. A request that ends in a tool call has already
produced its tokens, so the adapter sends the gauge when the tool call starts: the readout
follows the work instead of appearing only when the prompt returns, which for a long
tool-using turn is minutes after the person started watching it. `used` is that request's
tokens, and `cost` is the committed session estimate plus the run so far. A gauge identical
to the one already sent is dropped rather than repeated for every parallel tool call.

`used` is the last request's normalized input plus output tokens. Input already
includes cached prompt tokens. The gauge and compaction use Pydantic AI's context
accounting so responses that aggregate several provider requests use the input
count that represents context size. `size` comes from the resolved model's profile
`context_window`, which for locally configured Copilot models can come from the
authenticated catalog. An unknown size means no gauge: `usage_update` requires one, so
the adapter sends nothing rather than reporting usage outside the standard field. The
client falls back to the turn's token total from `PromptResponse.usage`.

Usage and reasoning tokens travel only over the standard fields. Nothing is attached to
`session_info_update` metadata, so that update always means what the protocol says it
means: a title. A reasoning-token count is not reported at all, because `usage_update`
has no token-type breakdown and `PromptResponse.usage.thought_tokens` is the end-of-turn
field that carries it.

The local Copilot resolver reads prompt limits from the versioned catalog's
default and long-context tiers. When both limits are available and differ, it
advertises a `context_window` `SettingOption` with `category: "model_config"` offering
`default` and `extended` choices (labelled with the default prompt limit and extended
full window) instead of duplicate model IDs. The selection persists in
`SessionState.setting_selections`. Hosted Copilot requests select the API version for
the active tier via `X-GitHub-Api-Version`, and `resolve(model_id, setting_selections)`
sets the resolved profile's `context_window` to the tier's prompt limit plus its output
allowance, capped by the catalog's full window. The native picker steps through any
`model_config` options (supporting both select and boolean kinds) immediately after
selecting a model in `/models`.

The estimated cost sums priced requests in USD through `RunUsage.cost`. The
official Copilot endpoint uses GitHub's published Gemini 4 Carbon rates, including
the UTC December 1, 2026 transition from promotional to standard rates. Other
available token rates come from Pydantic AI's pricing integration. The
estimate travels in `UsageUpdate.cost` and nowhere else.

The gauge is sent straight to the connection rather than recorded in the session
transcript: replaying a stale percentage into a loaded session would describe context
that session does not have.

## ACP v2 migration

Usage and execution state must travel only over standard ACP fields: no `_meta` usage
key and no `_hrns` notification carries either. ACP v2 supplies the two things v1
cannot. Its `state_update` session update reports the session's aggregate foreground
activity (`running`, `requires_action`, `idle`) for every connection that loaded the
session, with `stopReason` and `usage` on `idle`; that replaces `_hrns/session/state`
wholesale. Its `PromptResponse` has no `usage` field, so `state_update.usage` is the v2
per-turn usage channel where `PromptResponse.usage` is the v1 one.

`hrns/session/activity` has no successor. Attachment ownership (`attachedElsewhere`)
is dropped, and `activeTurnId` and `revision` become client-local knowledge: v2 state
is a replacing snapshot, so there is no revision to order and no turn id to mirror.

Step 1 is in place: the server serves v2 alongside v1. `server/acp/negotiation.py`
selects a version per connection at `initialize` and hands the connection to either
`AgentSideConnection` (v1) or the v2 connection. It does not use the SDK's
`AgentProtocolRouter` because that router attaches the v1 side without
`use_unstable_protocol`, which turns every unstable v1 method — providers, session
titles, fork, archive, compaction — into `method_not_found`. The v1 leg here keeps
them.

`server/acp/v2_bridge.py` is the v2 leg while the runtime is still v1-shaped. It
hands the v1 adapter a client connection whose sink is the v2 connection, so the
adapter keeps emitting v1 session updates, and converts those plus
`hrns/session/state` into v2 objects. A v2 client therefore receives
`running`/`requires_action`/`idle` ``state_update`` notifications (with ``stopReason``
and ``usage`` on idle, reading per-turn usage from the session rather than from the
v1 state extension) and standard updates for everything else, and never
`_hrns/session/state` itself. v2 replaced `session/load` with `session/resume`, so the
bridge answers `session/resume` with the v1 attach-with-replay. Session responses and
configuration updates translate v1 option IDs and select-group IDs to v2's
`configId` and `groupId` fields. v2 requires a message id on every streamed chunk;
the bridge allocates one per prompt and starts a new one
whenever a tool call ends the assistant message, since v1 carries no ids at all. Three v1 channels have no v2 counterpart and are not
forwarded: current-mode updates, prompt suggestions and cursor updates. Plan entries
are sent in their v2 plan-content form rather than the v1 entry list. A v2 client also
has no filesystem or terminal methods, so the v2 leg serves those tools from the
workspace instead of from the client. MCP-over-ACP runs through the same public
`mcp_message` / `notify_mcp` methods on both v1 and v2 connections.

Remaining work keeps the tree working at every step, because deleting the extension
before `state_update` is live would remove cross-client execution state:

1. Done: the server serves v2 alongside v1 and emits `state_update` from the same
   runtime state that feeds `_hrns/session/state` today.
2. The Rust terminal and the Python client negotiate v2 and read `state_update`. The
   Rust client reads `state_update.usage` on v2 and keeps `PromptResponse.usage` for
   the v1 leg.
3. Remove `_hrns/session/state` and `hrns/session/activity` with their plumbing:
   `host.status`/`publish_state`, the three `field_meta` sites in the adapter,
   `ExecutionState`/`ExecutionStatus`/`session_activity` in Rust, and the
   state-derived turn lifecycle in `client/turn.py`. The bridge's state translation is
   what disappears from the server, replaced by updates the runtime emits itself.

There is no v1 derivation fallback. A connection that negotiates v1 reports no
execution state, and the terminal's own in-flight prompt bookkeeping (`turns`,
`remote_busy`) covers only turns it started itself.

## Session titles

A session's name is either an explicit title stored in `StoredSession.title` (set via the
ACP `session/set_title` RPC) or derived by `title_from_updates`, which
takes the first user text in its transcript, collapses whitespace, and truncates it to 80
characters. Both explicit and derived titles use the same `normalize_title` normalization
(whitespace collapsed, truncated to 80 characters). `session_title(session)` resolves the
effective title, giving `StoredSession.title` precedence so later turns never overwrite a
user-chosen name. `session/list` reports that title for stored sessions, and the runtime
announces the same one with `session/update` `session_info_update` when renamed or once a
turn commits, so a client's session list and its status band cannot disagree about what a
session is called. A session with neither an explicit title nor user text — before the first
prompt, or one that carried only attachments — is untitled in both places rather than named
after its id.

`PydanticAIACPAgent` advertises `sessionCapabilities.title: {}` unconditionally and handles
`session/set_title` for both loaded (including mid-turn and attached-elsewhere) and unloaded
persisted sessions: it normalizes the title, rejects blank titles with `-32602` and unknown
sessions with `-32002`, persists `StoredSession.title`, emits `session_info_update` when the
session is loaded, and returns `{ "title": <normalized> }`. `session/load`, reconnects, and
`session/fork` restore and re-announce the title from `StoredSession.title` (or
`title_from_updates` when unset). A title that has not changed is not repeated on later
turns. In the Rust TUI, `/rename <title>` calls `session/set_title` quietly for the active
session (falling back to an agent-advertised `/rename` prompt command only when the agent
does not advertise `sessionCapabilities.title`), and `F2` in `/agents` opens a rename dialog
for any listed session.

The agent can name the session too. `hrns.server.capabilities.SessionTitle`, enabled in
`build_agent()`, adds a `rename_session(title)` tool. Its static instructions tell the model to
call the tool once at the start of a new session and not again unless the user asks. The
instruction text never changes between turns, so the prompt-cache prefix stays stable.
`SessionRuntime` binds its `rename` method via `bind_session_title` for each prompt turn and
for `/btw`. In `/btw` the tool and instruction are present but tool execution is blocked, so
the system prompt and tool list match a main turn and the prompt-cache prefix still applies.
`rename` normalizes the title and goes through the same `set_title` path as
`session/set_title`, so the title is stored in `StoredSession.title` and announced with
`session_info_update` immediately, mid-turn. The agent may overwrite any title, including one
the user set, and there is no record of who set it. Any run that inherits the binding can
rename the session, including self-subagent children. Runs with no binding (direct
`agent.run`, the compaction summarizer) get neither the tool nor its instructions,
because `for_run` resolves the binding before toolsets and instructions are extracted.
`rename_session` is in `READ_ONLY_TOOLS`, so it never asks for approval.

The native TUI mirrors the active session's title into the terminal window/tab title
(e.g. PyCharm terminal tabs) with OSC 0 via crossterm's `SetTitle`: `hrns | <title>`, or
`hrns` while the session is untitled (`rust/src/terminal_title.rs`). The title comes from the
same `session_info_update` events, so a `/rename`, an F2 rename, or an agent `rename_session`
call all update it. Titles are sanitized once where they enter the client (`session_info_update`
and the `session/set_title` response): control characters, bidi overrides and zero-width
characters are removed, so the status bar, sidebar and terminal title all show the same text.
The terminal title is capped at 240 characters, written only when the text changes, written
again after terminal login hands the terminal to another program, and skipped when
`TERM=dumb`. crossterm writes OSC 0 on ANSI terminals and calls `SetConsoleTitleW` on legacy
Windows consoles. On exit, Windows restores the console title read at startup
(`GetConsoleTitleW`), because PowerShell and cmd do not reset it; other platforms write an
empty title so the terminal falls back to its default, since the xterm title stack is not
portable. `[tui] terminal_title = false` in `config.toml` disables it. The browser frontend does not set a title. This is client-only;
the server is unchanged.

`/btw <question>` is advertised automatically by `SessionRuntime` via standard ACP
`available_commands_update` (strictly standard ACP v1, with no custom extension methods or
`_meta` fields; a capability defining the same command name takes precedence). Running `/btw <question>` (in `hrns_slim/hrns/server/acp/runtime_commands.py`) executes a
one-shot, strictly tool-free model request against a snapshot of the session's
`history` using the session's current model and settings (`UsageLimits(request_limit=1)`
plus an innermost hook setting `tool_choice="none"`, clearing `output_tools` with
`allow_text_output=True`, and blocking `tool_execute` as defense-in-depth while keeping
declared function tool schemas intact so Bedrock Converse accepts historical tool blocks
and Anthropic/OpenAI preserve the prompt cache prefix). It streams `agent_message_chunk`
updates live without mutating `state.history` or `state.transcript`, intentionally
bypasses AG-UI `self.observer` so ephemeral side questions never enter the canonical
AG-UI message stream, records `result.usage.cost` into `state.cost`, and flushes
`UsageUpdate` before `session/prompt` returns without persisting to the session store.
Any standard ACP client can invoke `/btw <question>` directly on a session, or run it
concurrently mid-turn on a temporary `session/fork` (as `hrns` TUI does, inheriting the
in-flight turn's completed steps via `fork_snapshot()`).

## Connection identity in the TUI

The bottom band names the far side of the connection so a remote session can never be
mistaken for a local one. `ConnectionTarget.location()` reports the remote *workspace*
under `cwd` and the endpoint under `server`, and the band's left context deliberately
keeps showing the workspace: that is what makes a remote path legible as remote. The
endpoint therefore lives in the pinned right cluster (`StatusBar.show(server=..., remote=...)`),
where it cannot be displaced by the activity label mid-turn.

The endpoint degrades rather than disappearing, in this order: full URL, scheme
stripped, `host:port`, then dropped. Query strings and fragments are removed before any
shortening so a token in the URL never reaches the screen. When the cluster still
overflows, fields drop in `StatusBar._right`'s order, and the endpoint outlives
everything but the model name. Local sessions put the profile name in the same slot, so
the slot never implies a remote connection that is not there.

## One configuration document

`hrns_slim/hrns/shared/config/settings.py` holds `HrnsConfig`, the single pydantic-settings model both
sides of the project read. The alternative — a client model for `profiles.toml` and a
runtime model for `hrns.toml` — meant two schemas, two loaders, and two answers to
"what is configured?"; a provider entry a client could not see, or a profile the runtime
rejected as an unknown key. One document removes that class of bug: a profile and a
provider are validated by the same `extra="forbid"` model, so a typo fails both programs
with the file and field named.

Sections carry ownership rather than a second file: `[profile.<name>]` and `[tui]` are the
client's, `provider`/`model`/`[providers.<name>]`/`[model_settings]`/`[mcp]`/`store` are
the runtime's. Neither side reads the other's sections, but both parse them, because a
model with unknown keys is a typo detector.

Configuration precedence is constructor settings, environment, one TOML file, and
defaults. Harness uses the user document by default. `--config PATH` or
`HRNS_CONFIG_FILE` selects another file, which must exist. The environment prefix is
`HRNS_`. `HRNS_MODEL` and `HRNS_STORE`
are read by every entry point, so the same variable means the same thing in the
terminal, the built-in agent, and the HTTP server.

`Profile` and `TuiSettings` are plain models inside the same document, so `hrns` needs no
facade: `HrnsConfig.profile` is the profile map the dispatcher resolves, `HrnsConfig.tui`
seeds the terminal's theme, permission mode and client I/O, and `HrnsConfig.save()` writes
the whole effective document to the user file (defaults omitted). The native client keeps
changes it makes in its own state file; MCP `always_allow` consent is written through
`HrnsConfig.save()`.

## Launching the terminal

Bare `hrns`, `hrns connect` and the connection flags enter the Python dispatcher. It
resolves the target and existing credential reference, records the connection identity,
and replaces itself with the installed `hrns-tui` executable on POSIX. The native process
owns the terminal, the composer, the ACP connection and terminal restoration. A missing
wheel is an install error: there is no Python terminal fallback. Platforms without a
native wheel keep every non-interactive command but cannot open the full-screen client.

The native client draws an editable composer immediately and connects on its worker
thread. The draft stays in place while startup is in progress and moves into the session
when it opens. A failed auto-connect before the launch's first session opens the Agents
view on that profile (see the Agents view above); a later one leaves the draft and the
disconnected state visible. `Ctrl-R` retries with the same target. The browser runs the same shared state against an
authenticated remote mount.

A bare `hrns` reconnects to the connection this terminal used last instead of always
defaulting to the built-in model. The identity is one string in the document's `[tui]`
section, written by the Python dispatcher through `HrnsConfig.save()`, and by the native
client when the chat moves to a profile tab or `/connect local`: `builtin` for the
built-in runtime, a profile name for a saved stdio or remote target. An ad-hoc
`--server`/`--stdio` command line is not remembered, because it belongs to no file and
there would be nothing to reopen. The identity never carries a working directory: a
reopened local or stdio connection starts a new session where the new launch stands, or
where its profile says.

A remote connection resumes instead, because the launch directory means nothing to its
agent. The native client records the session the chat has open under
`[tui.last_sessions]`, keyed by saved profile name, with the
workspace path the agent accepted (`App::sync_last_session`, `save_last_session`). It
records a session once it has content and only when the agent advertises `loadSession`:
an empty session is discarded on quit, and one that cannot be loaded could not be resumed.
`_command_connect()` passes the record as `--session` and `--cwd` for every launch of a
saved remote profile (bare or `--profile`) that names neither flag itself, so the client goes
straight to `session/load` with the exact stored path; `remote_cwd` applies only when
nothing is recorded. A session that can no longer be loaded fails like any other start
and opens the Agents view. The built-in runtime, stdio profiles and ad-hoc `--server`
or `/connect` targets are never recorded: an ad-hoc target belongs to no file, so a bare
`hrns` after one still reopens the last saved connection.

Every connection gets a resume line instead. After the native client restores the terminal
it prints `Resume this session with:` and the launcher command that reopens the session
the chat had open (`App::resumable_session`, `native/resume.rs`). The native client prints
it because the launcher `exec`s it on POSIX and is gone by then. The line uses only
existing launcher flags, and the rule for when it appears is the one for
`[tui.last_sessions]` (`App::session_reopenable`): the session holds a turn and the agent
advertises `loadSession`. A session that met the rule keeps its line after its connection
drops, including after a reconnect that failed; deleting the session withdraws it.

The line always names the connection (`--local`, `--profile NAME`, `--server URL` or
`--stdio … -- COMMAND`), because a bare `hrns --session ID` goes to `last_connection`. A
stdio target also gets `--cwd`, since the launcher would otherwise start the agent where
the line is pasted; a remote target does not, and relies on the agent listing its sessions
to find the workspace. `--config PATH` is added when the launcher was given a file that
`HRNS_CONFIG_FILE` does not already select. A connection the launcher cannot spell (an
ad-hoc `hrns-tui --local COMMAND`) prints nothing.

No secret is printed: the token of an ad-hoc `--server` is left out, and the URL loses its
user information, query and fragment, the way Codex prints a sanitized address.

The session id and the workspace come from the agent, so the line is treated as untrusted
text. A line holding a control character is not printed, because it could redraw the
terminal to show a different command than the one built. Each word is spelled so that
POSIX shells, fish, PowerShell and `cmd.exe` read the same literal: bare when no shell
gives its characters a meaning, otherwise in double quotes (the only quoting `cmd.exe`
knows) when nothing inside them expands, otherwise in single quotes. A word that needs
both kinds has no spelling common to those shells, and then nothing is printed rather
than a line that is wrong in one of them.

A missing remembered profile opens the native client with the reason in the transcript;
an unreachable endpoint opens it on the Agents view with the reason there. A profile deleted from disk is forgotten. `_remembered_target()`
in `cli.py` owns the identity→target mapping and only the interactive command uses it;
`hrns run` takes its target from its own arguments every time.

When `hrns connect --session ID` opens a local or remote Harness session without `--cwd`, the native client
finds the session's stored cwd through unfiltered, paginated `session/list` before
loading its history. This cwd also becomes the connection's displayed workspace.
An explicit `--cwd` goes directly to `session/load`, where the server validates it
against the stored cwd. If listing is unavailable or the session is absent from
the listing, the client asks for `--cwd`. New sessions retain profile and local
cwd defaults.

## Plan

`hrns.server.capabilities.Plan` is a standalone Pydantic AI capability with two tools:
`read_plan` reads the ordered plan; `write_plan` replaces it completely (an empty
list clears it). `PlanItem` has content, priority (`high`, `medium`, `low`), and
status (`pending`, `in_progress`, `completed`). Items are immutable snapshots.
Static instructions explain the workflow; there is no model-request reminder injection.

```python
from pydantic_ai import Agent
from hrns.server.capabilities import Plan, PlanStore

# Fresh state per standalone run:
agent = Agent("provider:model", capabilities=[Plan()])

# Explicitly share state across standalone runs in one conversation:
store = PlanStore()
conversation_agent = Agent("provider:model", capabilities=[Plan(store=store)])
```

Writes emit a typed `PlanUpdated` capability event (`namespace="hrns.plan"`,
`name="updated"`) through `RunContext.emit`. Consumers of `agent.run_stream_events()`
can inspect `event.items` without ACP. The ACP v1 adapter translates these events
into ACP `plan-operations` updates through its existing transcript/update path:
non-empty writes emit `AgentPlanContentUpdate` (`sessionUpdate: "plan_update"`,
`type: "items"`, `planId: "plan"`) and clearing emits `AgentPlanRemovedUpdate`
(`sessionUpdate: "plan_removed"`, `planId: "plan"`). Plan updates are gated on
`clientCapabilities.plan` (on both live delivery and `session/load` replay) and the
server never emits legacy `sessionUpdate: "plan"`. Both the Python client and the
Rust TUI advertise `clientCapabilities.plan: {}` and handle `plan_update` (`items`
and `markdown`) and `plan_removed`.

The adapter binds a session-owned `PlanStore` via public `bind_plan_store` during each
run using task-local context, without mutating the shared agent. That binding takes
precedence over an explicitly supplied standalone store. Nested runs use separate
state. Each session retains its plan across prompts; `StoredSession.plan` preserves
it across load/reconnect when a session store is configured. Cancelling a turn saves
published plan changes alongside its captured history and transcript.
Durability across process restarts depends on the chosen session-store backend;
the example's `InMemorySessionStore` is process-local.

`build_agent()` and `examples/fastapi_app.py` enable `Plan()`. The default approval
policy permits both plan tools because they only change planning state. Agents
without the capability receive no plan tools. The client displays the plan;
the agent controls it.

## Skills

`hrns.server.capabilities.Skills` supplies a host catalog, rendered user invocations,
and ordered library precedence. `Skills(skills=...)` accepts Python-defined skills,
using the [SkillsCapability API](https://dougtrajano.github.io/pydantic-ai-skills/api/capability/)
keyword. The capability uses the same discovery and bundled-file machinery for model
loading and host invocation.

1. **Host catalog.** `catalog()` reads configured libraries through a workspace backend
   and caches the result on the capability instance. `metadata()` maps the definitions
   and Python skills to `SkillInfo`. The adapter advertises these records on session
   creation and load so clients can offer `$name` completion.
2. **Rendered instructions.** `instructions()` renders the body, substitutes directory
   placeholders, and appends the bundled-file inventory.
3. **Library precedence.** Explicit paths come first, then project and user libraries.
   `_build_harness_skills` selects `duplicate_names='keep_first'` and
   `_adopt_first_package` assigns the winning library's bundled files. Review these
   integration methods when upgrading the skills dependency.

`build_agent()` uses the `hrns` skill catalog as its single source of skills,
including when called with a custom `Coder`. The catalog resolves and
deduplicates library paths in precedence order before discovery.

The catalog and prompt references use ACP `_meta["hrns/skills"]`. The client sends a
skill ID; the server validates it against the session catalog and prepends instructions
as user content in a `<skill_content name="…">` block. The catalog is a session snapshot;
new sessions use fresh capability instances, while loading a resident session retains
its cached catalog.

`Skills.for_run` marks user-invoked leaves active with `defer_loading=False`.
`active_capability_ids` enables their bundled-file tools. The invoked set is held on
session state and saved for restoration. Model invocation uses `load_capability`.
The default approval policy permits resource reads and requests permission for script
execution. The adapter locates the capability through `Agent.root_capability`.

## Subagents

`hrns.server.capabilities.SubAgents` is generic over `AgentDepsT`, wraps
`pydantic_ai_harness.sub_agents.SubAgents`, and adds per-session project and user
discovery, standard local tool resolution, dynamic model/effort routing, and a
host-facing catalog. `find_subagents(agent, extra_capabilities)` inspects both
`agent.root_capability` and per-session `AcpSessionConfig.capabilities`. Because the
local daemon constructs an agent per session via `factory(session)` with `cwd=session.cwd`,
each session independently discovers Markdown (`.md`) and standalone TOML (`.toml`) role
definitions in precedence order: configured `[subagents] paths`, project `.agents/agents`,
`.claude/agents`, `.codex/agents`, user `~/.agents/agents`, `~/.claude/agents`,
`~/.codex/agents`, plus the built-in `self` delegate.

Subagent execution implements the stable ACP Subagent Sessions RFD across both ACP v1
(gated on `clientCapabilities.subagents: {}`) and ACP v2 (baseline via `AcpV2Bridge`):

- `delegate_task` follows the standard ACP tool approval flow. In `ask` mode, the
  parent session requests permission before starting the child. This applies to direct
  calls and calls within Code Mode.
- Each delegation creates a restricted ACP child session (`SubagentSessionRegistry` in
  `hrns/server/acp/runtime_subagents.py`) linked to the parent via `subagent_update`
  (carrying `title`, `description`, `capabilities: { cancel: {} }`, `state`, and `cwd`)
  and `ToolCallContent(type="session")` on the parent `delegate_task` tool call.
  Inter-session task and completion messages are emitted as `session_message` updates.
- Child thoughts, assistant messages, structured tool calls, and diffs stream directly on
  the child's own `session_id` through `bind_subagent_event_handler` and
  `bind_subagent_lifecycle`. Child session updates are persisted alongside the parent
  session (`StoredSession.subagent_updates`, hidden from `session/list`) and replayed on
  `session/load` for subagent-capable clients. Clients that do not advertise
  `clientCapabilities.subagents` receive only standard parent `delegate_task` start and
  final result updates (no legacy bullet-text scraping fallback).
- Per-child cancellation is supported via `session/cancel` targeting a child `sessionId`:
  `_DelegationController` runs each child inside its own task so cancelling one child
  aborts only that child (transitioning its `subagent_update` to `idle` with
  `stopReason: "cancelled"` and returning a cancellation note to the parent so sibling
  subagents and the parent turn continue), while cancelling the parent cancels the
  children it waits for. Background children keep running.
- Delegation runs in the background by default, and the model can pass
  `background: false` to wait. `_DelegationController` waits regardless for calls with an
  `output_schema`, calls from Code Mode scripts, workspaces that cannot outlive the run,
  and clients without `clientCapabilities.subagents`. The last ones could neither see nor
  approve what the child does. `SessionSubagentsController` (`runtime_background.py`) owns
  the session's side of it. The rest of the design:
  - Each live session owns one Harness `DelegationTasks`. Only background calls bind it, so
    waiting calls keep their result and error behavior. A background call returns the
    Harness receipt as its tool result.
  - This needs no ACP extension. A child may send updates and requests after the parent's
    `session/prompt` response, and the parent may work while no prompt is pending. A turn's
    `SubagentSessionRegistry` lives until its last background child has finished. Updates
    after the turn's commit go directly to the stored transcript, and the turn's own
    registry keeps tool call IDs of different turns apart.
  - `DelegationReports` puts a finished child's result into the running turn. Without one,
    `Session` starts a turn that has no prompt, in the session's context and not the
    child's. Each result starts at most one turn, so a failing model is not retried in a
    loop. The user sees a notice, and the next prompt delivers the result. Harness counts a
    result as delivered once it is in the run's messages, so a turn whose messages are
    dropped marks it as undelivered again. A child the user cancelled starts no turn either.
  - The number of turns that results may start has no limit of its own. Configured
    `usage_limits` hold for a prompt, its background children and the turns their results
    start (`SharedUsageLimits`). These runs keep separate `RunUsage` objects, and each limit
    check adds the others' current usage. Once the limits are used up, results wait for the
    next prompt, which starts with fresh limits, and the user sees a notice.
  - The child counts its usage separately, because the parent run may end first. Its cost is
    added to the session when it finishes.
  - Running background children keep the local daemon alive after the last client leaves.
    Their approvals wait for the next client.
  - Closing a session stops its background children and stores their undelivered results in
    the history. The TUI therefore refuses `/close` while subagents run. Children that a restored or forked transcript still shows as running are
    marked as cancelled, and the agent is told that they will not report.
- The user and the main agent can both message a background child. The Subagent Sessions RFD has
  clients reach a child only through its parent, so this needs no ACP extension either:
  - The user's way is the advertised command `/tell <subagent> <message>`, a prompt to the
    parent session that any client can send. `AcpHost` handles it outside the prompt queue, so
    it works during a turn, and it makes no request to the main model. The main agent's way is
    the `message_subagent` tool. `SubagentMessages` (`runtime_messages.py`) serves both.
  - A running child reads the message before its next model request (Harness
    `DelegationTasks.steer`). A finished child continues with its history as a new background
    run in the same ACP child session, and its new result is reported like the first one.
    Continuing for the user needs an agent run to delegate from, so `_ContinueInstead`
    starts the child in place of that run's only model request.
  - The child's transcript shows the message as a `session_message`. The user's messages have
    no `senderSessionId`, and the child gets them as a user prompt instead of an agent's
    message. The report to the main agent quotes what the user told the child.
  - `StoredSession.subagents` keeps the compressed histories of the 20 background children that
    finished last, so they continue after a restart. A shutdown stores running children too, but
    a crash loses what they did since they were started or last continued. Forks do not get
    them, because a child session belongs to one parent.
  - Children that the parent waits for, and children the user cancelled, take no messages. The
    user gets a notice instead.
- Dynamic model and reasoning effort routing binds the session's `ModelResolver` and
  current selection via `bind_subagent_model_context`. `_DelegationController` exposes
  read-only `list_models`, extends `delegate_task` with optional `model` and `effort`,
  validates against the resolver with precedence `delegate_task args > role file >
  parent session` (defaulting effort to `"default"` when switching models without an
  explicit effort), and applies the resolved child model/settings via
  `_ChildModelRoutingCapability` (`shared_capabilities`).
- Each direct or Code Mode `delegate_task` call can pass an object `output_schema`.
  `subagent_output.py` compiles the schema with Pydantic AI's validating `StructuredDict`
  and applies it to that child run alongside `DeferredToolRequests`. The adapter wraps
  Harness 0.80's child agent resolution and restores the validated dictionary at the
  toolset boundary, where Harness otherwise returns text. The schema and result are
  scoped to the current tool call. Output validation uses the child's retry budget,
  and failures surface as tool errors or catchable exceptions inside Code Mode.
  HRNS's default tool output reducers skip the structured call so it preserves the
  result's shape. ACP carries it in the parent tool's bounded `rawOutput` and renders
  readable JSON in the child `session_message`, with chunks when needed.
- Single-level delegation is enforced unconditionally (`max_depth=2` on the harness
  capability, with `_DelegationController` hiding `delegate_task`, `list_models`, and
  delegation routing instructions inside child runs). Subagents cannot delegate further.
- `_ChildDeferredResolutionCapability` (`shared_capabilities`) binds to the active ACP
  turn via `bind_subagent_deferred_handler` and implements `handle_deferred_tool_calls`,
  resolving each child subagent's approvals and `ask_user_question` elicitations directly
  on the child's own `session_id` (transitioning the child's `subagent_update` state to
  `requires_action` while waiting). Auto-approved tools (`all`, `reads`, `always_allow`)
  execute immediately, and in `ask` mode `Interactions` serializes concurrent client
  prompts with a lock and reference-counted `waiting` state while sibling subagents keep
  running.
- The Rust TUI enables `unstable_subagents`, advertises `clientCapabilities.subagents`,
  renders each child inline as an expandable card on its parent `delegate_task` tool call
  (with live state, structured steps, latest diff, and click-to-drill-in when expanded),
  provides a dedicated full-screen child transcript view (`/subagent [name]` or
  `/subagents`, with `Esc` back to parent, `Tab` to cycle children, and `Ctrl+X` to cancel),
  and labels child approval/question overlays with `[<child title>]`. The view has a message
  input when the agent advertises `/tell`. Each child keeps its own draft, and a message whose
  `session_message` has not arrived when the prompt ends goes back into it. The child transcript
  hides the completion `session_message` when it repeats the answer the child just
  streamed, since the server sends both; a reply that was never streamed, such as
  structured output, is shown. The wire format is unchanged. The status bar counts running
  subagents. Agent text starts a new entry when its `messageId` changes, so the answer to a
  background result does not continue the previous one.
- The Python client (`HrnsAcpClient` / `hrns run`) advertises
  `clientCapabilities.subagents`, buffers child replay alongside parent `session/load`,
  routes child updates/interactions cleanly, and reports subagent sessions in stderr
  progress and `--json` output. `hrns run` ends once no subagent runs and the agent has
  used their results, and fails if a turn for a result failed.
- A minimal, optional `_meta["hrns/subagents"]` payload (modeled on `hrns/skills`)
  remains on the server and Rust TUI to advertise the pre-run role catalog on
  `session/new` / `session/load` and carry `#name` mentions on `session/prompt`. It is
  not sent or required by the Python client.

## Ask user

`hrns.server.capabilities.AskUser` wraps the harness capability and adds one default: the
tool is `ask_user_question` and every call is deferred. It takes one to ten
questions, each with a short header, the question text, two to six options, and a
`multi_select` flag. The harness owns the schema and validation; this repository
owns the transport.

`build_agent` uses `AskUser()`; the subclass defaults `answerer=None`, so every call
is deferred: the tool raises `CallDeferred` and the run ends with
`DeferredToolRequests.calls`.
`PydanticAIACPAgent._resolve_calls` handles that batch in the same turn loop it
already uses for approvals. For an `ask_user_question` call it rebuilds the request
with `AskUserRequest.from_tool_call`, sends ACP form elicitation
(`elicitation/create`) only when the client advertised `elicitation.form`, and feeds
the answer back through `DeferredToolResults.calls`. `ask_user_result` validates the
response against the request, so a client cannot answer a question that was not
asked or pick a label that was not offered.

One question maps to one form property: a single-select is a string with `oneOf`,
a multi-select is an array with titled items, and a typed answer is a companion
string field (`q0_text`). The schema is standard ACP: no marker and no vendor
fields, so any client that implements form elicitation can render it. The
`qN`/`qN_text` names are private to the adapter, which uses them to put the answer
back together; a client only sees ordinary form properties.

The TUI folds the `qN`/`qN_text` pair back into one question for display: each
question is a vertical radio or checkbox list and the typed-answer input is its last
row. The list receives focus as soon as the bar mounts, Up/Down move the option
cursor, Space toggles a multi-select option, and Enter submits a single question.
For a multi-select the custom field is an alternative, not an extra label: choosing
or typing it clears the picked labels, because the ACP answer model forbids a custom
answer and selections together. When there is more than one question, each is a tab
and a final Confirm tab reviews the answers; Enter advances to the next question,
Tab/Shift+Tab move forward and back, and only Enter on Confirm submits. The pairing
is only a presentation concern; the adapter still receives ordinary `qN` and
`qN_text` properties, so other clients may render the two fields separately.

`UiInteractionPolicy` sends every form elicitation to the active `ChatScreen`, which
mounts an `ElicitationBar` above the composer and removes it when the user accepts or
declines. URL elicitations, and forms that arrive with no chat screen on top, still
use the modal `ElicitationDialog`.

A decline, a cancel, an empty form, or a client without form support returns a
plain string telling the model to proceed and state its assumption. None of them is
a tool error. `ask_user_question` is in `READ_ONLY_TOOLS`: the question is the
interaction, not a side effect, so it is never wrapped in a permission prompt.

## Documentation architecture & branding

`docs/assets/hrns.svg` is the shared logo for the documentation and both package
READMEs. The READMEs use its raw GitHub URL so the image also renders on package
indexes. Zensical uses the same SVG for the header and favicon; the home page
includes a larger version. `zensical.toml` defines light and dark palettes that
follow the system preference by default and offer a system/light/dark toggle.
`docs/stylesheets/extra.css` maps the logo's purple, lavender, and near-black colors
to theme variables, with darker links on light surfaces and lighter links on dark
surfaces.

### Information architecture

Documentation is structured into three top-level sections in `zensical.toml` and `docs/`,
mirroring the two primary user personas plus the generated Python API surface:

- **`docs/index.md`** — Product-hub landing page (inspired by Stripe's hub layout and
  Pydantic AI's task-first landing page): separates **Use the TUI & Client** and
  **Deploy a Custom ACP Backend (Python Runtime)** with scannable `grid cards`, followed
  by a compact tabbed **Try it right now** block.
- **`docs/tui/`** — Track for terminal, browser, and headless users, starting at
  `docs/tui/index.md` (with an audience disambiguation link to `docs/runtime/index.md`
  and a client capability/availability matrix across Native TUI, Headless/Python, and
  Browser), followed by `getting-started.md`, `configuration.md`, `mcp.md`,
  `headless.md`, and `browser-and-releases.md`.
- **`docs/runtime/`** — Track for Python developers embedding `hrns.server`, starting at
  `docs/runtime/index.md` (with an audience disambiguation link to `docs/tui/index.md`
  and a hosting-mode comparison table) and `docs/runtime/quickstart.md` (a numbered
  end-to-end FastAPI + auth + ACP + AG-UI + verification walkthrough), followed by
  example-rich topic guides (`servers.md`, `capabilities.md`, `skills.md`, `subagents.md`,
  `models-and-providers.md`, `auth-and-stores.md`, `ag-ui.md`, `acp-protocol.md`,
  `mcp-internals.md`).
- **`docs/reference/`** — Five curated `mkdocstrings` API reference pages (`server.md`,
  `acp.md`, `capabilities.md`, `models.md`, `client.md`) covering only the public Python
  API (`hrns.server`, `hrns.server.acp`, `hrns.server.capabilities`, `hrns.server.models`,
  `hrns.server.providers`, `hrns.server.reasoning`, `hrns.client`, and
  `hrns.shared.config.settings`). Private/internal modules (such as `v2_bridge`,
  `runtime_*` internals, and `shared.clean`) are deliberately excluded from the reference.
- **`README.md`** — Follows `readme-authoring`: skim-friendly setup, copyable commands,
  install-extras table, and the same two top-level tracks (**TUI & Client** and **Python
  Runtime**), linking out to `docs/` for deep references.

### Zensical & authoring conventions

- `zensical.toml` enables `mkdocstrings` (`paths = ["hrns_slim"]`, Google docstring style,
  `merge_init_into_class = true`, `separate_signature = true`, `show_source = false`) and
  theme features (`content.code.annotate`, `content.code.copy`, `content.tabs.link`,
  `navigation.tabs`, `navigation.sections`, `navigation.top`, `search.highlight`).
- Guide pages use YAML `description:` frontmatter, Mermaid architecture/lifecycle diagrams,
  synced `=== "..."` tabs (e.g. `uv` vs. `pip`, CLI vs. `config.toml`), titled code blocks
  (`{title="..."}`) with `# (1)!` annotations and `#>` output comments, paired JSON response
  payloads for CLI/HTTP endpoints, `!!! note` / `warning` / `tip` admonitions, and
  `autorefs` symbol links (`[`Symbol`][hrns.module.Symbol]`) pointing into `docs/reference/`.
- Zensical's native `llmstxt` support generates `llms.txt`, Markdown copies of the
  public documentation pages, and `llms-full.txt` during `just docs-build`. The section
  lists in `[project.plugins.llmstxt.sections]` mirror the `nav` structure so LLM
  consumers see the same TUI / Python Runtime / API Reference split.
