---
description: "Configure SubAgents in hrns: Markdown and TOML role files, programmatic SubAgent delegates, per-child model/effort routing, and ACP child sessions."
---

# Subagents

[`SubAgents`][hrns.server.capabilities.subagents.SubAgents] lets a parent agent delegate
self-contained tasks to a fresh child run with its own context window, toolset, and optional
model/reasoning override. Delegations stream over standard ACP child sessions with per-child
cancellation and child-scoped approvals/questions. Subagents cannot delegate further
(`max_depth=2`).

```mermaid
flowchart LR
    parent["Parent Session"] -->|"delegate_task"| child["Child ACP Session<br/>isolated context window"]
    child -->|"tool calls & thoughts"| client["ACP Client<br/>inline card + drill-down view"]
    child -->|"child-scoped permission / elicitation"| client
    child -->|"final result"| parent
```

## Background and foreground

`delegate_task` runs the child in the background by default. The parent gets a receipt at once
and continues, and it can end its turn while the child works. When the child finishes, its
result goes to the parent, which starts a new turn by itself if it is idle.

The parent model passes `background: false` when it needs the result for its next step. These
calls always wait:

- calls with an `output_schema`
- calls from a Code Mode script
- calls in a workspace that cannot outlive the parent's run, such as a remote sandbox
- calls for a client that does not advertise `clientCapabilities.subagents`

Background children have the same tools and approval rules as other children, so they can edit
files. They share the parent's working tree.

A background child keeps running when you cancel the parent's turn or, with the local daemon,
close the client. Its approvals wait until a client is attached again. Closing the session or
stopping the server cancels it. The terminal UI asks you to cancel running subagents before
`/close`.

If the turn for a result fails, the result is kept for your next message.

[`usage_limits`](servers.md) cover everything one prompt leads to: its turn, its background
children and the turns their results start. Once they are used up, a finished child starts no
turn. The user gets a notice, and the next message delivers the result with fresh limits. Without
`usage_limits` there is no limit on how often results can continue the conversation.

## Messages to subagents

You and the parent agent can both message a background subagent:

- **You** type in the subagent's view in the TUI (`/subagent`). Any other ACP client can send
  `/tell <subagent> <message>` as a prompt to the parent session. `<subagent>` is the
  subagent's name or session ID. If several subagents share the name, the running one gets the
  message, or a notice lists the IDs to choose from.
- **The parent agent** calls `message_subagent(task_id, message)`.

A running subagent reads the message before its next model request. A finished one continues in
the background with everything it already knows, also after a restart. Its new result goes to the
parent, together with what you told the subagent. Your message goes to the subagent unchanged and
without a request to the parent's model, even while the parent is busy.

These subagents take no messages:

- one that the parent is waiting for
- one that you cancelled
- one that is not among the 20 that finished last
- one that was running for the first time when hrns crashed
- one from the session that the current session was forked from

## Structured results

Pass an object-shaped JSON Schema as `output_schema` on a direct `delegate_task` call
or from a Code Mode script. The schema applies to that call. The default return value
is a string. With a schema, a successful call returns a dictionary that the script can
use immediately.

```python {title="Code Mode script"}
result = await delegate_task(
    agent_name="self",
    task="Find the files that define subagent roles and summarize what they do.",
    output_schema={
        "type": "object",
        "properties": {
            "files": {"type": "array", "items": {"type": "string"}},
            "summary": {"type": "string"},
        },
        "required": ["files", "summary"],
        "additionalProperties": False,
    },
)
await delegate_task(
    agent_name="self",
    task="Check this summary against the source: " + result["summary"],
)
```

The child uses its output retry budget to correct schema mismatches. Exhausting that
budget fails the tool call and raises a catchable exception in Code Mode. ACP sends
validated data as the parent tool result and shows readable JSON in the child transcript.
Pydantic AI requires programmatic delegates to support a per-run output type. An agent
with registered output validators reports a tool error when a schema is supplied.

## Discovery & role file formats

[`SubAgents.from_settings`][hrns.server.capabilities.subagents.SubAgents.from_settings] scans
directories in precedence order (first definition wins):

1. Explicit `paths` from [`SubAgentsSettings`][hrns.shared.config.settings.SubAgentsSettings] / `[subagents]` in `config.toml` (must exist)
2. Project folders: `<workspace>/.agents/agents`, `<workspace>/.claude/agents`, `<workspace>/.codex/agents`
3. User folders: `~/.agents/agents`, `~/.claude/agents`, `~/.codex/agents`
4. Built-in `self` role (a fresh run of the parent agent with all of its tools and capabilities)

