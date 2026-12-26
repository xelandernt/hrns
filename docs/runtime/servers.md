---
description: "Host Pydantic AI agents with AcpServer, HrnsServer, and run_acp_stdio: per-session factories, client toolsets, tool presenters, permission policies, and programmatic turns."
---

# Agent servers

Want a complete numbered walkthrough first? Follow [Build a custom ACP backend](quickstart.md).

[`AcpServer`][hrns.server.acp.host.AcpServer] (and its AG-UI subclass
[`HrnsServer`][hrns.server.host.HrnsServer]) owns agent registrations, live conversations, turn
queues, and ACP/AG-UI mounts in a single Python process. Register agent factories before entering
the server lifecycle, then serve them over FastAPI WebSockets, ACP stdio, or drive them directly
from Python.

```mermaid
flowchart TB
    ws["ACP WebSocket / stdio client"] <-->|"single attached client"| session["Live Session<br/>FIFO queue + steering"]
    py["Python code<br/>submit() / steer()"] --> session
    session -->|"per-session factory"| agent["Pydantic AI Agent"]
    session <-->|"create / load / save"| store["SessionStore"]
    session -->|"optional HrnsServer"| agui["AG-UI Observation<br/>GET snapshot + SSE"]
```

## Installation

=== "uv (ACP only)"

    ```sh
    uv add 'hrns-slim[server]'
    ```

=== "pip (ACP only)"

    ```sh
    pip install 'hrns-slim[server]'
    ```

=== "uv (ACP + AG-UI)"

    ```sh
    uv add 'hrns-slim[server,ag-ui]'
    ```

=== "pip (ACP + AG-UI)"

    ```sh
    pip install 'hrns-slim[server,ag-ui]'
    ```

## Minimal FastAPI server

```python {title="app.py"}
from contextlib import asynccontextmanager
from pathlib import Path

from fastapi import FastAPI

from hrns.server import AcpServer, build_agent

server = AcpServer[None]()  # (1)!
coder = server.add_agent(  # (2)!
    "coder",
    factory=lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
    workspace_root=Path("/srv/projects"),  # (3)!
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    async with server:  # (4)!
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app, prefix="/acp")  # WS /acp/coder
```

1. Parameterize with your principal type (`AcpServer[None]()` for anonymous access, or `AcpServer[Principal]()` when using [`Authenticator`][hrns.server.fastapi.Authenticator]).
2. Returns a typed [`RegisteredAgent`][hrns.server.acp.host.RegisteredAgent] handle you can use to start or manage sessions from Python.
3. Optional host directory boundary. A sandbox registration can supply a `cwd_validator` instead.
4. Entering `async with server` starts the runtime; exiting cleanly cancels active turns, clears queues, and flushes persistence.

Run with Uvicorn:

```sh
uvicorn app:app --host 127.0.0.1 --port 8000 --ws-max-size 67108864
```

!!! warning "Deploy one worker per server process"
    Live sessions, turn queues, pending approval waits, and AG-UI observers live in memory in the
    server process. Always run a single Uvicorn worker per `AcpServer` instance, and attach a
    durable [`SessionStore`][hrns.server.acp.store.SessionStore] so committed history survives
    restarts.

To also expose read-only AG-UI snapshots and SSE streams, swap [`AcpServer`][hrns.server.acp.host.AcpServer]
for [`HrnsServer`][hrns.server.host.HrnsServer] and call `server.mount_ag_ui(app, prefix="/ag-ui")`.
See [AG-UI observation](ag-ui.md).

## Registering agents (`add_agent`)

Register multiple agents on the same server under distinct safe IDs (`[A-Za-z0-9][A-Za-z0-9_-]*`).
Each [`add_agent()`][hrns.server.acp.host.AcpServer.add_agent] call returns a typed
[`RegisteredAgent`][hrns.server.acp.host.RegisteredAgent]:

