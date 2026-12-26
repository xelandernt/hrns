---
description: "Run hrns headlessly in CI and scripts with hrns run, or drive any ACP server programmatically from Python using HrnsAcpClient and run_headless."
---

# Headless & Python client

Use `hrns run` for non-interactive shell and CI automation, or drive any ACP server
programmatically from Python using [`HrnsAcpClient`][hrns.client.client.HrnsAcpClient] and
[`run_headless`][hrns.client.headless.run_headless].

## Installation

=== "uv"

    ```sh
    uv add 'hrns-slim[headless]'
    ```

=== "pip"

    ```sh
    pip install 'hrns-slim[headless]'
    ```

`hrns.client` has no dependency on `hrns.server` or Pydantic AI and speaks standard ACP over WebSocket or stdio.

## CLI: `hrns run`

```sh
# Local built-in agent
hrns run "summarize the git diff"

# Remote ACP server with explicit approval policy and JSON output
hrns run \
  --server wss://agents.example.com/acp/coder \
  --token env:TEAM_TOKEN \
  --cwd /srv/project \
  --allow-all \
  --json \
  "run the linter and list any issues"
```

The `--json` flag writes a single structured summary to stdout:

```json {title="hrns run --json output"}
{
  "ok": true,
  "sessionId": "8b2e4c9f...",
  "cwd": "/srv/project",
  "agent": { "name": "hrns", "version": "0.1.0" },
  "stopReason": "end_turn",
  "text": "Lint passed with 0 errors.",
  "tools": [
    {
      "toolCallId": "call_1",
      "title": "Run just lint",
      "kind": "execute",
      "status": "completed",
      "detail": "All checks passed!"
    }
  ],
  "usage": { "inputTokens": 1240, "outputTokens": 84 },
  "durationMs": 2310,
  "client": { "name": "hrns-client", "version": "0.1.0" }
}
```

Additional CLI options:

```sh
# External stdio ACP agent
hrns run --stdio --allow-all -- my-agent --acp -- "check build health"

# Attach files, pre-answer elicitation questions, set a timeout, or resume a session
hrns run --attach diagram.png --answer env=staging --timeout 120 "review this change"
hrns run --resume <session-id> "apply the second recommendation"
```

