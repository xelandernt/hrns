---
description: "Install and use the hrns native Ratatui terminal: local provider login, connecting to remote and stdio ACP agents, session switching, slash commands, and shortcuts."
---

# Getting started with the TUI

Looking to deploy a custom ACP backend in Python instead? See [Build a custom ACP backend](../runtime/quickstart.md).

The `hrns` terminal is a native [Ratatui](https://ratatui.rs/) ACP client that connects to three kinds of agents:

1. **The built-in local coding agent** — runs in a local background daemon so turns continue even when you switch sessions or quit the TUI.
2. **External stdio ACP agents** — spawned as subprocesses via `--stdio -- <command>`.
3. **Remote ACP WebSocket servers** — connected via `--server wss://...` (or `ws://127.0.0.1:...` for loopback).

## Install

=== "uvx (no install)"

    ```sh
    uvx hrns
    ```

=== "pip (full)"

    ```sh
    pip install hrns
    ```

=== "uv (full)"

    ```sh
    uv tool install hrns
    ```

=== "TUI client only"

    ```sh
    pip install 'hrns-slim[client]'
    ```

Native wheels are published for Linux x64 (glibc), macOS arm64 / x64, and Windows x64.

## First-time local setup

Launch `hrns` inside your project directory:

```sh
cd /path/to/your/project
hrns
```

Then configure a provider in Local mode:

1. Run `/providers` and press ++a++ (or run `/provider add`) to create a provider entry.
2. Choose a provider type (`bedrock`, `github-copilot`, `openai-codex`, `deepseek`, or `openai-compatible`) and save.
3. Highlight the entry, press ++enter++ to select it, and run `/login` to store credentials in your OS keyring (or run `hrns login <provider>` from your shell).
4. Run `/models` to pick a model and `/effort` to choose a reasoning effort level.

See [Local provider setup](configuration.md#local-provider-setup) for provider-specific fields.

## Connecting to agents

=== "Local built-in agent"

    ```sh
    # Reopen the last connection (built-in local agent by default)
    hrns

    # Explicitly open the built-in local agent in a specific directory
    hrns connect --local --cwd /path/to/project
    ```

=== "Remote ACP server"

    ```sh
    # Production remote hosts require wss://
    hrns connect --server wss://agents.example.com/acp/coder \
      --token env:TEAM_TOKEN \
      --cwd /srv/project

    # Local FastAPI or `hrns serve` endpoint
    hrns connect --server ws://127.0.0.1:8000/acp/agent --cwd /path/to/project

    # Reopen a specific session ID directly
    hrns connect --server ws://127.0.0.1:8000/acp/coder --session <session-id>
    ```

=== "External stdio agent"

    ```sh
    hrns connect --stdio -- my-agent --acp
    ```

=== "Saved profile"

    ```sh
    hrns profiles add team \
      --server wss://agents.example.com/acp/coder \
      --token env:TEAM_TOKEN \
      --cwd /srv/project \
      --default

    hrns connect --profile team
    ```

!!! warning "Remote client I/O is off by default"
    Remote connections default to `client_io = "off"`, so a remote server cannot read your local files or run shell commands on your machine unless you opt in with `--client-io read`, `--client-io all`, or `client_io` on that saved profile.

## Managing sessions & workspaces

Press ++ctrl+g++ or run `/agents` to open the Agents view.

- The header shows one tab per connection: `local`, every saved profile, and the current ad-hoc connection. ++tab++ / ++shift+tab++ switch tabs and load that connection's sessions right away; a dot marks the connection the chat uses. Opening or creating a session (++ctrl+n++) in another tab moves the chat there, and a bare `hrns` reopens it next time. ++esc++ returns to the chat unchanged.
- A saved remote profile (`transport = "server"`) reopens the session you had open there last, since your local directory means nothing to a remote agent. Pass `--cwd PATH` to start a new session instead, or `--session ID` to open another one. The built-in `local` runtime, stdio profiles and an ad-hoc `--server URL` always start a new session and are not remembered.
- If the connection cannot open a session at startup (for example the server rejects the workspace path), the Agents view opens on that connection's tab with the reason at the bottom. Open one of its sessions, create one with ++ctrl+n++, or switch tabs.
- When you quit, the terminal prints the command that reopens the session you had open, such as `hrns --local --session <session-id>` or `hrns --profile team --session <session-id>`. The line pastes into POSIX shells, fish, PowerShell and `cmd.exe`. An ad-hoc `--server URL` line leaves out the token and any credentials in the URL, so add them yourself. Nothing is printed for an empty session or for an agent that cannot load sessions.
- Turns keep running in the background when you switch sessions or exit the terminal.
- The Agents view shows which sessions are running, waiting for approval/input, or open in another terminal.
- `/new` starts a fresh session in the current workspace; `/new /path/to/workspace` opens one in another directory.
- `/fork` branches cleanly from the last completed turn (even while a turn is running in the background, via ACP session cursors), `/rename <title>` sets a persistent title, `/close` stops and detaches the live session (cancel its running subagents first), and `/delete [id]` deletes a stored session.

## Mentions & completions

The composer offers four live completion triggers:

| Trigger | Purpose |
| --- | --- |
| `/` | Slash commands (local TUI commands and agent-advertised ACP commands) |
| `@` | Workspace file search (local native sessions). Use ++up++ / ++down++, ++tab++ or ++enter++ to insert `@path`, ++esc++ to close |
| `$` | Agent Skills catalog (see `/skills` and [Skills](../runtime/skills.md)) |
| `#` | Subagent roles catalog (see `/subagents` and [Subagents](../runtime/subagents.md)) |

## Slash commands reference

### Sessions

- `/agents`, `/sessions`, `/load` — open the sessions view (or `/load <session-id>`)
- `/new [path]` — start a new session in the current or given directory
- `/fork` — fork the current session
- `/rename <title>` — set an explicit session title
- `/close [id]` — close the active (or specified) live session
- `/delete [id]` — delete the current (or specified) stored session

### Connection, models, and MCP

- `/connect`, `/reconnect` — switch target or reconnect the current socket
- `/providers`, `/provider add` — manage local providers or remote ACP provider routes
- `/login` — authenticate with the selected local provider
- `/models` — select model (and model-specific options such as Copilot `context_window`)
- `/effort` — select reasoning effort level (saved per model in `config.toml`)
- `/mcp` — inspect MCP server health, tools, startup errors, and OAuth sign-in (++space++ to sign in, ++shift+l++ to log out)

### Composer & turn control

- `/attach`, `/detach` — stage or remove file attachments
- `/queue <message>` — hold a follow-up prompt (with staged attachments) locally until execution is idle
- `/edit-queue` (or ++shift+left++ in an empty composer) — pull the last queued message back into the composer
- `/clear-queue` — discard locally queued follow-ups
- `/btw <question>` — ask a one-shot, tool-free side question against the current conversation context (including completed steps from an in-flight turn) without modifying the transcript or history
- `/compact [focus]` — manually compact conversation context

### Transcript & settings

- `/details [on|less|off|always-on|always-less|always-off]` — show actions inline, preview the latest two during a run, or show one expandable summary by tool type (default)
- `/thoughts` — toggle reasoning/thought blocks
- `/plan` — toggle the agent plan pane
- `/find <text>` — search the transcript
- `/previous`, `/next` — select the previous or next prompt you sent
- `/copy` — copy the latest completed reply. In `/btw`, press `c` to copy the side answer. If hrns says “Sent to terminal”, try pasting to confirm the copy.
- `/export [path]` — export the transcript as Markdown
- `/diff` — show staged, unstaged, and untracked changes across the local session's git worktree (local connections only; unavailable on remote connections and in the browser)
- `/permissions [ask|reads|all]` — change tool approval mode for this session
- `/code-mode [on|off|always-on|always-off]` — open the Code Mode picker, change it for the current session (`on`/`off`), or also save the default in `config.toml` for future sessions (`always-on`/`always-off`). The status bar shows **Code Mode on** or **Code Mode off**. Expand **Python** to view the script.
- `/yolo` — shortcut for `/permissions all` plus `/details off` for the current session
- `/theme` — switch between dark and light themes
- `/sidebar` — toggle the status sidebar (++ctrl+b++)

When a tool inside `run_code` needs approval, the TUI shows the script and the
pending tool together. Press ++tab++ to switch panes and ++page-up++ or
++page-down++ to scroll. The approval choices stay below the previews.
- `/skills`, `/subagents`, `/subagents roles`, `/subagent [name]` — browse skills and drill into child subagent transcripts
  (subagents run in the background by default: the status bar counts them, type in a subagent's view to message it, and press ++ctrl+x++ there to cancel it)
- `/agent <command>` — invoke an agent-advertised slash command whose name collides with a local TUI command
- `/help` — show all local and agent-advertised commands

### Shell mode

Type `!` in an empty composer to run a shell command in the session workspace instead of
sending a message:

```text
!cargo test
```

The command runs without an approval prompt. When it finishes, the agent receives the
command and its output and responds, which costs the same as a normal message. To add the
output to your next message without a response, turn off **Shell responses** in `/settings`
or set [`respond_to_shell_commands`](configuration.md#tui) to `false`.

- ++esc++ or ++ctrl+c++ stops the command. The agent sees the partial output with your next message.
- ++ctrl+b++ moves the command to the background so you can keep chatting. `/shells` lists background commands; press ++enter++ to view output or ++x++ to stop one. Quitting hrns stops the ones you started. A process you start with `&` is not tracked and keeps running, so use ++ctrl+b++ instead.
- ++tab++ completes paths that contain a slash and commands you ran earlier since starting hrns.
- ++esc++, ++backspace++ or ++ctrl+u++ on an empty prompt leaves shell mode.
- Commands and messages entered while something is running wait in the queue.

Each command starts in the workspace, so `cd` does not carry over to the next one. Commands
get no keyboard input, so interactive programs such as `vim` do not work. Shell mode is
unavailable on remote connections and in the browser.

### Background commands of the agent

The agent can leave a command such as a dev server running and go on with its work. The command's
entry in the transcript shows its latest output until it ends, and the status bar counts it.
`/shells` lists the agent's commands next to your own: press ++enter++ to view the output or
++x++ to stop one.

The agent continues by itself when a command finishes. If you stop one, it finds out with your
next message. Pressing ++esc++ stops the agent but not its background commands.

Commands keep running when you quit the TUI, and keep the local server running with them. `/close`
and `hrns stop` stop them. After `hrns stop --force` or a crash they are left running, and hrns no
longer follows them.

## Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| ++tab++ | Complete command, file, skill, or subagent |
| ++ctrl+g++ | Open Agents / sessions view |
| ++exclam++ | Enter [shell mode](#shell-mode) from an empty composer |
| ++ctrl+b++ | Toggle sidebar (MCP health, session info), or move a running shell command to the background |
| ++ctrl+o++ | Toggle all tool output panels |
| ++ctrl+r++ | Reconnect after a dropped connection |
| ++shift+left++ | Pull the last locally queued follow-up back into an empty composer |
| ++esc++ | Close a picker/overlay, return from a subagent view, stop a shell command, or cancel the active turn |
| ++shift+up++ / ++shift+down++ / Wheel | Scroll the transcript |
| ++page-up++ / ++page-down++ | Scroll the plan panel (or the transcript when closed) |

## Local daemon lifecycle

The built-in local server exits automatically five seconds after the last client disconnects and all runs, background subagents and [background commands of the agent](#background-commands-of-the-agent) finish. Manage it manually when needed:

```sh
hrns stop            # graceful shutdown (disconnects clients, cancels active runs)
hrns stop --force    # immediate termination
hrns clean           # delete local session history
hrns clean --config  # also remove config.toml
```