| Argument | Default | Purpose |
| --- | --- | --- |
| `agent_id` | Required | Safe route segment (`WS {prefix}/{agent_id}`) |
| `factory` | Required | Sync or async callable `(`[`SessionContext`][hrns.server.acp.session.SessionContext]`) -> AbstractAgent` run once per live or restored session |
| `deps` | `None` | Default Pydantic AI agent dependencies |
| `session_store` | Separate [`InMemorySessionStore`][hrns.server.acp.store.InMemorySessionStore] | Persistence & authorization store scoped to this agent |
| `workspace_root` | `None` | Host directory restricting local session `cwd` paths |
| `cwd_validator` | `None` | Side-effect-free sync or async validator for custom workspace paths, instead of host filesystem checks |
| `model_resolver` | `None` | [`ModelResolver`][hrns.server.models.ModelResolver] for model choices, session options, and provider routing |
| `session_config` | `None` | Per-session `(`[`SessionContext`][hrns.server.acp.session.SessionContext]`) -> `[`AcpSessionConfig`][hrns.server.acp.session.AcpSessionConfig] hook |
| `attachment_config` | `None` | Per-attachment `(`[`AcpSession`][hrns.server.acp.session.AcpSession]`) -> `[`AcpAttachmentConfig`][hrns.server.acp.session.AcpAttachmentConfig] hook for client toolsets |
| `permission_policy` | `None` | [`PermissionPolicy`][hrns.server.acp.permission.PermissionPolicy] scoping remembered "always" approvals |
| `permission_modes` | `("ask", "reads", "all")` | Allowed `permissions` config option values (`()` disables the option) |
| `usage_limits` | `None` | Pydantic AI `UsageLimits` applied to every run. [Background subagents](subagents.md#background-and-foreground) and the turns their results start share the limits of the prompt |
| `tool_presenter` | `None` | [`ToolCallPresenter`][hrns.server.acp.presentation.ToolCallPresenter] customizing ACP tool-call UI |
| `mcp_capabilities` | `None` | Advertised client MCP transports (requires `attachment_config`) |

### Async agent factories & typed dependencies

`factory` receives [`SessionContext`][hrns.server.acp.session.SessionContext] (`agent_id`,
`session_id`, `cwd`) and may be synchronous or asynchronous. Use `session_config` to construct
per-session dependencies, extra capabilities, toolsets, or a custom workspace backend once per live
session:

```python {title="typed_deps_server.py"}
from dataclasses import dataclass

from pydantic_ai import Agent, DeferredToolRequests, RunContext
from pydantic_ai.usage import UsageLimits

from hrns.server import AcpServer
from hrns.server.acp import AcpSessionConfig, SessionContext
from hrns.server.capabilities import AskUser, Compaction, Plan


@dataclass(frozen=True)
class AppDeps:
    session_id: str
    workspace: str
    db_url: str


async def make_agent(ctx: SessionContext) -> Agent[AppDeps, str | DeferredToolRequests]:
    agent = Agent[AppDeps, str | DeferredToolRequests](
        "anthropic:claude-sonnet-5-5",
        deps_type=AppDeps,
        output_type=[str, DeferredToolRequests],  # (1)!
        capabilities=[Compaction(), Plan(), AskUser()],
    )

    @agent.tool
    async def describe_context(run_ctx: RunContext[AppDeps]) -> str:
        """Report the current session and workspace."""
        return f"session={run_ctx.deps.session_id} workspace={run_ctx.deps.workspace}"

    return agent


async def make_session_config(ctx: SessionContext) -> AcpSessionConfig[AppDeps]:
    return AcpSessionConfig(  # (2)!
        deps=AppDeps(
            session_id=ctx.session_id,
            workspace=ctx.cwd,
            db_url="postgresql://localhost/app",
        ),
    )


server = AcpServer[None]()
assistant = server.add_agent(
    "assistant",
    factory=make_agent,
    session_config=make_session_config,
    usage_limits=UsageLimits(request_limit=40),
)
```

1. Include `DeferredToolRequests` in `output_type` whenever the agent uses [`AskUser`][hrns.server.capabilities.ask_user.AskUser] or [`require_approval`][hrns.server.approvals.require_approval].
2. `session_config` runs once per live session (including after restore), after store authorization. It receives the same validated `cwd` as the agent factory. By default, this is the resolved host directory.

For sandbox-only paths, pass `cwd_validator` to `add_agent()` (or `run_acp_stdio()`) and
return the matching custom backend or `WorkspaceRef` in `AcpSessionConfig(workspace=...)`.
The validator receives the untrusted path and must raise `ValueError` if the path is
invalid or outside the sandbox boundary. It can be sync or async, but must not provision
resources or perform writes: it can run before `SessionStore.create()` authorizes the
caller. Use `session_config` to provision the workspace after authorization. Do not combine
`cwd_validator` with `workspace_root`. Send the exact same `cwd` on reconnect; hrns does
not resolve it on the host or normalize aliases.

## Attachment hooks: client MCP, filesystem & terminal

`attachment_config` runs whenever an ACP client attaches to a session. It receives
[`AcpSession`][hrns.server.acp.session.AcpSession] and returns
[`AcpAttachmentConfig`][hrns.server.acp.session.AcpAttachmentConfig] containing client-backed
toolsets.

### Client MCP servers (`acp_mcp_toolsets`)

```python {title="client_mcp_server.py"}
from acp import schema

from hrns.server import AcpServer, build_agent
from hrns.server.acp import AcpAttachmentConfig, AcpSession, acp_mcp_toolsets


def attach_mcp(attachment: AcpSession) -> AcpAttachmentConfig[None]:
    return AcpAttachmentConfig(toolsets=acp_mcp_toolsets(attachment))


server = AcpServer[None]()
server.add_agent(
    "coder",
    factory=lambda s: build_agent("anthropic:claude-sonnet-5-5", cwd=s.cwd),
    attachment_config=attach_mcp,
    mcp_capabilities=schema.McpCapabilities(acp=True, http=True, sse=True),
)
```

### Client filesystem and terminal (`acp_filesystem`, `acp_terminal`)

When an ACP client advertises filesystem or terminal capabilities (`client_io = "read"` or
`"all"`), expose `read_file`, `write_file`, and `run_command` routed through the client:

```python {title="client_io_server.py"}
from pydantic_ai import Agent, DeferredToolRequests

from hrns.server import AcpServer
from hrns.server.acp import (
    AcpAttachmentConfig,
    AcpSession,
    acp_filesystem,
    acp_mcp_toolsets,
    acp_terminal,
)
from hrns.server.approvals import require_approval


def attach_client_tools(attachment: AcpSession) -> AcpAttachmentConfig[None]:
    toolsets = [
        *(t for t in (acp_filesystem(attachment), acp_terminal(attachment)) if t is not None),
        *acp_mcp_toolsets(attachment),
    ]
    return AcpAttachmentConfig(toolsets=toolsets)


server = AcpServer[None]()
server.add_agent(
    "client-editor",
    factory=lambda _s: Agent[None, str | DeferredToolRequests](
        "anthropic:claude-sonnet-5-5",
        output_type=[str, DeferredToolRequests],
        capabilities=[require_approval()],
    ),
    attachment_config=attach_client_tools,
)
```

!!! note "Avoiding tool name collisions with `Coder`"
    [`acp_filesystem`][hrns.server.acp.toolsets.acp_filesystem] defines `read_file` and
    `write_file`, which collide with [`Coder`][hrns.server.capabilities.coder.Coder]'s server-side
    tools. Install `acp_filesystem` on an agent without `Coder` (see `examples/fastapi_app.py`), or
    rename/filter one side. With `client_io = "read"`, `write_file` falls back to a local
    workspace-bounded writer.

## Custom tool-call presentation (`ToolCallPresenter`)

Control how custom tools appear in ACP clients (title, kind, clickable file locations, and inline
diffs) using [`ToolCallPresentation`][hrns.server.acp.presentation.ToolCallPresentation],
[`chain_presenters`][hrns.server.acp.presentation.chain_presenters], and
[`default_coding_presenter`][hrns.server.acp.presentation.default_coding_presenter]:

```python {title="custom_presenter.py"}
from acp import schema
from pydantic_ai.messages import ToolCallPart

from hrns.server import AcpServer, build_agent
from hrns.server.acp import (
    ToolCallPresentation,
    chain_presenters,
    default_coding_presenter,
)


def sql_presenter(call: ToolCallPart) -> ToolCallPresentation | None:
    if call.tool_name != "run_sql":
        return None
    query = str(call.args_as_dict().get("query", "")).strip()
    preview = query.splitlines()[0][:60] if query else "SQL"
    return ToolCallPresentation(kind="execute", title=f"Query: {preview}")


def deploy_presenter(call: ToolCallPart) -> ToolCallPresentation | None:
    if call.tool_name != "render_manifest":
        return None
    path = str(call.args_as_dict().get("path", "deploy.yaml"))
    return ToolCallPresentation(
        kind="edit",
        title=f"Render {path}",
        locations=(schema.ToolCallLocation(path=path),),  # (1)!
    )


server = AcpServer[None]()
server.add_agent(
    "ops",
    factory=lambda s: build_agent("anthropic:claude-sonnet-5-5", cwd=s.cwd),
    tool_presenter=chain_presenters(sql_presenter, deploy_presenter, default_coding_presenter),  # (2)!
)
```

1. Relative paths in `locations` and file-edit diffs are automatically resolved against the session's `cwd` via [`absolutize`][hrns.server.acp.presentation.absolutize].
2. [`chain_presenters`][hrns.server.acp.presentation.chain_presenters] uses the first presenter that returns a non-`None` presentation, falling back to [`default_coding_presenter`][hrns.server.acp.presentation.default_coding_presenter] for built-in coding tools.

## Permission policies & modes

Two orthogonal controls govern tool approvals:

1. **`permission_modes`** — controls which values the `permissions` session config option offers
   (`"ask"`, `"reads"`, `"all"`). Pass `permission_modes=("ask", "reads")` to forbid `"all"`, or
   `permission_modes=()` to hide the option completely.
2. **`permission_policy`** — maps a [`ToolCallPermission`][hrns.server.acp.permission.ToolCallPermission]
   to a hashable scope key for `"allow_always"` / `"reject_always"` decisions. The default
   ([`default_permission_scope`][hrns.server.acp.permission.default_permission_scope]) scopes
   remembered choices to the exact `(tool_name, args)`.

```python {title="permission_policy.py"}
from collections.abc import Hashable

from hrns.server import AcpServer, build_agent
from hrns.server.acp import ToolCallPermission, default_permission_scope


def tool_level_policy(call: ToolCallPermission) -> Hashable:
    if call.tool_name == "shell":
        cmd = str(call.args.get("command", "")).strip()
        prefix = cmd.split()[0] if cmd else ""
        if prefix in {"pytest", "ruff", "git"}:
            return ("shell-prefix", prefix)  # (1)!
    return default_permission_scope(call)  # (2)!


server = AcpServer[None]()
server.add_agent(
    "coder",
    factory=lambda s: build_agent("anthropic:claude-sonnet-5-5", cwd=s.cwd),
    permission_policy=tool_level_policy,
    permission_modes=("ask", "reads"),  # (3)!
)
```

1. Clicking "Always allow" on `pytest tests/test_a.py` remembers approval for subsequent `pytest` calls in this session.
2. All other tools retain exact-argument scoping.
3. Disallows switching the session into `"all"` auto-approve mode.

## Programmatic sessions, turns, and steering

Inside `async with server:`, drive [`Session`][hrns.server.acp.host.Session] handles directly from
Python — ideal for webhooks, background workers, or starting a run before a human attaches via ACP
or AG-UI:

```python {title="programmatic_turns.py"}
import asyncio

from acp import schema

from hrns.server import HrnsServer, build_agent


async def run_workflow() -> None:
    server = HrnsServer[None]()
    coder = server.add_agent(
        "coder",
        factory=lambda s: build_agent("anthropic:claude-sonnet-5-5", cwd=s.cwd, approval=False),
    )

    async with server:
        session = await coder.new_session(cwd="/srv/project")
        first = await session.submit("Audit the database migrations")  # (1)!
        second = await session.submit("Write a summary of findings")

        print("status:", session.status())
        #> status: {'sessionId': '...', 'revision': 2, 'status': 'running', ...}
        print("queued:", len(await session.pending_prompts()))
        #> queued: 1

        steered = await session.steer("Prioritize schema locks and index builds")  # (2)!

        # Rich ACP content blocks are accepted anywhere a prompt string is accepted
        rich_turn = await session.submit(
            [schema.TextContentBlock(text="Double-check the findings against this note.")]
        )

        first_result = await first.result()  # (3)!
        steered_result = await steered.result()
        print(first_result.stop_reason, first_result.output)
        print("steered shared turn:", steered_result.stop_reason)

        await session.clear_queue()  # (4)!
        print("second:", (await second.result()).stop_reason)
        #> second: cancelled
        print("rich:", (await rich_turn.result()).stop_reason)
        #> rich: cancelled

        forked = await coder.fork_session(session.session_id, cwd="/srv/project")  # (5)!
        print("forked history messages:", len(forked.history()))

        same = await coder.get_session(session.session_id)
        await coder.cancel_session(same.session_id)
        await coder.close_session(same.session_id)
        await coder.close_session(forked.session_id)


asyncio.run(run_workflow())
```

1. [`Session.submit()`][hrns.server.acp.host.Session.submit] returns a [`TurnHandle`][hrns.server.acp.host.TurnHandle] immediately and queues a separate turn.
2. [`Session.steer()`][hrns.server.acp.host.Session.steer] injects into the active turn at its next model request (via `RunContext.enqueue()`); consumed steering shares that turn's result, while unconsumed steering runs as a follow-up ahead of queued `submit()` turns.
3. [`TurnHandle.result()`][hrns.server.acp.host.TurnHandle.result] awaits the [`TurnResult`][hrns.server.acp.host.TurnResult] under `asyncio.shield` — cancelling the waiter does not cancel execution.
4. [`Session.clear_queue()`][hrns.server.acp.host.Session.clear_queue] discards queued follow-ups and resolves their handles with `stop_reason="cancelled"`.
5. [`RegisteredAgent.fork_session()`][hrns.server.acp.host.RegisteredAgent.fork_session] snapshots the session (including completed steps from any in-flight turn) into a new independent session ID.

## Stdio hosting (`run_acp_stdio`)

Expose any custom agent over standard ACP stdio (for IDEs, Zed, `hrns connect --stdio`, or
subprocess automation) with the exact same factory, store, resolver, and hook options as
[`AcpServer.add_agent`][hrns.server.acp.host.AcpServer.add_agent]:

```python {title="stdio_server.py"}
from acp import schema

from hrns.server import build_agent, run_acp_stdio
from hrns.server.acp import AcpAttachmentConfig, AcpSession, acp_mcp_toolsets

run_acp_stdio(
    lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
    attachment_config=lambda att: AcpAttachmentConfig(toolsets=acp_mcp_toolsets(att)),
    mcp_capabilities=schema.McpCapabilities(acp=True, http=True, sse=True),
    permission_modes=("ask", "reads", "all"),
)
```

For full symbol signatures, see the [Server & hosting API](../reference/server.md) and
[ACP adapter & stores API](../reference/acp.md).
