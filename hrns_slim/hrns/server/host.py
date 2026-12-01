"""Server with ACP steering and independent read-only AG-UI mounts."""

from __future__ import annotations

from typing import TYPE_CHECKING

from fastapi import FastAPI, HTTPException
from pydantic_ai.messages import ModelMessage
from starlette.requests import HTTPConnection
from starlette.responses import StreamingResponse

from ._types import PrincipalT
from .acp.host import AcpServer
from .acp.store import SessionAccess
from .ag_ui import Observation

if TYPE_CHECKING:
    from .fastapi import Authenticator


class HrnsServer(AcpServer[PrincipalT]):
    """Agent server with ACP interaction and independent read-only AG-UI observation.

    Extends ``AcpServer`` by attaching an AG-UI ``Observation`` publisher to each live
    session and exposing ``mount_ag_ui`` for snapshot and SSE streaming routes.
    """

    def _make_observer(self, session_id: str, history: list[ModelMessage]) -> Observation:
        return Observation(session_id, history)

    def mount_ag_ui(
        self,
        app: FastAPI,
        *,
        prefix: str = "/ag-ui",
        authenticate: Authenticator[PrincipalT] | None = None,
    ) -> None:
        """Mount read-only AG-UI snapshot and SSE event routes onto a FastAPI app.

        Registers ``GET {prefix}/{agent_id}/sessions/{session_id}`` for snapshots and
        ``GET {prefix}/{agent_id}/sessions/{session_id}/events`` for live SSE streams.

        Args:
            app: The FastAPI application to register routes on.
            prefix: URL prefix for the observation endpoints.
            authenticate: Optional async callback resolving an ``HTTPConnection`` to a
                principal, or ``None`` to allow anonymous access.
        """

        async def observation(
            connection: HTTPConnection, agent_id: str, session_id: str, operation: SessionAccess
        ) -> Observation:
            principal = await authenticate(connection) if authenticate is not None else None
            if authenticate is not None and principal is None:
                raise HTTPException(401, "Not authenticated")
            if not self._running:
                raise HTTPException(503, "Server is not running")
            entry = self._registrations.get(agent_id)
            if entry is None:
                raise HTTPException(404, "Session not found")
            try:
                stored = await entry.store.load(
                    session_id, principal=principal, operation=operation
                )
            except PermissionError as exc:
                raise HTTPException(403, "Not authorized") from exc
            if stored is None:
                raise HTTPException(404, "Session not found")
            view = entry.views.get(session_id)
            if view is None or not isinstance(view.observer, Observation):
                raise HTTPException(404, "Session not found")
            return view.observer

        path = prefix.rstrip("/") + "/{agent_id}/sessions/{session_id}"

        @app.get(path, description="Read-only AG-UI snapshot. Does not execute an agent.")
        async def snapshot(
            connection: HTTPConnection, agent_id: str, session_id: str
        ) -> dict[str, object]:
            publisher = await observation(connection, agent_id, session_id, "ag-ui/snapshot")
            return publisher.snapshot()

        @app.get(path + "/events", description="Read-only AG-UI SSE. Accepts no client mutations.")
        async def events(
            connection: HTTPConnection, agent_id: str, session_id: str
        ) -> StreamingResponse:
            publisher = await observation(connection, agent_id, session_id, "ag-ui/events")

            async def stream():
                async with publisher.subscribe() as subscription:
                    async for event in subscription:
                        yield event

            return StreamingResponse(
                stream(),
                media_type="text/event-stream",
                headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
            )
