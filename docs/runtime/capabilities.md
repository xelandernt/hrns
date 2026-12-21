---
description: "Compose Pydantic AI agents from hrns capabilities: build_agent, Coder, ApplyChanges, Compaction, SlashCommands, Plan, AskUser, Skills, SubAgents, and require_approval."
---

# Capabilities

`hrns` composes agents from [Pydantic AI capabilities](https://ai.pydantic.dev/capabilities/).
Use [`build_agent`][hrns.server.agent.build_agent] for the complete coding stack out of the box,
or snap individual capabilities onto any `pydantic_ai.Agent`.

```mermaid
flowchart LR
    model(["Pydantic AI Agent"])
    subgraph stack["build_agent() composition"]
        ws["LocalWorkspace(cwd)"]
        coder["Coder + ApplyChanges<br/>files, grep, shell, batch edits"]
        limits["ToolOutputLimits<br/>+ Compaction (/compact)"]
        ux["Plan · AskUser · SlashCommands"]
        ext["Skills ($name) · SubAgents (#name)"]
        gov["require_approval()"]
    end
    model <--> stack
```

## The menu

| Capability / Helper | Import | Reach for it when |
| --- | --- | --- |
| [`build_agent`](#build_agent) | `hrns.server.build_agent` | You want the complete default coding agent in one call |
| [`Coder`](#coder) | `hrns.server.capabilities.Coder` | Your agent needs file tools, grep, shell, repo context, and `apply_changes` |
| [`ApplyChanges`](#applychanges) | `hrns.server.capabilities.changes.ApplyChanges` | You want batched multi-file writes/edits without the rest of `Coder` |
| [`Compaction`](#compaction) | `hrns.server.capabilities.Compaction` | Long sessions need automatic context compaction and `/compact [focus]` |
| [`SlashCommands`](#slashcommands) | `hrns.server.capabilities.SlashCommands` | You want custom `/name` commands advertised via ACP `available_commands_update` |
| [`Plan`](#plan) | `hrns.server.capabilities.Plan` | Multi-step tasks should maintain an ordered plan streamed to ACP clients |
| [`AskUser`](#askuser) | `hrns.server.capabilities.AskUser` | The agent should ask structured multiple-choice questions via ACP form elicitation |
| [`Skills`](skills.md) | `hrns.server.capabilities.Skills` | You want progressive-disclosure `SKILL.md` libraries and `$name` invocation |
| [`SubAgents`](subagents.md) | `hrns.server.capabilities.SubAgents` | The agent should delegate subtasks to child sessions (`delegate_task` / `#name`) |
| [`require_approval`](#approval-require_approval) | `hrns.server.approvals.require_approval` | Non-read-only tools should pause for ACP `session/request_permission` |

## `build_agent`

[`build_agent`][hrns.server.agent.build_agent] assembles `RetryOnModelErrors`, `LocalWorkspace(cwd)`,
[`Coder(skills=False, sub_agents=False)`][hrns.server.capabilities.coder.Coder], `ToolOutputLimits`,
[`Compaction()`][hrns.server.capabilities.compaction.Compaction],
[`Plan()`][hrns.server.capabilities.plan.Plan], [`AskUser()`][hrns.server.capabilities.ask_user.AskUser],
[`SubAgents.from_settings(...)`][hrns.server.capabilities.subagents.SubAgents.from_settings],
[`Skills.from_settings(...)`][hrns.server.capabilities.skills.Skills.from_settings], and
[`require_approval()`][hrns.server.approvals.require_approval] (unless `approval=False`):

```python {title="custom_build_agent.py"}
from pydantic_ai.settings import ModelSettings

from hrns.server import build_agent
from hrns.server.capabilities import Coder
from hrns.shared.config import SkillsSettings, SubAgentsSettings

agent = build_agent(
    "anthropic:claude-sonnet-5-5",  # (1)!
    cwd="/srv/project",
    coder=Coder(
        sub_agents=False,  # (2)!
        instructions="Always run `just lint` after editing Python files.",
    ),
    skills=SkillsSettings(paths=["~/shared/skills"], exclude=["draft-skill"]),
    subagents=SubAgentsSettings(enabled=True, paths=["~/shared/agents"]),
    model_settings=ModelSettings(max_tokens=8192),
    approval=True,  # (3)!
)
```

`build_agent` uses its own skill catalog for both default and custom `Coder` instances.
Configure the libraries through `SkillsSettings`.

1. Omit `model` (or pass `None`) to read the `HRNS_MODEL` environment variable instead.
2. Keep `sub_agents=False` on `Coder` so [`SubAgents`][hrns.server.capabilities.subagents.SubAgents] owns `delegate_task` and ACP child session streaming.
3. Pass `approval=False` when your surrounding sandbox or deployment authorizes tools itself.

## `Coder`

[`Coder`][hrns.server.capabilities.coder.Coder] extends `pydantic_ai_harness.coder.Coder` with
`apply_changes`. Pair it with `LocalWorkspace(path)` or a cloud sandbox workspace:

```python {title="coder_agent.py"}
from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import LocalWorkspace

from hrns.server.capabilities import Coder

agent = Agent[None, str | DeferredToolRequests](
    "anthropic:claude-sonnet-5-5",
    output_type=[str, DeferredToolRequests],
    capabilities=[
        LocalWorkspace("/srv/project"),
        Coder(
            instructions="Prefer small, focused edits.",
            unrestricted_filesystem=False,
            repo_context=True,
            sub_agents=False,
            caching=True,
        ),
    ],
)
```

| Tool provided by `Coder` | Purpose |
| --- | --- |
| `read_file` | Read file contents with line numbers |
| `write_file` | Create or replace a file |
| `edit_file` | Exact string replacements in one file |
| `list_files` | List workspace files |
| `grep` | Search file contents |
| `shell` | Run shell commands in the workspace |
| `apply_changes` | Batch up to 64 file writes/edits under one approval |
| `delegate_task` | Added only when `sub_agents=True` |

## `ApplyChanges`

[`ApplyChanges`][hrns.server.capabilities.changes.ApplyChanges] is bundled inside `Coder`, or can
be attached standalone next to any workspace capability:

```python {title="apply_changes_only.py"}
from pydantic_ai import Agent
from pydantic_ai.capabilities import LocalWorkspace

from hrns.server.capabilities.changes import ApplyChanges

agent = Agent(
    "anthropic:claude-sonnet-5-5",
    capabilities=[LocalWorkspace("/srv/project"), ApplyChanges()],
)
```

Key guarantees of `apply_changes`:

- **Preflight validation before any write:** checks workspace containment, protected paths
  (`.git`, `.hrns`, `.pydantic-ai-harness`, `.env*`, `secrets*`, `*.pem`, `*.key`), duplicate
  targets, UTF-8 / non-binary checks, optional `expected_hash` (12-char SHA-256 prefix), and
  exact-once `old_text` matching. Any preflight failure leaves every file untouched.
- **One approval per batch:** under [`require_approval()`][hrns.server.approvals.require_approval],
  a multi-file batch triggers a single `session/request_permission`.
- **Sequential writes with per-file reporting:** re-reads each file immediately before writing to
  catch concurrent modifications and reports exact per-file outcomes (`Created`, `Updated`,
  `failed`, or `not attempted`).

## `Compaction`

[`Compaction`][hrns.server.capabilities.compaction.Compaction] runs `SummarizingCompaction` both
automatically when context crosses `target_fraction` / `target_tokens` and manually via the
ACP-advertised `/compact [focus]` slash command:

```python {title="compaction_agent.py"}
from pydantic_ai import Agent

from hrns.server.capabilities import Compaction

agent = Agent(
    "anthropic:claude-sonnet-5-5",
    capabilities=[
        Compaction(
            target_fraction=0.75,  # (1)!
            keep_messages=12,  # (2)!
            summarizer_model="anthropic:claude-haiku-4-5",  # (3)!
            command_name="compact",
        )
    ],
)
```

1. Trigger automatic compaction at 75% of the model's context window (mutually exclusive with `target_tokens=`).
2. Keep the 12 most recent messages verbatim after summarizing older turns.
3. Optional cheaper/faster model dedicated to generating compaction summaries; defaults to the active session model.

When a client advertises `clientCapabilities.session.compaction`, the ACP adapter streams
`compaction_update` and `compaction_summary_chunk` notifications from
[`CompactionStarted`][hrns.server.capabilities.compaction.CompactionStarted],
[`CompactionSummaryChunkEvent`][hrns.server.capabilities.compaction.CompactionSummaryChunkEvent],
[`CompactionCompleted`][hrns.server.capabilities.compaction.CompactionCompleted],
[`CompactionFailed`][hrns.server.capabilities.compaction.CompactionFailed], and
[`CompactionCancelled`][hrns.server.capabilities.compaction.CompactionCancelled].
The updates carry only the standard ACP fields, and `in_progress` is sent when the summary
run starts, so clients can show progress while the summary is written. A compaction that
finds nothing to summarize sends no update. Other clients receive a `[Context compacted]`
agent message with the summary instead.

## `SlashCommands`

Attach [`SlashCommands`][hrns.server.capabilities.commands.SlashCommands] to advertise custom
commands via ACP `available_commands_update` and handle `/<name> [args]` prompts before model
execution. Handlers receive [`CommandContext`][hrns.server.capabilities.commands.CommandContext]
and return:

- [`CommandHandled`][hrns.server.capabilities.commands.CommandHandled] — finish the turn without calling the model (with optional persisted `message` or live-only [`CommandNotice`][hrns.server.capabilities.commands.CommandNotice]).
- [`CommandPrompt`][hrns.server.capabilities.commands.CommandPrompt] — rewrite the turn into a prompt for the model.
- `None` — fall through to normal model execution.

```python {title="slash_commands.py"}
from pydantic_ai import Agent

from hrns.server.capabilities import (
    CommandContext,
    CommandHandled,
    CommandNotice,
    CommandPrompt,
    SlashCommand,
    SlashCommands,
)


def handle_status(ctx: CommandContext[None]) -> CommandHandled:
    return CommandHandled(
        notice=CommandNotice(  # (1)!
            title=f"Session {ctx.session_id}",
            description=f"{len(ctx.history)} messages in {ctx.cwd}",
            severity="info",
        )
    )


def handle_review(ctx: CommandContext[None]) -> CommandPrompt:
    target = ctx.arguments.strip() or "the current git diff"
    return CommandPrompt(  # (2)!
        text=f"Review {target} for bugs, edge cases, and missing error handling."
    )


async def handle_reset(ctx: CommandContext[None]) -> CommandHandled:
    ctx.replace_history([])  # (3)!
    return CommandHandled(message="Cleared conversation history.")


agent = Agent(
    "anthropic:claude-sonnet-5-5",
    capabilities=[
        SlashCommands[None](
            [
                SlashCommand(
                    name="status",
                    description="Show session history count",
                    handler=handle_status,
                ),
                SlashCommand(
                    name="review",
                    description="Run a focused code review",
                    input_hint="file or topic",
                    handler=handle_review,
                    requires_model=True,  # (4)!
                ),
                SlashCommand(
                    name="reset",
                    description="Clear model message history",
                    handler=handle_reset,
                ),
            ]
        )
    ],
)
```

1. Live-only operational notice — shown in the client without entering model history.
2. Expands `/review src/auth.py` into a full prompt sent to the agent.
3. Handlers may be `async` and can mutate session history with `ctx.replace_history(...)`.
4. Set `requires_model=True` when the command invokes the session model so ACP checks model readiness upfront.

You can also implement [`SupportsSlashCommands`][hrns.server.capabilities.commands.SupportsSlashCommands]
(`get_slash_commands()`) on any custom `AbstractCapability` subclass.

## `Plan`

[`Plan`][hrns.server.capabilities.plan.Plan] provides `read_plan` and `write_plan` backed by a
[`PlanStore`][hrns.server.capabilities.plan.PlanStore] and emits
[`PlanUpdated`][hrns.server.capabilities.plan.PlanUpdated] events translated into ACP
`plan_update` / `plan_removed` notifications:

```python {title="plan_capability.py"}
from pydantic_ai import Agent

from hrns.server.capabilities import Plan, PlanItem, PlanStore, bind_plan_store

# Standalone usage with a reusable store across multiple runs
store = PlanStore(
    items=(PlanItem(content="Inspect failing test", priority="high", status="in_progress"),)
)
agent = Agent("anthropic:claude-sonnet-5-5", capabilities=[Plan(store=store)])

# Or bind a per-session store dynamically without mutating a shared agent
session_store = PlanStore()
with bind_plan_store(session_store):
    ...  # agent.run(...) reads and writes session_store
```

When hosted on [`AcpServer`][hrns.server.acp.host.AcpServer] / [`HrnsServer`][hrns.server.host.HrnsServer],
the adapter automatically binds a per-session `PlanStore` and persists items in `StoredSession.plan`.

## `AskUser`

[`AskUser`][hrns.server.capabilities.ask_user.AskUser] exposes `ask_user_question` in deferred mode
by default (`answerer=None`). Inside an ACP session, the adapter translates the deferred call into
an `elicitation/create` form request and returns `{header: [selected_or_custom_answer]}` to the
model:

```python {title="ask_user.py"}
from pydantic_ai import Agent, DeferredToolRequests

from hrns.server.capabilities import AskUser

agent = Agent[None, str | DeferredToolRequests](
    "anthropic:claude-sonnet-5-5",
    output_type=[str, DeferredToolRequests],
    capabilities=[AskUser()],
)
```

!!! tip "Local scripts vs. ACP servers"
    Keep the default `answerer=None` for ACP-hosted agents so questions reach the remote client.
    Pass an in-process `answerer=` callable only for local CLI scripts or tests without ACP.

## Approval (`require_approval`)

[`require_approval`][hrns.server.approvals.require_approval] is a `PrepareTools` capability that
marks every tool outside `read_only` (plus internal spill/compaction helpers) with
`kind="unapproved"`, causing the ACP adapter to issue `session/request_permission`:

```python {title="approval_policy.py"}
from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import LocalWorkspace

from hrns.server.approvals import READ_ONLY_TOOLS, require_approval
from hrns.server.capabilities import Coder

agent = Agent[None, str | DeferredToolRequests](
    "anthropic:claude-sonnet-5-5",
    output_type=[str, DeferredToolRequests],
    capabilities=[
        LocalWorkspace("/srv/project"),
        Coder(sub_agents=False),
        require_approval(read_only=READ_ONLY_TOOLS | {"lookup_ticket", "query_metrics"}),  # (1)!
    ],
)
```

1. Extends [`READ_ONLY_TOOLS`][hrns.server.approvals.READ_ONLY_TOOLS] with your own read-only tools so they run without prompting.

Default [`READ_ONLY_TOOLS`][hrns.server.approvals.READ_ONLY_TOOLS]: `read_file`, `list_files`,
`grep`, `read_plan`, `write_plan`, `ask_user_question`, `list_models`,
`load_capability`, `search_tools`, and `read_skill_resource`.

See the [Capabilities API reference](../reference/capabilities.md) for all classes, events, and helpers.
