---
description: "Authenticate ACP WebSockets and AG-UI endpoints with Authenticator and enforce per-operation access control in a principal-aware SessionStore."
---

# Authentication & session stores

Authentication identifies **who** is calling. Your [`SessionStore`][hrns.server.acp.store.SessionStore]
decides **which sessions** that caller can create, see, read, mutate, or delete. ACP and AG-UI
share the exact same principal and store contract — including for sessions already resident in
memory.

```mermaid
flowchart LR
    req["HTTP / WebSocket Request"] --> auth["authenticate(HTTPConnection)"]
    auth -->|"None"| reject["HTTP 401"]
    auth -->|"Principal"| store["SessionStore.load(id, principal, operation)"]
    store -->|"PermissionError"| forbid["ACP -32003 / HTTP 403"]
    store -->|"None"| missing["ACP invalid_params / HTTP 404"]
    store -->|"StoredSession"| ok["Admit ACP / AG-UI Operation"]
```

## 1. Resolve a principal (`authenticate`)

Pass an async [`Authenticator`][hrns.server.fastapi.Authenticator] callback to
[`mount_acp`][hrns.server.acp.host.AcpServer.mount_acp] and
[`mount_ag_ui`][hrns.server.host.HrnsServer.mount_ag_ui]. It receives Starlette's `HTTPConnection`
(headers, cookies, URL, and app state) and returns your application principal or `None` to reject:

```python {title="auth.py"}
from dataclasses import dataclass

from starlette.requests import HTTPConnection

from hrns.server.fastapi import Authenticator


@dataclass(frozen=True)
class Principal:
    user_id: str
    read_only: bool = False


async def authenticate(connection: HTTPConnection) -> Principal | None:
    auth = connection.headers.get("authorization")
    if auth == "Bearer writer-token":
        return Principal(user_id="alice")
    if auth == "Bearer reader-token":
        return Principal(user_id="alice", read_only=True)
    return None


auth_cb: Authenticator[Principal] = authenticate
```

- **ACP WebSocket:** runs once on upgrade; returning `None` refuses the upgrade with HTTP `401`. An unknown agent id is refused with `404`, and a server that is not running with `503`.
- **AG-UI HTTP / SSE:** runs on every HTTP request; returning `None` returns HTTP `401`.
- **Omitting `authenticate`:** admits callers with `principal=None`; your store still receives
  `None` and decides whether anonymous access is allowed.
- **Stdio ([`run_acp_stdio`][hrns.server.acp.server.run_acp_stdio]):** accepts a host-resolved
  `principal=...` argument and forwards it to the store with no HTTP authentication.

## 2. Implement a principal-aware `SessionStore`

[`SessionStore`][hrns.server.acp.store.SessionStore] requires `create`, `save`, and `load`. Also
implement [`ListableSessionStore`][hrns.server.acp.store.ListableSessionStore] to advertise
`session/list` and [`DeletableSessionStore`][hrns.server.acp.store.DeletableSessionStore] to
advertise `session/delete`:

```python {title="user_session_store.py"}
from collections.abc import Sequence
from contextlib import asynccontextmanager

from fastapi import FastAPI

from hrns.server import HrnsServer, build_agent
from hrns.server.acp import (
    DeletableSessionStore,
    InMemorySessionStore,
    ListableSessionStore,
    SessionAccess,
    SessionSummary,
    StoredSession,
)


def _require_user(principal: Principal | None) -> Principal:
    if principal is None:
        raise PermissionError("Authentication required")
    return principal


class UserSessionStore(
    ListableSessionStore[Principal],
    DeletableSessionStore[Principal],
):
    """Per-user partitioned store with read-only role enforcement."""

    def __init__(self) -> None:
        self._partitions: dict[str, InMemorySessionStore[Principal]] = {}
        self._owners: dict[str, str] = {}

    def _partition(self, user_id: str) -> InMemorySessionStore[Principal]:
        return self._partitions.setdefault(user_id, InMemorySessionStore[Principal]())

    async def create(
        self, session_id: str, *, cwd: str, principal: Principal | None
    ) -> None:
        user = _require_user(principal)
        if user.read_only:
            raise PermissionError
        await self._partition(user.user_id).create(session_id, cwd=cwd, principal=user)
        self._owners[session_id] = user.user_id

    async def save(self, session_id: str, session: StoredSession) -> None:  # (1)!
        owner_id = self._owners[session_id]
        await self._partition(owner_id).save(session_id, session)

    async def load(
        self,
        session_id: str,
        *,
        principal: Principal | None,
        operation: SessionAccess,
    ) -> StoredSession | None:
        user = _require_user(principal)
        if self._owners.get(session_id) != user.user_id:
            return None  # (2)!
        if user.read_only and operation not in {
            "session/load",
            "ag-ui/snapshot",
            "ag-ui/events",
        }:
            raise PermissionError  # (3)!
        return await self._partition(user.user_id).load(
            session_id, principal=user, operation=operation
        )

    async def list_sessions(
        self,
        *,
        principal: Principal | None,
        cwd: str | None = None,
        cursor: str | None = None,
    ) -> tuple[Sequence[SessionSummary], str | None]:  # (4)!
        user = _require_user(principal)
        return await self._partition(user.user_id).list_sessions(
            principal=user, cwd=cwd, cursor=cursor
        )

    async def delete(
        self, session_id: str, *, principal: Principal | None
    ) -> None:
        user = _require_user(principal)
        if user.read_only or self._owners.get(session_id) != user.user_id:
            raise PermissionError
        await self._partition(user.user_id).delete(session_id, principal=user)
        self._owners.pop(session_id, None)


server = HrnsServer[Principal]()
coder = server.add_agent(
    "coder",
    factory=lambda session: build_agent("anthropic:claude-sonnet-5-5", cwd=session.cwd),
    session_store=UserSessionStore(),
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    async with server:
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app, prefix="/acp", authenticate=authenticate)
server.mount_ag_ui(app, prefix="/ag-ui", authenticate=authenticate)
```