A run ends once its background [subagents](../runtime/subagents.md#background-and-foreground) have
finished and the agent has used their results. `--timeout` covers the whole time and cancels them.
If the agent fails while it continues with a result, the run exits with code `1`.
A run does not wait for shell commands that the agent left running in the background. They stop
when it ends, except on a remote server, where the session stays open.

!!! warning "Headless runs never silently approve interactions"
    Without `--allow-all` or `--deny-all`, a tool permission request or elicitation exits with code `3` (`interaction-required`) while retaining the session so you can inspect or resume it.

| Exit code | Meaning |
| --- | --- |
| `0` | Turn completed |
| `1` | Runtime or transport failure |
| `2` | CLI usage error |
| `3` | Agent requested permission or elicitation (`interaction-required`) |
| `130` | Interrupted (`SIGINT`) |

## Programmatic Python client

### One-shot headless run (`run_headless`)

Use [`run_headless`][hrns.client.headless.run_headless] when you want a single structured
[`RunOutcome`][hrns.client.headless.RunOutcome] (text, thoughts, tools, usage, compactions,
subagents, and exit code):

```python {title="one_shot_client.py"}
import asyncio
import io

from hrns.client.client import HrnsAcpClient
from hrns.client.headless import run_headless
from hrns.client.interactions import HeadlessInteractions
from hrns.client.launch import remote_target, transport_for


async def main() -> None:
    target = remote_target(  # (1)!
        "ws://127.0.0.1:8000/acp/coder",
        token="env:TEAM_TOKEN",
        cwd="/srv/project",
    )
    client = HrnsAcpClient(
        lambda: transport_for(target),  # (2)!
        policy=HeadlessInteractions("allow", answers={"confirm": "yes"}),  # (3)!
        client_io="off",
    )
    try:
        outcome = await run_headless(
            client,
            prompt="Summarize the failing test",
            cwd=target.cwd,
            json_output=False,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
            timeout=60.0,
        )
        print("ok:", outcome.ok, "session:", outcome.session_id)
        #> ok: True session: 8b2e...
        print(outcome.text)
    finally:
        await client.disconnect()


asyncio.run(main())
```

1. [`remote_target`][hrns.client.launch.remote_target] validates the WebSocket URL (`wss://` required off loopback) and resolves `token` references like `env:NAME` or `keyring:service/user`.
2. Pass a transport factory callable so [`HrnsAcpClient`][hrns.client.client.HrnsAcpClient] can create a fresh transport on reconnect.
3. [`HeadlessInteractions`][hrns.client.interactions.HeadlessInteractions] makes approval behavior explicit (`"required"`, `"allow"`, or `"deny"`).

### Multi-turn sessions, streaming events, and custom policies

Subscribe to typed events on `client.bus` ([`AgentTextChunk`][hrns.client.events.AgentTextChunk],
[`ToolEvent`][hrns.client.events.ToolEvent], [`PlanChanged`][hrns.client.events.PlanChanged],
[`SubagentUpdated`][hrns.client.events.SubagentUpdated], [`TurnCompleted`][hrns.client.events.TurnCompleted], …)
and implement [`InteractionPolicy`][hrns.client.interactions.InteractionPolicy] for fine-grained
approval control:

```python {title="interactive_client.py"}
import asyncio

from hrns.client.client import HrnsAcpClient
from hrns.client.events import AgentTextChunk, ToolEvent
from hrns.client.interactions import (
    ElicitationAnswer,
    ElicitationRequest,
    InteractionPolicy,
    PermissionDecision,
    PermissionRequest,
    auto_permission,
)
from hrns.client.transport import WebSocketAgentTransport


class ReadOnlyAutoPolicy(InteractionPolicy):
    """Auto-approve read/search/think tools; reject mutating calls."""

    async def choose_permission(self, request: PermissionRequest) -> PermissionDecision:
        decision = auto_permission("reads", request)  # (1)!
        if decision is not None:
            return decision
        reject = request.first_of_kind("reject_once", "reject_always")
        return PermissionDecision(option_id=reject["optionId"] if reject else None)

    async def answer_elicitation(self, request: ElicitationRequest) -> ElicitationAnswer:
        return ElicitationAnswer(action="decline")


async def main() -> None:
    client = HrnsAcpClient(
        lambda: WebSocketAgentTransport("ws://127.0.0.1:8000/acp/coder"),
        policy=ReadOnlyAutoPolicy(),
        client_io="off",
    )

    def on_event(event: object) -> None:
        if isinstance(event, AgentTextChunk) and not event.thought:
            print(event.text, end="", flush=True)
        elif isinstance(event, ToolEvent) and event.is_new:
            print(f"\n[tool] {event.title} ({event.kind})")

    unsubscribe = client.bus.subscribe(on_event)
    try:
        await client.connect()
        session = await client.new_session("/srv/project")  # (2)!

        await session.prompt("Find where authentication is handled")
        await session.set_config_option("effort", "high")
        await session.prompt("List potential edge cases in that handler")

        await session.set_title("Auth audit")
        forked = await session.fork()  # (3)!
        await forked.prompt("Propose a minimal patch")

        await forked.close()
        await session.close()
    finally:
        unsubscribe()
        await client.disconnect()


asyncio.run(main())
```

1. [`auto_permission`][hrns.client.interactions.auto_permission] approves only `read`, `search`, and `think` tool kinds in `"reads"` mode.
2. Returns a [`SessionProxy`][hrns.client.session.SessionProxy] tracking cached `config_options`, `skills`, and `modes`.
3. Branches the session on the server without disturbing the original session's transcript.

### Connecting to a local stdio agent or saved profile

=== "Stdio subprocess"

    ```python {title="stdio_client.py"}
    from hrns.client.client import HrnsAcpClient
    from hrns.client.interactions import HeadlessInteractions
    from hrns.client.transport import StdioAgentTransport

    client = HrnsAcpClient(
        lambda: StdioAgentTransport(
            "hrns",
            ["acp", "--model", "anthropic:claude-sonnet-5-5"],
            cwd="/srv/project",
            env_refs={"ANTHROPIC_API_KEY": "env:ANTHROPIC_API_KEY"},
        ),
        policy=HeadlessInteractions("allow"),
    )
    ```

=== "Saved profile from config.toml"

    ```python {title="profile_client.py"}
    from hrns.client.client import HrnsAcpClient
    from hrns.client.launch import profile_target, transport_for
    from hrns.shared.config import HrnsConfig

    config = HrnsConfig()
    target = profile_target(config.profiles["team"])
    client = HrnsAcpClient(lambda: transport_for(target))
    ```

See the [Client & headless API reference](../reference/client.md) for every client class, transport, policy, and event type.
