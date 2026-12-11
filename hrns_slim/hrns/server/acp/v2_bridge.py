"""Serve an ACP v2 connection from the v1 adapter.

Until the runtime speaks v2 natively, this bridge is the server's v2 leg. The adapter
keeps emitting v1 session updates and the ``hrns/session/state`` extension; the bridge
converts both. A v2 client therefore sees standard ``state_update`` snapshots for
execution state and standard session updates for everything else, with no ``_meta``
keys and no custom notification.

What the v2 schema has no place for, this bridge does not invent. Client filesystem and
terminal capabilities are v1-only, so the v2 leg serves tools from the workspace.
Plan, compaction, notices and available-command updates are baseline in v2, so they keep
flowing. A v2 client may still receive the ``hrns/skills`` metadata, which is prompt
plumbing rather than usage or execution state.
"""

from __future__ import annotations

import logging
import uuid
from collections.abc import Callable, Mapping, Sequence
from typing import Protocol, TypeAlias, TypeVar, runtime_checkable

from acp import schema as v1
from acp.exceptions import RequestError
from acp.experimental import v2
from acp.experimental.v2 import AgentSideConnection
from acp.interfaces import Agent as AcpAgent
from acp.interfaces import Client as AcpClient
from acp.meta import PROTOCOL_VERSION as V1_PROTOCOL_VERSION
from pydantic import BaseModel, TypeAdapter

from .content import PromptContentBlock

_logger = logging.getLogger(__name__)

__all__ = ["AcpV2Bridge", "bridge_factory"]

_V2 = v2.schema

_V2ConfigOption: TypeAlias = (
    _V2.SelectSessionConfigOption | _V2.BooleanSessionConfigOption | _V2.OtherSessionConfigOption
)
_V2AuthMethod: TypeAlias = _V2.TerminalAuthMethod | _V2.AgentAuthMethod | _V2.OtherAuthMethod
_V2StateUpdate: TypeAlias = (
    _V2.RunningSessionStateUpdate
    | _V2.RequiresActionSessionStateUpdate
    | _V2.IdleSessionStateUpdate
)
_V2SessionUpdate: TypeAlias = (
    _V2.UserMessageChunk
    | _V2.UserMessageUpdate
    | _V2.AgentMessageChunk
    | _V2.AgentMessageUpdate
    | _V2.AgentThoughtChunk
    | _V2.AgentThoughtUpdate
    | _V2.ToolCallContentChunkUpdate
    | _V2.SessionToolCallUpdate
    | _V2.SessionTerminalUpdate
    | _V2.SessionTerminalOutputChunk
    | _V2.SessionPlanUpdate
    | _V2.SessionPlanRemovedUpdate
    | _V2.AvailableCommandsUpdate
    | _V2.ConfigOptionUpdate
    | _V2.SessionInfoUpdate
    | _V2.UsageUpdate
    | _V2.SessionNotice
    | _V2.SessionCompactionUpdate
    | _V2.SessionCompactionSummaryChunk
    | _V2.SessionSubagentUpdate
    | _V2.SessionMessageUpdate
    | _V2.SessionMessageChunkUpdate
    | _V2.OtherSessionUpdate
    | _V2StateUpdate
)
_V1McpServer: TypeAlias = v1.HttpMcpServer | v1.SseMcpServer | v1.AcpMcpServer | v1.McpServerStdio
_ModelT = TypeVar("_ModelT", bound=BaseModel)


@runtime_checkable
class _SupportsSessionUsage(Protocol):
    def session_last_usage(self, session_id: str) -> v1.Usage | None: ...


@runtime_checkable
class _SupportsPromptMessageId(Protocol):
    async def prompt_with_message_id(
        self, session_id: str, prompt: list[PromptContentBlock]
    ) -> tuple[v1.PromptResponse, str]: ...


#: ``hrns/session/state`` is served as a standard v2 ``state_update`` instead.
_STATE_NOTIFICATION = "hrns/session/state"

#: Updates whose v2 counterpart has the same name and fields.
_SAME_NAME_UPDATES: frozenset[str] = frozenset(
    {
        "AgentMessageChunk",
        "AgentThoughtChunk",
        "AvailableCommandsUpdate",
        "SessionInfoUpdate",
        "UsageUpdate",
        "UserMessageChunk",
    }
)