1. `save()` is trusted background runtime persistence (no connection principal) so turns keep saving after a client disconnects.
2. Returning `None` hides sessions owned by other users (`404` on AG-UI, `invalid_params` on ACP).
3. Raising `PermissionError` denies unauthorized mutations (`403` on AG-UI, `-32003` on ACP) without leaking your exception message.
4. Partition or filter by `principal` **before** pagination so page sizes stay accurate.

!!! warning "One store per registered agent"
    Each `add_agent(...)` registration must receive its own store instance (or explicitly
    partitioned wrapper); sharing the exact same store instance across two agents raises `ValueError`.

## Per-operation permissions (`SessionAccess`)

Every client session operation invokes `store.load(session_id, principal=..., operation=...)`,
even when the session is already resident in memory:

| [`SessionAccess`][hrns.server.acp.store.SessionAccess] | Triggered before |
| --- | --- |
| `"session/load"` | Returning a resident session or restoring a stored one |
| `"session/fork"` | Forking a session's committed state |
| `"session/prompt"` | Enqueueing or steering a prompt |
| `"session/cancel"` | Cancelling the active turn |
| `"session/close"` | Closing the live session |
| `"session/delete"` | Closing any live session and deleting stored state |
| `"session/set_title"` | Updating the persisted session title |
| `"session/set_config_option"` | Changing model, effort, or permission mode |
| `"ag-ui/snapshot"` | Reading an AG-UI JSON snapshot |
| `"ag-ui/events"` | Opening an AG-UI SSE event stream |

### Protocol error mapping

| Outcome | ACP WebSocket | AG-UI HTTP / SSE |
| --- | --- | --- |
| `authenticate` returns `None` | Upgrade refused with HTTP `401` | HTTP `401` |
| Store raises `PermissionError` | JSON-RPC `-32003` (`Not authorized`) | HTTP `403` |
| Store `load` returns `None` | JSON-RPC `invalid_params` | HTTP `404` |
| Authorized session is not resident | `session/load` restores from `StoredSession` | HTTP `404` |

### Filtering before pagination in SQL stores

Apply ownership or membership filters **before** `ORDER BY`, `LIMIT`, and cursor calculation:

```sql
SELECT session_id, cwd, title, updated_at
FROM sessions
WHERE owner_id = :user_id
  AND (:cwd IS NULL OR cwd = :cwd)
ORDER BY updated_at DESC, session_id
LIMIT :page_size
```

## Enable API-key sign-in for remote TUI clients

Opt in when mounting ACP with an authenticator that accepts the client's bearer
credentials on both WebSocket and HTTPS requests.

```python
from hrns.server import ApiKeyLogin

server.mount_acp(
    app,
    authenticate=authenticate,
    api_key_login=ApiKeyLogin(
        list_providers=list_key_providers,
        save_key=save_provider_key,
    ),
)
```

`list_key_providers(principal, agent_id)` returns the provider IDs that the user
can update. `save_provider_key(principal, agent_id, provider_id, api_key)` receives
the key as a Pydantic `SecretStr` and stores it using the host's credential storage
policy. Both callbacks are async. Check authorization in the save callback if
permissions can change between listing providers and saving the key.

Connect the native TUI to the agent over WSS using bearer authentication, then
run `/login` and select a provider. The TUI sends the key in an authenticated
HTTPS POST to the same origin. On a reverse-proxied deployment, configure the
ASGI server to recognize HTTPS and WSS from trusted proxy headers.

## Serve the browser client with ACP authentication

When hosting the Ratzilla browser client (`hrns-web.zip` or `@xelandernt/hrns-tui`), serve it over
HTTPS on the **same origin** as your ACP mount. Validate both a `Secure`, `HttpOnly` session cookie
and the `Origin` header inside `authenticate`:

```python {title="browser_and_cli_auth.py"}
from starlette.requests import HTTPConnection

ALLOWED_ORIGIN = "https://agents.example.com"


async def authenticate_browser_or_cli(connection: HTTPConnection) -> Principal | None:
    # 1. Native TUI / headless CLI using Bearer token
    auth = connection.headers.get("authorization")
    if auth and auth.startswith("Bearer "):
        return await verify_api_token(auth.removeprefix("Bearer "))

    # 2. Browser client using same-origin HttpOnly session cookie
    if connection.headers.get("origin") != ALLOWED_ORIGIN:  # (1)!
        return None
    session_cookie = connection.cookies.get("hrns_session")
    if not session_cookie:
        return None
    return await verify_session_cookie(session_cookie)
```

1. Comparing `Origin` prevents cross-site WebSocket hijacking when authenticating with cookies.
