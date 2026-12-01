---
description: "Step-by-step guide to building, authenticating, running, and testing a custom ACP + AG-UI backend with hrns.server and FastAPI."
---

# Build a custom ACP backend

Set up an end-to-end custom ACP backend with authentication, custom slash commands, model
switching, and read-only AG-UI observation, then test it from the TUI and Python.

## Prerequisites

- Python 3.11+
- An LLM provider API key (this walkthrough uses `ANTHROPIC_API_KEY`; swap the model string for any Pydantic AI provider)
- Install the server and AG-UI extras:

=== "uv"

    ```sh
    uv add 'hrns-slim[server,ag-ui]' uvicorn
    ```

=== "pip"

    ```sh
    pip install 'hrns-slim[server,ag-ui]' uvicorn
    ```

---

## Step 1: Define your agent and capabilities

Create `backend.py` and compose an agent factory. Each new or restored session invokes `factory(session)`
with a [`SessionContext`][hrns.server.acp.session.SessionContext] (`agent_id`, `session_id`, `cwd`):

```python {title="backend.py (step 1)"}
from pathlib import Path

from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import LocalWorkspace

from hrns.server.approvals import READ_ONLY_TOOLS, require_approval
from hrns.server.capabilities import (
    AskUser,
    Coder,
    CommandContext,
    CommandHandled,
    Compaction,
    Plan,
    SlashCommand,
    SlashCommands,
)
from hrns.server.acp import SessionContext


def handle_status(ctx: CommandContext[None]) -> CommandHandled:
    return CommandHandled(
        message=f"Session `{ctx.session_id}` in `{ctx.cwd}` ({len(ctx.history)} messages)."
    )


def make_agent(session: SessionContext) -> Agent[None, str | DeferredToolRequests]:
    return Agent[None, str | DeferredToolRequests](
        "anthropic:claude-sonnet-5-5",
        output_type=[str, DeferredToolRequests],  # (1)!
        capabilities=[
            LocalWorkspace(session.cwd),
            Coder(sub_agents=False),
            Compaction(),
            Plan(),
            AskUser(),
            SlashCommands[None](
                [
                    SlashCommand(
                        name="status",
                        description="Show session id, workspace, and history length",
                        handler=handle_status,
                    )
                ]
            ),
            require_approval(read_only=READ_ONLY_TOOLS),  # (2)!
        ],
    )
```

1. Required whenever tools defer to the ACP client (approvals or `ask_user_question`).
2. Reads run freely; writes and shell calls prompt the connected ACP client.

## Step 2: Add authentication and a principal-aware store

Add a principal type, an [`Authenticator`][hrns.server.fastapi.Authenticator] callback, and a
per-user [`SessionStore`][hrns.server.acp.store.SessionStore] so every caller only sees and
modifies their own sessions:

```python {title="backend.py (step 2)"}
from collections.abc import Sequence
from dataclasses import dataclass

from starlette.requests import HTTPConnection

from hrns.server.acp import (
    DeletableSessionStore,
    InMemorySessionStore,
    ListableSessionStore,
    SessionAccess,
    SessionSummary,
    StoredSession,
)


@dataclass(frozen=True)
class Principal:
    user_id: str
    read_only: bool = False


async def authenticate(connection: HTTPConnection) -> Principal | None:
    auth = connection.headers.get("authorization")
    if auth == "Bearer dev-writer":
        return Principal(user_id="alice")
    if auth == "Bearer dev-reader":
        return Principal(user_id="alice", read_only=True)
    return None


class UserSessionStore(ListableSessionStore[Principal], DeletableSessionStore[Principal]):
    def __init__(self) -> None:
        self._by_user: dict[str, InMemorySessionStore[Principal]] = {}
        self._owners: dict[str, str] = {}

    def _partition(self, user_id: str) -> InMemorySessionStore[Principal]:
        return self._by_user.setdefault(user_id, InMemorySessionStore[Principal]())

    async def create(self, session_id: str, *, cwd: str, principal: Principal | None) -> None:
        if principal is None or principal.read_only:
            raise PermissionError
        await self._partition(principal.user_id).create(session_id, cwd=cwd, principal=principal)
        self._owners[session_id] = principal.user_id

    async def save(self, session_id: str, session: StoredSession) -> None:
        owner = self._owners[session_id]
        await self._partition(owner).save(session_id, session)

    async def load(
        self, session_id: str, *, principal: Principal | None, operation: SessionAccess
    ) -> StoredSession | None:
        if principal is None:
            raise PermissionError
        if self._owners.get(session_id) != principal.user_id:
            return None
        if principal.read_only and operation not in {"session/load", "ag-ui/snapshot", "ag-ui/events"}:
            raise PermissionError
        return await self._partition(principal.user_id).load(
            session_id, principal=principal, operation=operation
        )

    async def list_sessions(
        self, *, principal: Principal | None, cwd: str | None = None, cursor: str | None = None
    ) -> tuple[Sequence[SessionSummary], str | None]:
        if principal is None:
            raise PermissionError
        return await self._partition(principal.user_id).list_sessions(
            principal=principal, cwd=cwd, cursor=cursor
        )

    async def delete(self, session_id: str, *, principal: Principal | None) -> None:
        if principal is None or principal.read_only or self._owners.get(session_id) != principal.user_id:
            raise PermissionError
        await self._partition(principal.user_id).delete(session_id, principal=principal)
        self._owners.pop(session_id, None)
```

