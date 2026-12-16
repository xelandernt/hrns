"""Mount ACP on a FastAPI application."""

from __future__ import annotations

import asyncio
import socket
from collections.abc import AsyncGenerator, Awaitable, Callable
from contextlib import asynccontextmanager, suppress
from functools import partial
from typing import TYPE_CHECKING, TypeAlias

import acp
from fastapi import FastAPI, Request, Response, WebSocket, WebSocketDisconnect
from pydantic import ValidationError
from starlette.requests import ClientDisconnect, HTTPConnection

from ._types import PrincipalT
from .acp.adapter import PydanticAIACPAgent
from .acp.negotiation import AcpProtocolRouter
from .api_key_login import (
    _MAX_BODY_BYTES,
    ApiKeyLogin,
    ApiKeySubmission,
    api_key_login_methods,
)

if TYPE_CHECKING:
    from .acp.host import AcpServer

Authenticator: TypeAlias = Callable[[HTTPConnection], Awaitable[PrincipalT | None]]

# A 9 MiB prompt can expand up to sixfold when JSON escapes control characters.
_ACP_MESSAGE_LIMIT = 64 * 1024 * 1024


class _AcpMessageTooLarge(Exception):
    """An ACP message exceeded the WebSocket bridge's byte limit."""


@asynccontextmanager
async def _acp_streams(
    agent: acp.Agent,
) -> AsyncGenerator[tuple[asyncio.StreamReader, asyncio.StreamWriter], None]:
    """Bridge an ACP adapter to asyncio streams over a socketpair.

    ``acp.AgentSideConnection`` requires real asyncio streams, so the WebSocket
    handler talks to the agent through one end of a socketpair.
    """
    local, remote = socket.socketpair()
    local.setblocking(False)
    remote.setblocking(False)
    local_reader, local_writer = await asyncio.open_connection(sock=local, limit=_ACP_MESSAGE_LIMIT)
    remote_reader, remote_writer = await asyncio.open_connection(sock=remote)

    router = AcpProtocolRouter(agent)
    task = asyncio.create_task(router.run(input_stream=remote_writer, output_stream=remote_reader))
    try:
        yield local_reader, local_writer
    finally:
        detach = getattr(agent, "detach", None)
        if detach is not None:
            detach()
        local_writer.close()
        with suppress(Exception):
            await local_writer.wait_closed()
        task.cancel()
        with suppress(asyncio.CancelledError):
            await task
        remote_writer.close()
        with suppress(Exception):
            await remote_writer.wait_closed()


async def _pump_acp(
    websocket: WebSocket,
    reader: asyncio.StreamReader,
    writer: asyncio.StreamWriter,
) -> None:
    async def client_to_agent() -> None:
        try:
            while True:
                text = await websocket.receive_text()
                payload = text.encode("utf-8")
                if len(payload) > _ACP_MESSAGE_LIMIT:
                    raise _AcpMessageTooLarge
                writer.write(payload + b"\n")
                await writer.drain()
        except WebSocketDisconnect:
            return

    async def agent_to_client() -> None:
        while True:
            try:
                line = await reader.readuntil(b"\n")
            except asyncio.LimitOverrunError as exc:
                raise _AcpMessageTooLarge from exc
            except asyncio.IncompleteReadError:
                return
            await websocket.send_text(line.decode("utf-8").rstrip("\n"))

    tasks = [
        asyncio.create_task(client_to_agent()),
        asyncio.create_task(agent_to_client()),
    ]
    done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    for task in pending:
        task.cancel()
    for task in pending:
        with suppress(asyncio.CancelledError):
            await task
    for task in done:
        with suppress(WebSocketDisconnect, OSError):
            task.result()


async def _deny(websocket: WebSocket, status_code: int) -> None:
    """Refuse the upgrade with an HTTP status, so clients can tell the causes apart."""
    if "websocket.http.response" in websocket.scope.get("extensions", {}):
        await websocket.send_denial_response(Response(status_code=status_code))
    else:
        # Without the denial extension the ASGI server can only answer 403.
        await websocket.close(code=1008)