=== "Markdown role (.md)"

    ```markdown {title=".agents/agents/explorer.md"}
    ---
    name: explorer
    description: Explore the codebase and summarize findings without editing files
    tools: Read, Grep, Glob
    model: anthropic:claude-haiku-4-5
    effort: low
    ---
    You inspect the repository and return concise findings with file paths and line numbers.
    ```

    - Recognized tool aliases: `Read`/`read_file`, `Grep`/`search_files`, `Glob`/`list_files`, `Edit`/`edit_file`, `Write`/`write_file`, `MultiEdit`/`apply_changes`, `Bash`/`shell`.
    - Read-only tool lists automatically run the child in a `ReadOnlyWorkspace`.
    - Omitting `tools` grants the default coding toolset.

=== "Standalone TOML role (.toml)"

    ```toml {title=".agents/agents/reviewer.toml"}
    name = "reviewer"
    description = "Review diffs for correctness and regressions"
    developer_instructions = "Inspect the changed files and report concrete issues with paths."
    tools = ["Read", "Grep"]
    model = "openai:gpt-5.4"
    model_reasoning_effort = "high"
    ```

## Python API examples

### Programmatic `SubAgent` delegates + disk roles

```python {title="subagents_setup.py"}
from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import LocalWorkspace
from pydantic_ai_harness.sub_agents import SubAgent

from hrns.server.approvals import require_approval
from hrns.server.capabilities import Coder, SubAgents

sql_specialist = Agent[None, str](
    "anthropic:claude-haiku-4-5",
    instructions="Analyze SQL migrations for locking hazards and index regressions.",
)

subagents_cap = SubAgents[None](
    folders=("./.agents/agents",),  # (1)!
    cwd="/srv/project",
    agents=[
        SubAgent(
            agent=sql_specialist,
            name="sql-auditor",
            description="Audit SQL schema migrations for safety and performance.",
        )
    ],
    include_self=True,
    approval=True,  # (2)!
    tool_name="delegate_task",
)

parent = Agent[None, str | DeferredToolRequests](
    "anthropic:claude-sonnet-5-5",
    output_type=[str, DeferredToolRequests],
    capabilities=[
        LocalWorkspace("/srv/project"),
        Coder(sub_agents=False),  # (3)!
        subagents_cap,
        require_approval(),
    ],
)
```

1. Explicit programmatic `agents=[...]` win over disk role files with the same name.
2. Disk-defined roles inherit `require_approval()` when `approval=True`.
3. Disable `Coder`'s built-in `sub_agents` so `hrns.server.capabilities.SubAgents` owns `delegate_task` and ACP child session hooks.

### Building from `SubAgentsSettings` & inspecting the catalog

```python {title="inspect_subagents.py"}
from hrns.server.capabilities import SubAgents, find_subagents
from hrns.shared.config import SubAgentsSettings

cap = SubAgents.from_settings(
    SubAgentsSettings(enabled=True, paths=["~/shared/agents"]),
    cwd="/srv/project",
    approval=True,
)

found = find_subagents(parent)
if found is not None:
    for info in found.metadata():
        print(info.id, info.model, info.effort, info.tools)
```

## Model & reasoning effort routing

When a session has a registered [`ModelResolver`][hrns.server.models.ModelResolver]:

- A read-only `list_models` tool lets the parent agent inspect configured `provider:model` IDs and
  their supported `effort` values on demand (with optional `provider` and `query` filters).
- `delegate_task` accepts optional `model` and `effort` arguments.
- Precedence: **explicit `delegate_task` arguments > role file defaults > parent session model and effort**.
- Changing `model` without passing `effort` uses the target model's `default` effort rather than
  carrying over the parent's effort.

## Standard ACP child sessions & `#agent` mentions

- In `ask` mode, the parent session requests permission to run `delegate_task` before
  starting the child, including when the call comes from a Code Mode script.
- Each delegation creates a restricted ACP child session advertised via `subagent_update` and
  linked from the parent `delegate_task` tool call (`ToolCallContent(type="session")`).
- Cancelling a child `session_id` (`session/cancel`, or ++ctrl+x++ in the TUI) cancels only that child;
  cancelling the parent cancels the children it waits for. Background children continue.
- Child approvals and `ask_user_question` calls route directly on the child's `session_id` without
  blocking sibling subagents.

### ACP `_meta["hrns/subagents"]` payloads

=== "Session catalog (session/new & session/load)"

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
            "tools": ["Read", "Grep", "Glob"],
            "model": "anthropic:claude-haiku-4-5",
            "effort": "low"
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

=== "Prompt mention (session/prompt)"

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
