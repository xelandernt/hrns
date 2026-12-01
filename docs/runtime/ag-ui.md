---
description: "Observe live hrns agent sessions over read-only AG-UI snapshots and SSE streams with HrnsServer.mount_ag_ui."
---

# Read-only AG-UI observation

[`HrnsServer`][hrns.server.host.HrnsServer] extends [`AcpServer`][hrns.server.acp.host.AcpServer]
by attaching a read-only [`Observation`][hrns.server.ag_ui.Observation] publisher to every live
session and exposing HTTP snapshot + SSE replay routes via
[`mount_ag_ui`][hrns.server.host.HrnsServer.mount_ag_ui]. One ACP client can steer a session while
any number of AG-UI viewers observe it live.

## Installation

=== "uv"

    ```sh
    uv add 'hrns-slim[server,ag-ui]'
    ```

=== "pip"

    ```sh
    pip install 'hrns-slim[server,ag-ui]'
    ```

## Mounting ACP + AG-UI together

```python {title="ag_ui_server.py"}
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
        session = await coder.new_session(cwd="/srv/project")  # (1)!
        await session.submit("Audit repository dependencies")
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app, prefix="/acp")
server.mount_ag_ui(app, prefix="/ag-ui")  # (2)!
```

1. Optional server-started work runs independently of any connected ACP or AG-UI client.
2. Mounts both the snapshot and live SSE routes; pass the same `authenticate=` callback as `mount_acp`.

### Mounted endpoints

| Route | Behavior |
| --- | --- |
| `WS /acp/{agent_id}` | Interactive ACP connection (single attached client per session) |
| `GET /ag-ui/{agent_id}/sessions/{session_id}` | JSON snapshot: `messages` (AG-UI format) + `events` (encoded SSE frames for the active run) |
| `GET /ag-ui/{agent_id}/sessions/{session_id}/events` | Long-lived AG-UI SSE stream (`text/event-stream`) |

Mutation HTTP methods return `405`. Each AG-UI request invokes
`SessionStore.load(..., operation="ag-ui/snapshot")` or `"ag-ui/events"` before reading resident
state. See [Authentication & stores](auth-and-stores.md).

## Consuming snapshots and SSE in Python

```python {title="watch_ag_ui.py"}
import asyncio

import httpx


async def watch_session(base_url: str, agent_id: str, session_id: str, token: str) -> None:
    headers = {"Authorization": f"Bearer {token}"}
    async with httpx.AsyncClient(headers=headers, timeout=None) as client:
        # 1. Fetch a point-in-time snapshot
        snap = await client.get(f"{base_url}/ag-ui/{agent_id}/sessions/{session_id}")
        snap.raise_for_status()
        data = snap.json()
        print("Committed messages:", len(data["messages"]))

        # 2. Stream live AG-UI SSE events (MESSAGES_SNAPSHOT + STATE_SNAPSHOT + active replay + live)
        async with client.stream(
            "GET", f"{base_url}/ag-ui/{agent_id}/sessions/{session_id}/events"
        ) as response:
            response.raise_for_status()
            async for line in response.aiter_lines():
                if line.startswith("data:"):
                    print(line)


asyncio.run(
    watch_session("http://127.0.0.1:8000", "coder", "<session-id>", "example-readonly-token")
)
```

### Snapshot response payload

`GET /ag-ui/{agent_id}/sessions/{session_id}` returns the committed AG-UI messages plus any
encoded SSE frames needed to reconstruct an in-progress run:

```json {title="GET /ag-ui/coder/sessions/{session_id}"}
{
  "messages": [
    { "id": "msg_1", "role": "user", "content": "Audit repository dependencies" },
    { "id": "msg_2", "role": "assistant", "content": "Checking pyproject.toml and Cargo.lock..." }
  ],
  "events": [
    "data: {\"type\":\"RUN_STARTED\",\"threadId\":\"...\",\"runId\":\"...\"}\n\n"
  ]
}
```

## Events, replay, and backpressure

- **Single conversion per run:** each native Pydantic AI run is converted once via
  `AGUIEventStream.transform_stream` and shared across all subscribers.
- **Atomic catch-up:** subscribing atomically delivers `MESSAGES_SNAPSHOT`, `STATE_SNAPSHOT`, the
  active native run's encoded event prefix, and live events with no gaps or duplicates.
- **State snapshot schema:**

```json
{
  "hrns": {
    "sessionId": "...",
    "revision": 2,
    "status": "waiting",
    "activeTurnId": "...",
    "lastOutcome": null
  },
  "readOnly": true
}
```

- **Multi-run turns:** a single turn may span several native runs around approvals or
  `ask_user_question` waits; `status` reports `"waiting"` between native runs.

!!! note "Backpressure & single-worker scope"
    Each subscriber queue holds at most `256` events. A slow viewer is closed on overflow (so it
    cannot stall other observers) and can reconnect for a fresh snapshot + active-run replay.
    Subscriptions, replay buffers, and partial interrupted display history live in memory in the
    single server process.

See also [Pydantic AI's AG-UI documentation](https://pydantic.dev/docs/ai/integrations/ui/ag-ui/).