async def _serve_acp(
    websocket: WebSocket,
    adapter: acp.Agent,
) -> None:
    await websocket.accept()
    code, reason = 1000, ""
    try:
        async with _acp_streams(adapter) as (reader, writer):
            await _pump_acp(websocket, reader, writer)
    except _AcpMessageTooLarge:
        code, reason = 1009, "ACP message exceeds the 64 MiB limit"
    except Exception:
        code, reason = 1011, "ACP WebSocket bridge failed"
        raise
    finally:
        with suppress(OSError, RuntimeError, WebSocketDisconnect):
            await websocket.close(code=code, reason=reason)


def mount_acp_routes(
    server: AcpServer[PrincipalT],
    app: FastAPI,
    *,
    prefix: str,
    authenticate: Authenticator[PrincipalT] | None = None,
    api_key_login: ApiKeyLogin[PrincipalT] | None = None,
) -> None:
    path = prefix.rstrip("/") + "/{agent_id}"
    key_login_route = f"hrns-api-key-login:{path}"
    if api_key_login is not None:
        if authenticate is None:
            raise ValueError("API-key sign-in requires an ACP authenticator")
        _mount_api_key_login(server, app, path, key_login_route, authenticate, api_key_login)

    @app.websocket(path)
    async def acp_endpoint(websocket: WebSocket, agent_id: str) -> None:
        principal = await authenticate(websocket) if authenticate is not None else None
        if authenticate is not None and principal is None:
            await _deny(websocket, 401)
            return
        if not server._running:
            await _deny(websocket, 503)
            return
        entry = server._registrations.get(agent_id)
        if entry is None:
            await _deny(websocket, 404)
            return
        adapter = entry.adapter(principal)
        login = api_key_login
        if (
            login is not None
            and principal is not None
            and websocket.url.scheme == "wss"
            and isinstance(adapter, PydanticAIACPAgent)
        ):
            root = websocket.scope.get("root_path", "").rstrip("/")
            submit_path = root + str(app.url_path_for(key_login_route, agent_id=agent_id))

            adapter._api_key_login_methods = partial(
                api_key_login_methods, login, principal, agent_id, submit_path
            )
        await _serve_acp(websocket, adapter)


def _mount_api_key_login(
    server: AcpServer[PrincipalT],
    app: FastAPI,
    path: str,
    route_name: str,
    authenticate: Authenticator[PrincipalT],
    login: ApiKeyLogin[PrincipalT],
) -> None:
    @app.post(path + "/api-key-login", name=route_name, include_in_schema=False)
    async def submit_key(request: Request, agent_id: str) -> Response:
        if request.url.scheme != "https":
            return Response(status_code=403)
        if not server._running or agent_id not in server._registrations:
            return Response(status_code=404)
        principal = await authenticate(request)
        if principal is None:
            return Response(status_code=401)
        media_type = request.headers.get("content-type", "").partition(";")[0].strip().lower()
        if media_type != "application/json":
            return Response(status_code=415)
        body = bytearray()
        try:
            async for chunk in request.stream():
                if len(body) + len(chunk) > _MAX_BODY_BYTES:
                    return Response(status_code=413)
                body.extend(chunk)
            submission = ApiKeySubmission.model_validate_json(body)
        except (ClientDisconnect, ValidationError):
            return Response(status_code=400)
        if not submission.api_key.get_secret_value().strip():
            return Response(status_code=400)
        try:
            if submission.provider_id not in await login.list_providers(principal, agent_id):
                return Response(status_code=403)
            await login.save_key(principal, agent_id, submission.provider_id, submission.api_key)
        except PermissionError:
            return Response(status_code=403)
        except ValueError:
            return Response(status_code=400)
        except Exception:
            # Callback errors can contain credential material. Keep them out of HTTP and logs.
            return Response(status_code=500)
        return Response(status_code=204)