## Step 3: Mount ACP and AG-UI on FastAPI

Register the agent on [`HrnsServer`][hrns.server.host.HrnsServer], restrict allowed directories
with `workspace_root`, and mount both transports:

```python {title="backend.py (step 3)"}
from contextlib import asynccontextmanager

from fastapi import FastAPI

from hrns.server import HrnsServer

server = HrnsServer[Principal]()
coder = server.add_agent(
    "coder",
    factory=make_agent,
    session_store=UserSessionStore(),
    workspace_root=Path("/tmp"),  # (1)!
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    async with server:
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app, prefix="/acp", authenticate=authenticate)
server.mount_ag_ui(app, prefix="/ag-ui", authenticate=authenticate)
```

1. Replace `Path("/tmp")` with the root directory your server is permitted to expose to sessions.

## Step 4: Run the server

Start Uvicorn with a **single worker** and the 64 MiB WebSocket frame limit:

```sh
ANTHROPIC_API_KEY=sk-ant-... uvicorn backend:app --host 127.0.0.1 --port 8000 --ws-max-size 67108864
```

This exposes:

- `WS ws://127.0.0.1:8000/acp/coder` — interactive ACP endpoint
- `GET http://127.0.0.1:8000/ag-ui/coder/sessions/{session_id}` — read-only AG-UI snapshot
- `GET http://127.0.0.1:8000/ag-ui/coder/sessions/{session_id}/events` — read-only AG-UI SSE stream

## Step 5: Verify the integration

=== "Connect with the TUI"

    ```sh
    export DEV_WRITER_TOKEN="dev-writer"
    hrns connect \
      --server ws://127.0.0.1:8000/acp/coder \
      --token env:DEV_WRITER_TOKEN \
      --cwd /tmp
    ```

    Try `/status` in the composer — your custom server slash command replies immediately without calling the model.

=== "Test headlessly (`hrns run`)"

    ```sh
    export DEV_WRITER_TOKEN="dev-writer"
    hrns run \
      --server ws://127.0.0.1:8000/acp/coder \
      --token env:DEV_WRITER_TOKEN \
      --cwd /tmp \
      --json \
      "/status"
    ```

    Expected JSON output includes `"ok": true`, `"sessionId"`, and your `/status` response text.

=== "Observe read-only over AG-UI"

    Copy the `sessionId` from the TUI or `hrns run`, then query the read-only snapshot using the
    read-only token (`dev-reader`):

    ```sh
    curl -sS http://127.0.0.1:8000/ag-ui/coder/sessions/<session-id> \
      -H "Authorization: Bearer dev-reader"
    ```

    Expected JSON shape:

    ```json
    {
      "messages": [
        { "id": "...", "role": "user", "content": "/status" },
        { "id": "...", "role": "assistant", "content": "Session `...` in `/tmp` (0 messages)." }
      ],
      "events": []
    }
    ```

    Trying to open a mutating ACP prompt with `dev-reader` is rejected with JSON-RPC `-32003` (`Not authorized`), while AG-UI snapshots and SSE streams succeed.

## Next steps

- Add model switching and reasoning effort controls with a [`ProviderModelResolver`](models-and-providers.md).
- Accept client-exported MCP servers or client filesystem/terminal tools via [`attachment_config`](servers.md#attachment-hooks-client-mcp-filesystem-terminal).
- Load progressive-disclosure [Skills](skills.md) or delegate subtasks to [Subagents](subagents.md).
- Swap the in-memory partition store for a durable database-backed [`SessionStore`](auth-and-stores.md#filtering-before-pagination-in-sql-stores).