#: v1 update name to v2 name where the two schemas disagree.
_RENAMED_UPDATES: Mapping[str, str] = {
    "AgentPlanContentUpdate": "SessionPlanUpdate",
    "AgentPlanRemovedUpdate": "SessionPlanRemovedUpdate",
    "SessionUpdateCompactionUpdate": "SessionCompactionUpdate",
    "SessionUpdateCompactionSummaryChunk": "SessionCompactionSummaryChunk",
    "SessionUpdateNotice": "SessionNotice",
    "SessionUpdateSessionMessage": "SessionMessageUpdate",
    "SessionUpdateSessionMessageChunk": "SessionMessageChunkUpdate",
    "SessionUpdateSubagentUpdate": "SessionSubagentUpdate",
    "ToolCallProgress": "SessionToolCallUpdate",
    "ToolCallStart": "SessionToolCallUpdate",
}

#: Updates v2 dropped. Modes became configuration options, prompt suggestions and the
#: cursor channel are v1-only, and plan entries are only sent in their v2 content form.
_DROPPED_UPDATES: frozenset[str] = frozenset(
    {
        "AgentPlanUpdate",
        "CurrentModeUpdate",
        "SessionUpdateCursorUpdate",
        "SessionUpdatePromptSuggestionsUpdate",
    }
)

#: Streaming updates whose v2 form requires the message id v1 leaves optional.
_CHUNK_ROLES: Mapping[str, str] = {
    "AgentMessageChunk": "agent",
    "AgentThoughtChunk": "thought",
    "UserMessageChunk": "user",
}

#: Updates that end the current assistant message, so the next chunk starts a new one.
_MESSAGE_BREAKS: frozenset[str] = frozenset({"ToolCallProgress", "ToolCallStart"})


_T = TypeVar("_T")


def _required(value: _T | None, what: str) -> _T:
    """Return an adapter result the v1 protocol types as optional.

    ``acp.Agent`` declares several session methods as returning ``None`` on refusal;
    the hrns adapter always answers with a response, so a ``None`` here is a bug in the
    adapter rather than something a v2 client should see.
    """
    if value is None:
        raise RequestError.internal_error({"reason": f"the ACP adapter returned no {what}"})
    return value


#: An elicitation response is a union, so it needs an adapter rather than a class call.
_CREATE_ELICITATION_RESPONSE = TypeAdapter(v1.CreateElicitationResponse)
_V1_MCP_RESPONSE = TypeAdapter(v1.MessageMcpResponse)
_V1_PROMPT_BLOCK = TypeAdapter(PromptContentBlock)
_V2_SESSION_UPDATE_ADAPTERS: dict[str, TypeAdapter[_V2SessionUpdate]] = {
    name: TypeAdapter(getattr(_V2, name))
    for name in (*_SAME_NAME_UPDATES, *_RENAMED_UPDATES.values())
}


def _payload(model: BaseModel) -> dict[str, object]:
    return model.model_dump(
        mode="json", by_alias=True, exclude_none=True, exclude={"session_update"}
    )


def _renamed(payload: dict[str, object], renames: Mapping[str, str] | None) -> dict[str, object]:
    if not renames:
        return payload
    return {renames.get(key, key): value for key, value in payload.items()}


def _convert(
    target: type[_ModelT], model: BaseModel, *, renames: Mapping[str, str] | None = None
) -> _ModelT:
    """Validate a model's JSON as the given target model.

    The two schemas agree on most shapes; where they disagree they disagree loudly,
    which is why this raises instead of guessing.
    """
    return target.model_validate(_renamed(_payload(model), renames))


def _convert_many(
    target: type[_ModelT], models: Sequence[BaseModel] | None
) -> list[_ModelT] | None:
    if models is None:
        return None
    return [target.model_validate(_payload(model)) for model in models]


def _config_options(
    options: Sequence[v1.SessionConfigOptionSelect | v1.SessionConfigOptionBoolean] | None,
) -> list[_V2ConfigOption] | None:
    if options is None:
        return None
    renames = {"id": "configId"}
    converted: list[_V2ConfigOption] = []
    for option in options:
        if option.type == "select":
            payload = _renamed(_payload(option), renames)
            payload["options"] = [
                _renamed(_payload(choice), {"group": "groupId"}) for choice in option.options
            ]
            converted.append(_V2.SelectSessionConfigOption.model_validate(payload))
        elif option.type == "boolean":
            converted.append(_convert(_V2.BooleanSessionConfigOption, option, renames=renames))
        else:
            converted.append(_convert(_V2.OtherSessionConfigOption, option, renames=renames))
    return converted


