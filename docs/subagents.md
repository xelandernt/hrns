# Subagents

Subagents let the session agent delegate self-contained work (codebase exploration,
specialized reviews, or isolated edits) to a fresh child run with its own context window.
Each delegation runs locally inside the session's workspace, streams its progress over
standard ACP tool-call updates, and forwards child tool approvals through the session's
normal ACP permission flow.

## Discovery and role formats

Each session builds its own subagent catalog from the session's working directory (`cwd`)
and user home directory, highest precedence first:

| Scope | Paths (in precedence order) |
| --- | --- |
| Explicit (`[subagents] paths`) | Configured directories, in order |
| Project | `<workspace>/.agents/agents`, `<workspace>/.claude/agents`, `<workspace>/.codex/agents` |
| User | `~/.agents/agents`, `~/.claude/agents`, `~/.codex/agents` |
| Built-in | `self` (a fresh run of the session agent with all of its tools and capabilities) |

When the same role name appears in more than one directory, the first directory wins.
Missing default directories are ignored; explicit `[subagents] paths` must exist.
The catalog is cached on the session's agent — open a new session (or reload after a
server restart) to pick up newly added or edited role definitions.

Both Markdown (`.md`) and standalone Codex TOML (`.toml`) definitions are supported.

### Markdown definition

```markdown
---
name: explorer
description: Explore the codebase and summarize findings without editing files
tools: Read, Grep, Glob
---
You inspect the repository and return concise findings with file paths and line numbers.
```

- `name` defaults to the filename stem when omitted.
- `description` is shown in the model's delegate list and the client's `/subagents` picker.
- `tools` (or `allowed-tools`) accepts a comma-separated string or a YAML block list.
  Omitting `tools` grants the default coding toolset (`read_file`, `write_file`, `edit_file`,
  `list_files`, `grep`, `shell`, `apply_changes`).
- Recognized tool aliases include `Read`/`read_file`, `Grep`/`search_files`,
  `Glob`/`list_files`, `Edit`/`edit_file`, `Write`/`write_file`, `MultiEdit`/`apply_changes`,
  and `Bash`/`shell`. Read-only tool lists automatically run the child in a
  `ReadOnlyWorkspace`.

### Standalone TOML definition

```toml
name = "reviewer"
description = "Review diffs for correctness and regressions"
developer_instructions = "Inspect the changed files and report concrete issues with paths."
tools = ["Read", "Grep"]
```

- `name`, `description`, and `developer_instructions` are required nonempty strings.
- `tools` (or `allowed-tools`) is optional (list of strings or comma-separated string).
- Unsupported keys (such as sandbox/permission blocks) skip the file with a warning.

## Standard ACP behavior

Subagent execution is fully standard ACP — third-party ACP clients see every delegation
without implementing any `hrns`-specific extension, and the `hrns` TUI renders subagent
tool calls (`delegate_task`, `Task`, `task`, `spawn_agent`) from third-party ACP servers:

1. **Tool call lifecycle.** Delegation starts as a standard `tool_call` update for
   `delegate_task`.
2. **Live progress streaming.** As the child runs its own tools and drafts output, the
   server emits standard `tool_call_update` notifications on the parent `tool_call_id`
   containing a text content block of child steps (`◐` running, `✓` done, `✕` failed)
   followed by the final result on completion.
3. **Approval forwarding.** Child tools that require approval are flattened via
   `delegated_requests()` and requested through standard `session/request_permission`
   with the subagent path prefixed onto the title (e.g. `[writer] write_file`). Once
   answered, `delegated_results()` resumes the child from its saved state without
   re-running earlier steps.

## User invocation (`#agent`) and `_meta`

Run `/subagents` in the TUI to browse available subagents (and inspect each role's source
and tools), or type `#` in the composer for completion. `#` is distinct from `@` (files)
and `$` (skills).

To advertise the catalog and carry `#agent` mentions without breaking standard ACP
interoperability, `hrns` uses a minimal, optional `_meta["hrns/subagents"]` payload modeled
on [`hrns/skills`](skills.md):

### Session catalog (`session/new` and `session/load`)

```json
{
  "sessionId": "…",
  "_meta": {
    "hrns/subagents": [
      {
        "id": "explorer",
        "name": "explorer",
        "description": "Explore the codebase and summarize findings without editing files",
        "path": "/repo/.agents/agents/explorer.md",
        "tools": ["Read", "Grep", "Glob"]
      },
      {
        "id": "self",
        "name": "self",
        "description": "A fresh run of this agent with all tools, instructions, and capabilities for a self-contained subtask."
      }
    ]
  }
}
```

`path` and `tools` are omitted when empty (for example on `self`).

### Prompt mention (`session/prompt`)

```json
{
  "sessionId": "…",
  "prompt": [
    {
      "type": "text",
      "text": "audit auth flow #explorer",
      "_meta": {
        "hrns/subagents": [
          {
            "id": "explorer",
            "mention": { "start": 16, "end": 25, "text": "#explorer" }
          }
        ]
      }
    }
  ]
}
```

The server validates each referenced `id` against the session's catalog (returning
`invalid_params` for an unknown id) and prepends an explicit delegation cue for the model.
Clients and servers that ignore `_meta["hrns/subagents"]` still work cleanly: the `#name`
token remains readable in the prompt text and all delegation lifecycle flows through
standard ACP tool calls.

## Configuration

Configure subagent discovery under `[subagents]` in `config.toml`:

```toml
[subagents]
enabled = true
paths = ["~/shared/agents"]
max_depth = 3
```

See [Configuration](configuration.md#subagents) for every field.
