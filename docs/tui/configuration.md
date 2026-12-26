---
description: "Configure hrns with config.toml, profiles, providers, MCP servers, skills, subagents, reasoning effort, and HRNS_* environment variables."
---

# Configuration

`hrns` stores profiles, providers, MCP servers, skills, subagents, and TUI preferences in one
`config.toml` document backed by [`HrnsConfig`][hrns.shared.config.settings.HrnsConfig]. The
client and server share the same schema and validation rules; invalid settings report the exact
file and field to fix.

## Locations

| Location | Path |
| --- | --- |
| User document | macOS: `~/Library/Application Support/hrns/config.toml` · Linux: `~/.config/hrns/config.toml` · Windows: `%LOCALAPPDATA%\hrns\config.toml` |
| Explicit document | `--config PATH` or `HRNS_CONFIG_FILE=PATH` |

Run `hrns config path` (or `hrns profiles path`) to print the active file.

## Precedence

Highest first:

1. Command-line flags (`--model`, `--server`, `--stdio`, `--cwd`, `--client-io`, …)
2. `HRNS_*` environment variables
3. Selected `config.toml`
4. Built-in defaults

## Complete example

```toml {title="config.toml"}
# Active model for the built-in local agent.
provider = "deepseek"
model = "deepseek-flash"

# Default for new sessions. Updated by /code-mode always-on and /code-mode always-off.
code_mode = false

# SQLite session store for the built-in agent (default: local-sessions.db in platform data dir).
store = "~/Library/Application Support/hrns/local-sessions.db"

[providers.deepseek]
type = "deepseek"                      # Provider type; defaults to the entry name
api_key_env = "DEEPSEEK_API_KEY"       # Environment variable holding the key
custom_models = ["deepseek-flash"]     # Extra model ids offered alongside the catalog
options = { timeout = 60 }             # Extra keyword arguments for the provider constructor

[providers.local-gw]
type = "openai"
base_url = "http://127.0.0.1:11434/v1"

[model_settings]
max_tokens = 8192

[local_model_options."deepseek:deepseek-flash"]
effort = "high"

[thinking]
levels = ["low", "medium", "high"]     # Allowed reasoning effort levels
allow_off = false                      # Require reasoning on models with an effort option

[skills]
enabled = true
paths = ["~/shared/skills"]            # Extra libraries read before defaults
exclude = ["experimental-release-notes"]

[subagents]
enabled = true
paths = ["~/shared/agents"]            # Extra role directories read before defaults

[mcp]
token_store = "file"

[mcp.servers.playwright]
command = "npx"
args = ["-y", "@playwright/mcp@latest"]
enabled = true

[tui]
theme = "dark"
client_io = "all"                      # off | read | all
last_connection = "builtin"

[profile.team]
transport = "server"
url = "wss://agents.example.com/acp/agent"
token = "env:TEAM_TOKEN"
remote_cwd = "/workspace"
default = true

[profile.helper]
transport = "stdio"
command = "my-agent"
args = ["--acp"]
cwd = "~/src/agent"
env = { MY_AGENT_MODE = "fast" }
client_io = "read"
notes = "scratch agent"
```

## Client settings

### `[tui]`