def _mcp_servers(servers: Sequence[BaseModel] | None) -> list[_V1McpServer] | None:
    """Convert v2 MCP servers into the v1 union the adapter expects."""
    if not servers:
        return None
    converted: list[_V1McpServer] = []
    for server in servers:
        name = type(server).__name__
        if name == "StdioMcpServer":
            raw = _payload(server)
            raw.pop("type", None)
            raw.setdefault("args", [])
            raw.setdefault("env", [])
            converted.append(v1.McpServerStdio.model_validate(raw))
        elif name == "HttpMcpServer":
            raw = _payload(server)
            raw.setdefault("headers", [])
            converted.append(v1.HttpMcpServer.model_validate(raw))
        elif name == "AcpMcpServer":
            converted.append(v1.AcpMcpServer.model_validate(_payload(server)))
        else:
            raise RequestError.invalid_params({"reason": f"unsupported MCP server {name}"})
    return converted


def _client_capabilities(capabilities: _V2.ClientCapabilities | None) -> v1.ClientCapabilities:
    """Translate v2 client capabilities into the v1 shape the runtime reads.

    A v2 client has no filesystem or terminal methods, so those stay unset and the
    runtime serves both from the workspace. Plans, compaction, notices, and subagent
    sessions are baseline in v2 and elicitation is advertised by the client, so all keep
    flowing to the v1 runtime.
    """
    payload: dict[str, object] = {
        "plan": {},
        "session": {"compaction": {}, "notices": {}},
        "subagents": {},
    }
    if capabilities is None:
        return v1.ClientCapabilities.model_validate(payload)
    if capabilities.elicitation is not None:
        payload["elicitation"] = _payload(capabilities.elicitation)
    if capabilities.auth is not None:
        auth_payload = _payload(capabilities.auth)
        if "terminal" in auth_payload:
            auth_payload["terminal"] = auth_payload["terminal"] is not None
        payload["auth"] = auth_payload
    return v1.ClientCapabilities.model_validate(payload)


def _agent_capabilities(capabilities: v1.AgentCapabilities | None) -> _V2.AgentCapabilities:
    if capabilities is None:
        return _V2.AgentCapabilities()
    payload: dict[str, object] = {}
    if capabilities.auth is not None:
        payload["auth"] = _payload(capabilities.auth)
    if capabilities.providers is not None:
        payload["providers"] = _payload(capabilities.providers)
    session = capabilities.session_capabilities
    advertised: dict[str, object] = {}
    if session is not None:
        advertised.update(
            {
                key: _payload(getattr(session, key))
                for key in ("delete", "additional_directories", "fork")
                if getattr(session, key, None) is not None
            }
        )
    mcp = capabilities.mcp_capabilities
    if mcp is not None:
        mcp_caps: dict[str, object] = {"stdio": {}}
        if mcp.acp:
            mcp_caps["acp"] = {}
        if mcp.http:
            mcp_caps["http"] = {}
        advertised["mcp"] = mcp_caps
    if advertised:
        payload["session"] = advertised
    return _V2.AgentCapabilities.model_validate(payload)


def _auth_methods(methods: Sequence[BaseModel] | None) -> list[_V2AuthMethod]:
    """Convert v1 auth methods, whose ``id`` is ``methodId`` in v2."""
    if not methods:
        return []
    converted: list[_V2AuthMethod] = []
    for method in methods:
        name = type(method).__name__
        raw = _renamed(_payload(method), {"id": "methodId"})
        env = raw.get("env")
        if isinstance(env, dict):
            raw["env"] = [{"name": k, "value": v} for k, v in env.items()]
        if name == "AuthMethodAgent":
            converted.append(_V2.AgentAuthMethod.model_validate(raw))
        elif name == "TerminalAuthMethod":
            converted.append(_V2.TerminalAuthMethod.model_validate(raw))
    return converted


def _content_blocks(blocks: Sequence[BaseModel]) -> list[PromptContentBlock]:
    """Convert v2 prompt blocks into the v1 blocks the adapter accepts."""
    converted: list[PromptContentBlock] = []
    for block in blocks:
        name = type(block).__name__
        if getattr(v1, name, None) is None:
            raise RequestError.invalid_params({"reason": f"unsupported prompt block {name}"})
        converted.append(_V1_PROMPT_BLOCK.validate_python(_payload(block)))
    return converted


