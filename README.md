# hrns

<p align="center">
  <img src="https://raw.githubusercontent.com/xelandernt/hrns/main/docs/assets/hrns.svg" alt="hrns logo" width="128" height="128">
</p>

[Pydantic AI](https://ai.pydantic.dev/) agents with server-owned conversations, an [Agent Client Protocol (ACP)](https://agentclientprotocol.com) runtime, read-only [AG-UI](https://pydantic.dev/docs/ai/integrations/ui/ag-ui/) observation, and a native terminal client.

Use `hrns` in one of two ways:

1. **[TUI & Client](#tui--client)** — interact with the built-in coding agent, external stdio ACP agents, or remote ACP WebSocket servers from your terminal, browser, or scripts.
2. **[Python Runtime (Custom ACP Backend)](#python-runtime-custom-acp-backend)** — compose Pydantic AI agents from capabilities and deploy them over FastAPI WebSockets, stdio, and read-only AG-UI streams.

Full documentation: [xelandernt.github.io/hrns](https://xelandernt.github.io/hrns/)

---

## Prerequisites

- **Python 3.11+**
- Supported native TUI wheel platforms: Linux x64 (glibc), macOS arm64 / x64, Windows x64. (Server-only installs via `hrns-slim[server]` work on any platform with Python 3.11+.)
- **Local development only:** [uv](https://docs.astral.sh/uv/), [just](https://just.systems/), and Rust 1.90+.

## Install

Run directly without installing:

```sh
uvx hrns
```

Or install into an environment:

```sh
pip install hrns
```

Install only what you need with `hrns-slim` (Python imports and the `hrns` CLI remain identical):

| Command | Includes |
| --- | --- |
| `pip install hrns` | Native TUI, headless runner, and Python server |
| `pip install 'hrns[ag-ui]'` | Full install plus read-only AG-UI observation |
| `pip install 'hrns-slim[client]'` | Native TUI and shared CLI (`config`, `profiles`, `mcp`) |
| `pip install 'hrns-slim[headless]'` | Scripted `hrns run` runner and Python ACP client |
| `pip install 'hrns-slim[server]'` | Python agent runtime, `AcpServer`, and FastAPI/stdio hosting |
| `pip install 'hrns-slim[server,ag-ui]'` | Python server plus `HrnsServer` AG-UI mounts |

---

## TUI & Client

### Quick start

Launch the interactive terminal against the built-in local coding agent:

```sh
hrns
```

First time using local mode:

1. Run `/providers` in the TUI and press **a** to add a provider (Bedrock, GitHub Copilot, OpenAI Codex, DeepSeek, or OpenAI-compatible).
2. Select the entry and run `/login` (or `hrns login <provider>` from the shell) to store credentials in the OS keyring.
3. Run `/models` to pick a model and `/effort` to set reasoning effort.

### Connect to remote or stdio agents

```sh
# Connect the TUI to a remote ACP server (remote hosts require wss://)
hrns connect --server ws://127.0.0.1:8000/acp/coder --cwd /path/to/repo

# Pass a bearer token from an env var or OS keyring
hrns connect --server wss://agents.example.com/acp/coder --token env:TEAM_TOKEN

# Launch an external stdio ACP agent
hrns connect --stdio -- my-agent --acp

# Save a reusable profile and connect by name
hrns profiles add team --server wss://agents.example.com/acp/coder --token env:TEAM_TOKEN
hrns connect --profile team
```

### Headless scripting (`hrns run`)

```sh
# Run one prompt against the local agent
hrns run "summarize the architecture of this repo"

# Run against a remote server with JSON output and explicit tool approval policy
hrns run --server ws://127.0.0.1:8000/acp/coder --allow-all --json "list open TODOs"

# Resume an existing session
hrns run --resume <session-id> "now apply fix #1"
```

Headless runs never silently approve tool calls — pass `--allow-all`, `--deny-all`, or `--answer key=value`.

### Everyday TUI shortcuts and commands

| Action | Key / Command |
| --- | --- |
| Switch sessions / create new workspace session | `Ctrl+G`, `/agents`, `/new [path]`, `/fork` |
| Search workspace files, skills, or subagents | `@file`, `$skill`, `#subagent` |
| Browse models, reasoning effort, providers, MCP | `/models`, `/effort`, `/providers`, `/mcp` |
| Ask a side question without modifying history | `/btw <question>` |
| Compact conversation context | `/compact [focus]` |
| Change approval mode or transcript detail | `/permissions ask\|reads\|all`, `/yolo`, `/details` |
| Queue follow-ups while a turn is running | `/queue <msg>`, `Shift+Left` / `/edit-queue`, `/clear-queue` |
| Review local working-tree changes | `/diff` |
| Run a shell command (local connections) | `!<command>`, `Ctrl+B` to background it, `/shells` |
| Manage local daemon and config | `hrns config show`, `hrns stop`, `hrns clean` |

See the full **[TUI & Client Overview](docs/tui/index.md)**, **[Getting Started](docs/tui/getting-started.md)**, **[Configuration](docs/tui/configuration.md)**, **[MCP over ACP](docs/tui/mcp.md)**, and **[Browser & Release Artifacts](docs/tui/browser-and-releases.md)**.

---

## Python Runtime (Custom ACP Backend)

Build a Pydantic AI agent from capabilities and host it over ACP (WebSocket or stdio) and optional read-only AG-UI streams.

### 1. Define an agent

Use `build_agent` for the default coding agent (`LocalWorkspace`, `Coder` with `apply_changes`, `ToolOutputLimits`, `Compaction`, `Plan`, `AskUser`, `SubAgents`, `Skills`, and `require_approval`):

```python
from hrns.server import build_agent

agent = build_agent("anthropic:claude-sonnet-5-5", cwd="/srv/project")
```

Or compose a custom Pydantic AI `Agent` directly from `hrns.server.capabilities`:

```python
from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import LocalWorkspace

from hrns.server.approvals import READ_ONLY_TOOLS, require_approval
from hrns.server.capabilities import AskUser, Coder, Compaction, Plan, Skills, SubAgents

agent = Agent[None, str | DeferredToolRequests](
    "anthropic:claude-sonnet-5-5",
    output_type=[str, DeferredToolRequests],
    capabilities=[
        LocalWorkspace("/srv/project"),
        Coder(sub_agents=False),
        Compaction(),
        Plan(),
        AskUser(),
        SubAgents(cwd="/srv/project"),
        Skills((".agents/skills",), cwd="/srv/project"),
        require_approval(read_only=READ_ONLY_TOOLS | {"apply_changes"}),
    ],
)
```

### 2. Host over FastAPI (ACP + AG-UI)

```python
from contextlib import asynccontextmanager
from fastapi import FastAPI
from hrns.server import HrnsServer, build_agent

server = HrnsServer[None]()
coder = server.add_agent(
    "coder",
    factory=lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    async with server:
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app, prefix="/acp")      # WS /acp/coder
server.mount_ag_ui(app, prefix="/ag-ui")  # GET /ag-ui/coder/sessions/{id}[/events]
```

Run with `uvicorn app:app --port 8000 --ws-max-size 67108864` (one worker per server). Use
`AcpServer` instead of `HrnsServer` when you only need ACP (no `ag-ui` extra required). See
[`examples/fastapi_app.py`](examples/fastapi_app.py) for a full server with authentication,
custom `SessionStore`, `ProviderModelResolver`, programmatic `Skills`, `SlashCommands`, and
client filesystem/terminal toolsets.

**Build this →** [Agent servers](docs/runtime/servers.md) · [Capabilities](docs/runtime/capabilities.md) · [Models & providers](docs/runtime/models-and-providers.md) · [Auth & stores](docs/runtime/auth-and-stores.md)

### 3. Drive sessions programmatically from Python

Inside `async with server:`, start, steer, inspect, and cancel turns independently of any connected ACP client:

```python
session = await coder.new_session(cwd="/srv/project")
turn = await session.submit("Investigate the failing migration")

# Steer the active turn at its next model request, or queue a follow-up:
await session.steer("Focus on the PostgreSQL schema first")

result = await turn.result()
print(result.stop_reason, result.output)
#> end_turn Found a missing concurrent index lock in migration 0042...

await coder.close_session(session.session_id)
```

**Build this →** [Programmatic turns](docs/runtime/servers.md#programmatic-sessions-turns-and-steering) · [AG-UI observation](docs/runtime/ag-ui.md)

### 4. Serve over stdio or use the packaged CLI servers

```python
from hrns.server import build_agent, run_acp_stdio

run_acp_stdio(lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd))
```

Or run the built-in CLI servers directly:

```sh
# Packaged WebSocket server (WS /acp/agent)
HRNS_MODEL=anthropic:claude-sonnet-5-5 hrns serve --cwd /path/to/projects --port 8000

# Packaged stdio server
HRNS_MODEL=anthropic:claude-sonnet-5-5 hrns acp

# Config-backed stdio server (uses config.toml providers & models)
hrns agent
```

### Runtime notes

- **Single worker per server:** Live sessions, queues, pending approvals/questions, and AG-UI observers live in-process. Use a durable `SessionStore` to restore committed history across restarts.
- **Tool approvals:** Enabled by default in `build_agent` (`require_approval()`). Pass `approval=False` to delegate approval to your deployment.
- **Documentation:** Start with the **[Python Runtime Overview](docs/runtime/index.md)** or the step-by-step **[Build a Custom Backend](docs/runtime/quickstart.md)** guide, then explore **[Agent Servers](docs/runtime/servers.md)**, **[Capabilities](docs/runtime/capabilities.md)**, **[Models & Providers](docs/runtime/models-and-providers.md)**, **[Auth & Stores](docs/runtime/auth-and-stores.md)**, **[AG-UI Observation](docs/runtime/ag-ui.md)**, and the **[Python API Reference](docs/reference/server.md)**.

---

## Local Development

```sh
just install      # sync Python workspace + build local Rust native TUI + install git hooks
just fix          # apply ruff, cargo fmt and clippy fixes
just lint         # ruff format/lint + pyrefly type check + cargo fmt/clippy (native and wasm) + justfile format check
just test         # pytest suite + cargo test
just rust::lint   # only the Rust part, from rust/justfile (also rust::fix and rust::test)
just docs         # preview Zensical documentation locally
just docs-build   # build static docs into site/
just build        # build sdist and wheel artifacts into dist/
```

To build the browser (Ratzilla) bundle from `rust/`:

```sh
cd rust && npm ci --prefix npm && trunk build --locked --release
```

Architecture decisions live in [ARCHITECTURE.md](ARCHITECTURE.md) and release checks in [MAINTENANCE.md](MAINTENANCE.md).

## License

[MIT](LICENSE)