Terminal preferences owned by the native client and updated in `config.toml` as you change them.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `theme` | `dark` \| `light` | `"dark"` | Terminal color theme |
| `client_io` | `off` \| `read` \| `all` | `"all"` | Default client filesystem/terminal capability for local and stdio connections |
| `last_connection` | string | `""` | `builtin` or profile name reopened by bare `hrns` |
| `last_sessions` | table | `{}` | Session each saved remote profile resumes, written by the terminal: `{ session, cwd }` keyed by profile name |
| `sidebar` | bool | `false` | Whether the activity sidebar is open |
| `sidebar_width` | integer | `0` | Saved activity sidebar width (`0` uses the default width) |
| `show_thoughts` | bool | `true` | Whether reasoning blocks are expanded |
| `details` | `"on"`, `"less"`, or `"off"` | `"off"` | Default agent action visibility (`/details always-on`, `always-less`, or `always-off`) |
| `terminal_title` | bool | `true` | Set the terminal window/tab title to `hrns \| <session title>` (reset on exit) |
| `respond_to_shell_commands` | bool | `true` | Whether the agent responds when a `!` [shell command](getting-started.md#shell-mode) finishes. `false` adds the output to your next message instead |

!!! note "How `client_io` interacts with agents"
    `client_io` advertises ACP client capabilities (`fs/read_text_file`, `fs/write_text_file`,
    `terminal/*`), but the agent only uses them if it installs [`acp_filesystem`][hrns.server.acp.toolsets.acp_filesystem]
    or [`acp_terminal`][hrns.server.acp.toolsets.acp_terminal] through `attachment_config` (see
    [Client filesystem and terminal](../runtime/servers.md#client-filesystem-and-terminal-acp_filesystem-acp_terminal)).
    Remote connections default to `client_io = "off"` unless opted in per profile or via `--client-io`.

### `[profile.<name>]`

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `transport` | `stdio` \| `server` | `"stdio"` | Spawn a subprocess or connect over WebSocket |
| `command` | string | `""` | Executable for stdio transport |
| `args` | list of strings | `[]` | Arguments for `command` |
| `cwd` | string | `""` | Working directory for stdio transport |
| `env` | table of strings | `{}` | Subprocess env; supports literals, `env:NAME`, `keyring:service/user` |
| `url` | string | `""` | WebSocket URL (`wss://` for remote hosts; `ws://` loopback only) |
| `agent` | string | `""` | Optional agent label |
| `token` | string | `""` | Bearer token or secret reference (`env:NAME`, `keyring:service/user`) |
| `remote_cwd` | string | `""` | Workspace path sent to a remote agent for a new session, when there is no last session to resume |
| `auth_method` | string | `""` | Agent-advertised auth method id to try automatically |
| `client_io` | `off` \| `read` \| `all` | unset | Profile client I/O mode (overridden by `--client-io`) |
| `default` | bool | `false` | Candidate for launches without an explicit target |
| `notes` | string | `""` | Free-form notes |

## Built-in agent settings

Read by `hrns agent`, `hrns agent --catalog`, and [`HrnsConfig`][hrns.shared.config.settings.HrnsConfig].

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `provider` | string | `""` | Active `[providers.<name>]` entry |
| `model` | string | `""` | Bare model ID (without the provider prefix) |
| `store` | path | `local-sessions.db` in data dir | SQLite session database path |

### `[providers.<name>]`

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `type` | string | entry name | Provider implementation (`openai`, `anthropic`, `deepseek`, `bedrock`, `github-copilot`, `openai-codex`, `openai-compatible`, …) |
| `base_url` | string | `""` | `http(s)` endpoint for OpenAI-compatible servers |
| `api_key_env` | string | `""` | Environment variable holding the API key |
| `copilot_client_id` | string | `""` | Optional GitHub OAuth app ID for Copilot device login |
| `custom_models` | list of strings | `[]` | Extra bare model IDs offered alongside the catalog |
| `options` | table | `{}` | Extra keyword arguments forwarded to the provider constructor |

Multiple entries may share the same `type` (for example `openai-work` and `openai-personal`).

### `[model_settings]`

Forwards standard Pydantic AI request settings (`max_tokens`, `temperature`, `thinking`, …) to
each run. See the [Pydantic AI model settings reference](https://ai.pydantic.dev/api/settings/).

### Saved model options

`/effort` and `model_config` options (such as Copilot `context_window`) are saved per model ID:

```toml
[local_model_options."openai:gpt-5.2"]
effort = "high"

[local_model_options."copilot:gemini-4-neon"]
effort = "high"
context_window = "extended"

[profile.work.model_options."openai:gpt-5.2"]
effort = "low"
```

### `[thinking]`

Controls which verified reasoning effort levels `hrns agent` advertises:

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `levels` | list | `["minimal", "low", "medium", "high", "xhigh", "max"]` | Allowed effort levels in display order (`[]` disables the option) |
| `allow_off` | bool | `true` | Offer `off` on models that support disabling reasoning |

### `[mcp]`

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `token_store` | `file` \| `keyring` | `"file"` | OAuth token storage backend for HTTP MCP servers |
| `token_store_path` | string | `""` | Directory for the `file` store (default: `mcp-auth` in data dir) |

Each `[mcp.servers.<name>]` table sets either `command` (stdio) or `url` (HTTP/SSE):

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `command` | string | `""` | Stdio executable |
| `args` | list of strings | `[]` | Stdio arguments |
| `env` | table of strings | `{}` | Subprocess env (`{env:NAME}` expanded) |
| `cwd` | string | `""` | Stdio working directory |
| `url` | string | `""` | HTTP(S) endpoint |
| `headers` | table of strings | `{}` | HTTP headers (`{env:NAME}` expanded) |
| `enabled` | bool | `true` | Include server for new sessions |
| `always_allow` | bool | `false` | Pre-approve export over ACP (required for `hrns run`) |
| `description` | string | `""` | Human description |
| `include_tools` | list of strings | `[]` | Allowlist of tools (mutually exclusive with `exclude_tools`) |
| `exclude_tools` | list of strings | `[]` | Denylist of tools |
| `timeout` | float | `10.0` | Per-request timeout in seconds |
| `oauth` | bool or table | `true` | `true` (dynamic registration), `false` (off), or `{ client_id, client_secret, scopes, callback_port }` |

### `[skills]` and `[subagents]`

| Section | Fields | Defaults |
| --- | --- | --- |
| `[skills]` | `enabled`, `paths`, `include`, `exclude` | `enabled = true`, defaults `<cwd>/.agents/skills` and `~/.agents/skills` |
| `[subagents]` | `enabled`, `paths` | `enabled = true`, defaults `.agents/agents`, `.claude/agents`, `.codex/agents` under `<cwd>` and `~` |

See [Skills](../runtime/skills.md) and [Subagents](../runtime/subagents.md) for discovery precedence and file formats.

### `[workspace]`: shell environment

On Windows, macOS, and Linux, built-in shell commands inherit the full environment of the
running hrns process by default. **This includes API keys and cloud credentials if they are
present in that environment.** To limit inheritance, list the variable names commands need:

```toml
[workspace]
inherit_env = ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "AWS_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "SSL_CERT_FILE"]
```

The platform's startup variables (such as `PATH` and, on Windows, `SYSTEMROOT`) remain
available in addition to the listed names. Set `inherit_env = []` to keep just the startup
variables, or omit `inherit_env` to inherit everything. Unset variables are skipped. Names
are case-sensitive on macOS and Linux and case-insensitive on Windows.

`hrns serve` requires an explicit allowlist unless `--host` is a loopback IP address
(such as `127.0.0.1` or `::1`). This limits inheritance; it does not authenticate clients.

This controls commands on the hrns host, not commands run through an ACP client's terminal.
Values come from the hrns process, not directly from Windows user or machine settings.
Restart hrns after changing the setting or its launch environment. An allowlist limits what
is passed to subprocesses; it is not a sandbox.

Detached shell jobs share this environment with their supervisor. If a shell startup variable
such as `SHELLOPTS=noexec` prevents a job from starting, use an allowlist that omits it.

## Local provider setup

| Provider type | Sign-in method |
| --- | --- |
| `bedrock` | boto3 credentials or AWS SSO via AWS CLI v2 |
| `github-copilot` | GitHub device verification flow |
| `openai-codex` | Browser OAuth returning to `localhost:1455` |
| `deepseek` | DeepSeek API key stored in OS keyring |
| `openai-compatible` | API key for the endpoint's Chat Completions API |

`/login` stores keys and tokens in the OS keyring scoped to provider entry, type, and `base_url`.

## Environment variables

Prefix settings with `HRNS_`, using `__` for nested sections:

```sh
HRNS_PROVIDER=deepseek \
HRNS_MODEL=deepseek-flash \
DEEPSEEK_API_KEY=... \
hrns agent --env-only
```

- `HRNS_CONFIG_FILE` — select an explicit `config.toml`
- `HRNS_API_KEY` — supply a key or keyring reference directly
- `HRNS_STORE` — override the session database path
- `HRNS_MODEL` — model ID for `hrns acp`, `hrns serve`, and [`build_agent`][hrns.server.agent.build_agent]

## Managing configuration from the CLI

```sh
hrns config show                      # effective config and source files
hrns config show --json --all         # include defaults as JSON
hrns config show --reveal             # reveal literal secrets instead of ***
hrns config path                      # source file paths
hrns config get provider              # read one dotted key
hrns config keys                      # list keyring accounts and env vars
hrns profiles list
hrns profiles add team --server wss://host/acp/coder --token env:TEAM_TOKEN
hrns profiles remove team
hrns mcp add project-tools -- project-tools
hrns mcp add docs --url https://example.com/mcp --always-allow
hrns mcp list
hrns login github-copilot
```

## Loading configuration from Python

```python {title="load_config.py"}
from pathlib import Path

from hrns.server import build_agent
from hrns.shared.config import HrnsConfig, SkillsSettings, SubAgentsSettings

config = HrnsConfig()  # (1)!
print(config.provider, config.model, config.store)

custom = HrnsConfig(config_file=Path("./ci-config.toml"))  # (2)!

agent = build_agent(  # (3)!
    "anthropic:claude-sonnet-5-5",
    cwd="/srv/project",
    skills=SkillsSettings(paths=["~/shared/skills"], exclude=["draft"]),
    subagents=SubAgentsSettings(paths=["~/shared/agents"]),
)
```

1. Reads the platform `config.toml` and applies `HRNS_*` environment overrides.
2. Reads and validates an explicit configuration file path.
3. [`SkillsSettings`][hrns.shared.config.settings.SkillsSettings] and [`SubAgentsSettings`][hrns.shared.config.settings.SubAgentsSettings] can also be constructed directly without a TOML file.