def _stop_reason(outcome: object) -> str | None:
    return outcome if isinstance(outcome, str) else None


def bind_adapter(adapter: AcpAgent, conn: AcpClient) -> None:
    """Connect the bridged v1 client view to the adapter."""
    adapter.on_connect(conn)


class AcpV2Bridge(AcpClient):
    """One ACP v2 connection over the v1 adapter.

    Implements ACP v2's agent handlers and, from the adapter's point of view, the v1
    client the adapter talks back through.
    """

    def __init__(
        self,
        adapter: AcpAgent,
        connection: AgentSideConnection,
    ) -> None:
        self._adapter = adapter
        self._connection = connection
        #: Active turn per session, read from ``hrns/session/state``.
        self._turns: dict[str, str | None] = {}
        #: Message id per (session, role), rotated when the turn changes.
        self._messages: dict[tuple[str, str], str] = {}
        bind_adapter(adapter, self)

    # -- v1 client: the adapter's view of this connection ---------------------

    def on_connect(self, conn: AcpAgent) -> None:
        """The adapter is supplied at construction; ACP never calls this here."""

    async def session_update(self, session_id: str, update: BaseModel, **kwargs: object) -> None:
        translated = self._translate(session_id, update)
        if translated is not None:
            await self._connection.session_update(session_id=session_id, update=translated)

    async def ext_notification(self, method: str, params: dict[str, object]) -> None:
        if method == _STATE_NOTIFICATION:
            await self._publish_state(params)
            return
        await self._connection.send_extension_notification(method, params)

    async def ext_method(self, method: str, params: dict[str, object]) -> dict[str, object]:
        return await self._connection.send_extension_request(method, params)

    async def request_permission(
        self,
        session_id: str,
        tool_call: v1.ToolCallUpdate,
        options: list[v1.PermissionOption],
        **kwargs: object,
    ) -> v1.RequestPermissionResponse:
        response = await self._connection.request_permission(
            session_id=session_id,
            title=tool_call.title or tool_call.name or "Approval required",
            options=_convert_many(_V2.PermissionOption, options) or [],
            subject=_V2.ToolCallPermissionSubjectVariant(
                type="tool_call", tool_call=_convert(_V2.ToolCallUpdate, tool_call)
            ),
        )
        return v1.RequestPermissionResponse.model_validate(_payload(response))

    async def create_elicitation(
        self, message: str, mode: v1.ElicitationMode, **kwargs: object
    ) -> v1.CreateElicitationResponse:
        url = getattr(mode, "url", None)
        requested_schema = getattr(mode, "requested_schema", None)
        response = await self._connection.create_elicitation(
            message=message,
            mode="url" if url is not None else "form",
            session_id=getattr(mode, "session_id", None),
            request_id=getattr(mode, "request_id", None),
            tool_call_id=getattr(mode, "tool_call_id", None),
            requested_schema=_V2.ElicitationSchema.model_validate(_payload(requested_schema))
            if isinstance(requested_schema, BaseModel)
            else None,
            elicitation_id=getattr(mode, "elicitation_id", None),
            url=url,
        )
        return _CREATE_ELICITATION_RESPONSE.validate_python(_payload(response))

    async def complete_elicitation(self, elicitation_id: str, **kwargs: object) -> None:
        await self._connection.complete_elicitation(elicitation_id)

    async def auth_status_update(
        self,
        state: str,
        accounts: list[v1.AuthAccount] | None = None,
        **kwargs: object,
    ) -> None:
        """A v2 client has no auth-status channel; the v1 runtime sends none."""

    def _unsupported(self, method: str) -> RequestError:
        return RequestError.method_not_found(method)

    async def mcp_message(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        session_id: str | None = None,
        tool_call_id: str | None = None,
        **kwargs: object,
    ) -> v1.MessageMcpResponse:
        # v2 MessageMcpRequest omits v1's session_id / tool_call_id fields.
        response = await self._connection.mcp_message(
            server_id=server_id,
            request_id=request_id,
            method=method,
            params=params,
            **kwargs,
        )
        dumped = response.model_dump(mode="json", by_alias=True, exclude_unset=True)
        if dumped.get("_meta") is None:
            dumped.pop("_meta", None)
        return _V1_MCP_RESPONSE.validate_python(dumped)

    async def read_text_file(
        self,
        session_id: str,
        path: str,
        line: int | None = None,
        limit: int | None = None,
        **kwargs: object,
    ) -> v1.ReadTextFileResponse:
        raise self._unsupported("fs/read_text_file")

    async def write_text_file(
        self, session_id: str, path: str, content: str, **kwargs: object
    ) -> v1.WriteTextFileResponse | None:
        raise self._unsupported("fs/write_text_file")

    async def create_terminal(
        self,
        session_id: str,
        command: str,
        args: list[str] | None = None,
        env: list[v1.EnvVariable] | None = None,
        cwd: str | None = None,
        output_byte_limit: int | None = None,
        **kwargs: object,
    ) -> v1.CreateTerminalResponse:
        raise self._unsupported("terminal/create")

    async def terminal_output(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> v1.TerminalOutputResponse:
        raise self._unsupported("terminal/output")

    async def release_terminal(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> v1.ReleaseTerminalResponse | None:
        raise self._unsupported("terminal/release")

    async def wait_for_terminal_exit(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> v1.WaitForTerminalExitResponse:
        raise self._unsupported("terminal/wait_for_exit")

    async def kill_terminal(
        self, session_id: str, terminal_id: str, **kwargs: object
    ) -> v1.KillTerminalResponse | None:
        raise self._unsupported("terminal/kill")

    # -- translation ---------------------------------------------------------

    def _message_id(self, session_id: str, role: str) -> str:
        key = (session_id, role)
        message = self._messages.get(key)
        if message is None:
            message = uuid.uuid4().hex
            self._messages[key] = message
        return message

    def _translate(self, session_id: str, update: BaseModel) -> _V2SessionUpdate | None:
        """Return the v2 form of a v1 session update, or ``None`` when v2 dropped it."""
        if isinstance(update, v1.ConfigOptionUpdate):
            return _V2.ConfigOptionUpdate(
                config_options=_config_options(update.config_options) or [],
                field_meta=update.field_meta,
            )
        name = type(update).__name__
        if name in _DROPPED_UPDATES:
            return None
        target = name if name in _SAME_NAME_UPDATES else _RENAMED_UPDATES.get(name)
        adapter = _V2_SESSION_UPDATE_ADAPTERS.get(target) if target is not None else None
        if adapter is None:
            _logger.warning(
                "ACP v2 leg dropped an unmapped session update %s for session %s",
                name,
                session_id,
            )
            return None
        payload = _payload(update)
        if name in _MESSAGE_BREAKS:
            # A tool call ends the assistant message that ran it.
            self._messages.pop((session_id, "agent"), None)
            self._messages.pop((session_id, "thought"), None)
        if name == "SessionUpdateSubagentUpdate":
            child_id = getattr(update, "session_id", None)
            state_obj = getattr(update, "state", None)
            if isinstance(child_id, str) and getattr(state_obj, "state", None) == "idle":
                for key in [key for key in self._messages if key[0] == child_id]:
                    del self._messages[key]
        role = _CHUNK_ROLES.get(name)
        if role is not None and "messageId" not in payload:
            payload["messageId"] = self._message_id(session_id, role)
        return adapter.validate_python(payload)

    def _session_usage(self, session_id: str) -> _V2.Usage | None:
        if not isinstance(self._adapter, _SupportsSessionUsage):
            return None
        usage = self._adapter.session_last_usage(session_id)
        return _convert(_V2.Usage, usage) if usage is not None else None

    def _state_update(self, session_id: str, state: Mapping[str, object]) -> _V2StateUpdate | None:
        status = state.get("status")
        if status == "running":
            return _V2.RunningSessionStateUpdate()
        if status == "waiting":
            return _V2.RequiresActionSessionStateUpdate()
        if status != "idle":
            return None
        return _V2.IdleSessionStateUpdate(
            stop_reason=_stop_reason(state.get("lastOutcome")),
            usage=self._session_usage(session_id),
        )

    async def _publish_state(self, state: Mapping[str, object]) -> None:
        session_id = state.get("sessionId")
        if not isinstance(session_id, str):
            return
        turn = state.get("activeTurnId")
        turn_id = turn if isinstance(turn, str) else None
        if self._turns.get(session_id) != turn_id:
            self._turns[session_id] = turn_id
            for key in [key for key in self._messages if key[0] == session_id]:
                del self._messages[key]
        update = self._state_update(session_id, state)
        if update is not None:
            await self._connection.session_update(session_id=session_id, update=update)

    @staticmethod
    def _meta(response: BaseModel) -> dict[str, object] | None:
        raw_meta = getattr(response, "field_meta", None)
        meta = dict(raw_meta) if isinstance(raw_meta, dict) else {}
        meta.pop(_STATE_NOTIFICATION, None)
        return meta or None

    # -- v2 agent handlers ---------------------------------------------------

    async def handle_extension_request(
        self, method: str, params: dict[str, object] | None
    ) -> dict[str, object]:
        return await self._adapter.ext_method(method, params or {})

    async def handle_extension_notification(
        self, method: str, params: dict[str, object] | None
    ) -> None:
        await self._adapter.ext_notification(method, params or {})

    async def initialize(
        self,
        protocol_version: int,
        info: _V2.Implementation,
        capabilities: _V2.ClientCapabilities | None = None,
        **kwargs: object,
    ) -> _V2.InitializeResponse:
        response = await self._adapter.initialize(
            protocol_version=V1_PROTOCOL_VERSION,
            client_capabilities=_client_capabilities(capabilities),
            client_info=_convert(v1.Implementation, info),
        )
        return _V2.InitializeResponse(
            protocol_version=v2.PROTOCOL_VERSION,
            info=_convert(_V2.Implementation, response.agent_info)
            if response.agent_info is not None
            else _V2.Implementation(name="hrns", version="0.1.0"),
            capabilities=_agent_capabilities(response.agent_capabilities),
            auth_methods=_auth_methods(response.auth_methods),
        )

    async def new_session(
        self,
        cwd: str,
        additional_directories: list[str] | None = None,
        mcp_servers: list[BaseModel] | None = None,
        **kwargs: object,
    ) -> _V2.NewSessionResponse:
        response = _required(
            await self._adapter.new_session(
                cwd=cwd,
                additional_directories=additional_directories,
                mcp_servers=_mcp_servers(mcp_servers),
            ),
            "session",
        )
        await self._publish_state((response.field_meta or {}).get(_STATE_NOTIFICATION, {}))
        return _V2.NewSessionResponse(
            session_id=response.session_id,
            config_options=_config_options(response.config_options),
            field_meta=self._meta(response),
        )

    async def resume_session(
        self,
        session_id: str,
        cwd: str,
        additional_directories: list[str] | None = None,
        mcp_servers: list[BaseModel] | None = None,
        **kwargs: object,
    ) -> _V2.ResumeSessionResponse:
        # v2 replaced session/load with session/resume; the v1 leg's attach-with-replay
        # is exactly that operation, so the bridge uses it rather than the v1
        # session/resume the adapter does not implement.
        response = _required(
            await self._adapter.load_session(
                cwd=cwd,
                session_id=session_id,
                additional_directories=additional_directories,
                mcp_servers=_mcp_servers(mcp_servers),
            ),
            "session",
        )
        state = dict(response.field_meta or {}).get(_STATE_NOTIFICATION)
        if isinstance(state, dict):
            await self._publish_state(state)
        return _V2.ResumeSessionResponse(
            config_options=_config_options(response.config_options),
            field_meta=self._meta(response),
        )

    async def fork_session(
        self,
        session_id: str,
        cwd: str,
        additional_directories: list[str] | None = None,
        mcp_servers: list[BaseModel] | None = None,
        **kwargs: object,
    ) -> _V2.ForkSessionResponse:
        # v2's ForkSessionRequest does not currently define cursorId; forward it if a
        # future SDK adds it to kwargs so adapter.fork_session rejects it consistently.
        raw_cursor = kwargs.get("cursor_id")
        cursor_id = raw_cursor if isinstance(raw_cursor, str) else None
        response = await self._adapter.fork_session(
            session_id=session_id,
            cwd=cwd,
            cursor_id=cursor_id,
            additional_directories=additional_directories,
            mcp_servers=_mcp_servers(mcp_servers),
        )
        return _V2.ForkSessionResponse(
            session_id=response.session_id,
            config_options=_config_options(response.config_options),
            field_meta=self._meta(response),
        )

    async def list_sessions(
        self, cwd: str | None = None, cursor: str | None = None, **kwargs: object
    ) -> _V2.ListSessionsResponse:
        response = await self._adapter.list_sessions(cwd=cwd, cursor=cursor)
        return _V2.ListSessionsResponse(
            sessions=_convert_many(_V2.SessionInfo, response.sessions) or [],
            next_cursor=response.next_cursor,
        )

    def _drop_session_messages(self, session_id: str) -> None:
        for key in [key for key in self._messages if key[0] == session_id]:
            del self._messages[key]

    async def close_session(self, session_id: str, **kwargs: object) -> _V2.CloseSessionResponse:
        await self._adapter.close_session(session_id=session_id)
        self._turns.pop(session_id, None)
        self._drop_session_messages(session_id)
        return _V2.CloseSessionResponse()

    async def delete_session(self, session_id: str, **kwargs: object) -> _V2.DeleteSessionResponse:
        await self._adapter.delete_session(session_id=session_id)
        self._turns.pop(session_id, None)
        self._drop_session_messages(session_id)
        return _V2.DeleteSessionResponse()

    async def set_config_option(
        self,
        config_id: str,
        session_id: str,
        value: str | bool,
        type: str | None = None,
        **kwargs: object,
    ) -> _V2.SetSessionConfigOptionResponse:
        response = _required(
            await self._adapter.set_config_option(
                session_id=session_id,
                config_id=config_id,
                value=value,
            ),
            "config options",
        )
        return _V2.SetSessionConfigOptionResponse(
            config_options=_config_options(response.config_options) or [],
        )

    async def prompt(
        self,
        session_id: str,
        prompt: list[BaseModel],
        **kwargs: object,
    ) -> _V2.PromptResponse:
        # Prefer the id the runtime assigned to this prompt's echoed UserMessageChunk;
        # fall back to a fresh id for adapters that do not report one.
        fallback_id = uuid.uuid4().hex
        self._messages[(session_id, "user")] = fallback_id
        blocks = _content_blocks(prompt)
        if isinstance(self._adapter, _SupportsPromptMessageId):
            _, message_id = await self._adapter.prompt_with_message_id(session_id, blocks)
            return _V2.PromptResponse(message_id=message_id)
        response = await self._adapter.prompt(session_id=session_id, prompt=blocks)
        raw_meta = getattr(response, "field_meta", None)
        assigned = raw_meta.get("hrns/prompt/messageId") if isinstance(raw_meta, dict) else None
        message_id = assigned if isinstance(assigned, str) and assigned else fallback_id
        return _V2.PromptResponse(message_id=message_id)

    async def cancel_session(self, session_id: str, **kwargs: object) -> None:
        await self._adapter.cancel(session_id=session_id)

    async def notify_mcp(
        self,
        server_id: str,
        request_id: str,
        method: str,
        params: dict[str, object] | None = None,
        **kwargs: object,
    ) -> None:
        await self._adapter.notify_mcp(
            server_id=server_id, request_id=request_id, method=method, params=params
        )

    async def list_providers(self, **kwargs: object) -> _V2.ListProvidersResponse:
        response = await self._adapter.list_providers()
        return _V2.ListProvidersResponse.model_validate(_payload(response))

    async def set_provider(
        self,
        provider_id: str,
        api_type: str,
        base_url: str,
        headers: dict[str, str] | None = None,
        **kwargs: object,
    ) -> _V2.SetProviderResponse:
        response = await self._adapter.set_provider(
            provider_id=provider_id,
            api_type=api_type,
            base_url=base_url,
            headers=headers,
        )
        return _V2.SetProviderResponse.model_validate(_payload(response))

    async def disable_provider(
        self, provider_id: str, **kwargs: object
    ) -> _V2.DisableProviderResponse:
        response = await self._adapter.disable_provider(provider_id=provider_id)
        return _V2.DisableProviderResponse.model_validate(_payload(response))

    async def login(self, method_id: str, **kwargs: object) -> _V2.LoginAuthResponse:
        await self._adapter.authenticate(method_id=method_id)
        return _V2.LoginAuthResponse()

    async def logout(self, **kwargs: object) -> _V2.LogoutAuthResponse:
        await self._adapter.logout()
        return _V2.LogoutAuthResponse()


def bridge_factory(
    adapter: AcpAgent,
) -> Callable[[AgentSideConnection], AcpV2Bridge]:
    """Build the factory the protocol router calls for one v2 connection."""

    def factory(connection: AgentSideConnection) -> AcpV2Bridge:
        return AcpV2Bridge(adapter, connection)

    return factory
