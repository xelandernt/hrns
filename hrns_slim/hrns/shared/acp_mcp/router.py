"""Adapt the ACP SDK's native stateless ``mcp/message`` surface to :class:`AcpChannel`.

``agent-client-protocol`` 1.1+ exposes stateless ``mcp_message`` (request) and
``notify_mcp`` (notification) methods directly on its connection and protocol classes.
This module bridges those public SDK methods to :class:`AcpChannel` and converts
:class:`McpOutcome` values to SDK response models without touching connection internals.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Protocol, runtime_checkable

from acp.exceptions import RequestError
from acp.schema import (
    McpError as SdkMcpError,
)
from acp.schema import (
    McpErrorResponse,
    McpResultResponse,
    MessageMcpResponse,
)
from pydantic import BaseModel, JsonValue, TypeAdapter

from .core import (
    MCP_MESSAGE_METHOD,
    AcpChannel,
    JsonObject,
    McpMessageParams,
    McpOutcome,
    McpResultOutcome,
)

__all__ = ["SdkAcpChannel", "mcp_envelope", "outcome_to_sdk"]

_JSON_VALUE = TypeAdapter(JsonValue)
_RESERVED_MCP_KWARGS: frozenset[str] = frozenset(
    {"server_id", "request_id", "method", "params", "session_id", "tool_call_id"}
)


@runtime_checkable
class _McpRequestPeer(Protocol):
    async def mcp_message(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        **kwargs: object,
    ) -> object: ...


@runtime_checkable
class _McpNotificationPeer(Protocol):
    async def notify_mcp(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        **kwargs: object,
    ) -> None: ...


def _extract_meta(meta: JsonObject | None) -> dict[str, object]:
    if not meta:
        return {}
    return {key: value for key, value in meta.items() if key not in _RESERVED_MCP_KWARGS}


def mcp_envelope(
    *,
    server_id: str,
    request_id: str,
    method: str,
    params: Mapping[str, object] | None = None,
    meta: Mapping[str, object] | None = None,
) -> dict[str, object]:
    """Build a wire-shaped ``mcp/message`` envelope dict from SDK handler arguments."""
    envelope: dict[str, object] = {
        "serverId": server_id,
        "requestId": request_id,
        "method": method,
    }
    if params is not None:
        envelope["params"] = dict(params)
    if meta:
        envelope["_meta"] = dict(meta)
    return envelope


def outcome_to_sdk(outcome: McpOutcome) -> MessageMcpResponse:
    """Convert an internal :class:`McpOutcome` to an ACP SDK response model."""
    if isinstance(outcome, McpResultOutcome):
        if outcome.meta is not None:
            return McpResultResponse(result=outcome.result, field_meta=dict(outcome.meta))
        return McpResultResponse(result=outcome.result)
    error_kwargs: dict[str, object] = {
        "code": outcome.error.code,
        "message": outcome.error.message,
    }
    if "data" in outcome.error.model_fields_set:
        error_kwargs["data"] = outcome.error.data
    error = SdkMcpError.model_validate(error_kwargs)
    if outcome.meta is not None:
        return McpErrorResponse(error=error, field_meta=dict(outcome.meta))
    return McpErrorResponse(error=error)


class SdkAcpChannel(AcpChannel):
    """Adapt a public ACP SDK connection (``Client`` or ``Agent``) to :class:`AcpChannel`."""

    def __init__(self, connection: object) -> None:
        self._connection = connection

    @property
    def key(self) -> object:
        return self._connection

    async def send_request(self, method: str, params: JsonObject) -> JsonValue:
        if method != MCP_MESSAGE_METHOD:
            raise RequestError.method_not_found(method)
        envelope = McpMessageParams.model_validate(params)
        if not isinstance(self._connection, _McpRequestPeer):
            raise RuntimeError("the ACP connection does not expose mcp_message")
        inner_params: dict[str, object] | None = (
            dict(envelope.params) if isinstance(envelope.params, Mapping) else None
        )
        response = await self._connection.mcp_message(
            server_id=envelope.server_id,
            request_id=envelope.request_id,
            method=envelope.method,
            params=inner_params,
            **_extract_meta(envelope.meta),
        )
        if isinstance(response, BaseModel):
            return _JSON_VALUE.validate_python(
                response.model_dump(mode="json", by_alias=True, exclude_unset=True)
            )
        return _JSON_VALUE.validate_python(response)

    async def send_notification(self, method: str, params: JsonObject) -> None:
        if method != MCP_MESSAGE_METHOD:
            raise RequestError.method_not_found(method)
        envelope = McpMessageParams.model_validate(params)
        if not isinstance(self._connection, _McpNotificationPeer):
            raise RuntimeError("the ACP connection does not expose notify_mcp")
        inner_params: dict[str, object] | None = (
            dict(envelope.params) if isinstance(envelope.params, Mapping) else None
        )
        await self._connection.notify_mcp(
            server_id=envelope.server_id,
            request_id=envelope.request_id,
            method=envelope.method,
            params=inner_params,
            **_extract_meta(envelope.meta),
        )
