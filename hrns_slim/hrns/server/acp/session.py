"""Per-session value types: client setup, run configuration, live state, and documents."""

from __future__ import annotations

from collections.abc import Awaitable, Hashable, Sequence
from dataclasses import dataclass, field
from decimal import Decimal
from typing import Generic, Protocol, TypeAlias

from acp import Client, schema
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.messages import ModelMessage
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import AbstractToolset
from pydantic_ai.workspaces import WorkspaceBackend, WorkspaceRef

from hrns.server.capabilities import PlanStore
from hrns.shared.acp_mcp import AcpChannel, McpOverAcpCaller
from hrns.shared.config import PermissionMode

# A single MCP server configuration, in any of the transports ACP carries.
McpServer: TypeAlias = (
    schema.HttpMcpServer | schema.SseMcpServer | schema.AcpMcpServer | schema.McpServerStdio
)

# MCP server configuration list, as carried by ACP session methods.
McpServers: TypeAlias = list[McpServer] | None

# A single ``session/update`` payload. The adapter records these per session so
# ``session/load`` can replay them verbatim.
SessionUpdate: TypeAlias = (
    schema.UserMessageChunk
    | schema.AgentMessageChunk
    | schema.AgentThoughtChunk
    | schema.ToolCallStart
    | schema.ToolCallProgress
    | schema.AgentPlanUpdate
    | schema.AgentPlanContentUpdate
    | schema.AgentPlanRemovedUpdate
    | schema.AvailableCommandsUpdate
    | schema.ConfigOptionUpdate
    | schema.SessionInfoUpdate
    | schema.UsageUpdate
    | schema.SessionUpdateCompactionUpdate
    | schema.SessionUpdateCompactionSummaryChunk
    | schema.SessionUpdateNotice
    | schema.SessionUpdateCursorUpdate
    | schema.SessionUpdateSubagentUpdate
    | schema.SessionUpdateSessionMessage
    | schema.SessionUpdateSessionMessageChunk
)

#: Anchor types emitted by ``SessionRuntime`` for ACP session cursors.
CursorAnchor: TypeAlias = schema.CursorAnchor1 | schema.CursorAnchor2 | schema.CursorAnchor5


@dataclass(frozen=True, kw_only=True)
class StoredCursor:
    """A persisted ACP session cursor pointing to a forkable position in session history."""

    cursor_id: str
    anchor: CursorAnchor
    history_len: int
    transcript_len: int
    forkable: bool = True


@dataclass(frozen=True, kw_only=True)
class StoredSubagent:
    """A finished background subagent that a message can continue."""

    task_id: str
    agent_name: str
    title: str
    description: str | None
    #: The ``delegate_task`` call that first started it.
    tool_call_id: str
    model_id: str | None
    effort: str | None
    #: Its message history as compressed JSON. Sessions are saved as a whole and rarely need it.
    history: str


@dataclass(frozen=True, kw_only=True)
class AcpSession:
    """Connection-owned resources for one ACP attachment."""

    cwd: str
    mcp_servers: list[McpServer]
    client_capabilities: schema.ClientCapabilities | None
    client: Client
    session_id: str
    mcp_caller: McpOverAcpCaller | None = None
    mcp_channel: AcpChannel | None = None


@dataclass(frozen=True, kw_only=True)
class AcpSessionConfig(Generic[AgentDepsT]):
    """Per-session run configuration returned by a ``session_config`` factory."""

    deps: AgentDepsT
    capabilities: Sequence[AbstractCapability[AgentDepsT]] | None = None
    toolsets: Sequence[AbstractToolset[AgentDepsT]] | None = None
    workspace: WorkspaceBackend | WorkspaceRef | None = None
    #: Initial Code Mode setting for new sessions. ``None`` leaves the option unavailable.
    code_mode_default: bool | None = None


@dataclass(frozen=True, kw_only=True)
class AcpAttachmentConfig(Generic[AgentDepsT]):
    """Only toolsets may be supplied by a client attachment."""

    toolsets: Sequence[AbstractToolset[AgentDepsT]] = ()


class AttachmentConfigFunc(Protocol[AgentDepsT]):
    """Factory mapping an ACP session's setup to its run configuration; may be sync or async."""

    def __call__(
        self, session: AcpSession, /
    ) -> AcpAttachmentConfig[AgentDepsT] | Awaitable[AcpAttachmentConfig[AgentDepsT]]: ...


@dataclass(frozen=True, kw_only=True)
class SessionContext:
    """Authoritative server configuration, independent of an ACP connection."""

    agent_id: str
    session_id: str
    cwd: str


class SessionConfigFunc(Protocol[AgentDepsT]):
    """Configure dependencies and workspace once, independently of a client."""

    def __call__(
        self, session: SessionContext, /
    ) -> AcpSessionConfig[AgentDepsT] | Awaitable[AcpSessionConfig[AgentDepsT]]: ...


@dataclass(kw_only=True)
class SessionState(Generic[AgentDepsT]):
    """Conversation configuration and committed history."""

    session_id: str
    config: AcpSessionConfig[AgentDepsT]
    cwd: str
    history: list[ModelMessage] = field(default_factory=list[ModelMessage])
    transcript: list[SessionUpdate] = field(default_factory=list[SessionUpdate])
    subagent_updates: dict[str, list[SessionUpdate]] = field(
        default_factory=dict[str, list[SessionUpdate]]
    )
    # Finished background subagents that can continue, keyed by child session id.
    subagents: dict[str, StoredSubagent] = field(default_factory=dict[str, StoredSubagent])
    cursors: list[StoredCursor] = field(default_factory=list[StoredCursor])
    # The model the client selected via the ``model`` config option, or ``None`` to use the
    # agent's own model. Applied as a per-run override so the shared agent is never mutated.
    model: str | None = None
    # The client's setting selections, keyed by option id. Applied as a per-request delta,
    # so a change lands on the next model request in the same turn.
    setting_selections: dict[str, str] = field(default_factory=dict[str, str])
    # Server-owned session permission mode, changed via the ``permissions`` config option.
    permission_mode: PermissionMode = "ask"
    code_mode: bool = False
    plan: PlanStore = field(default_factory=PlanStore)
    # Skills a person invoked with ``$name`` in this session. Kept for the session's
    # lifetime so the instructions stay in force and the bundled-file gate stays open.
    invoked_skills: set[str] = field(default_factory=set[str])
    always_allow: set[Hashable] = field(default_factory=set[Hashable])
    always_reject: set[Hashable] = field(default_factory=set[Hashable])
    # Explicit user-set session title (from ``session/set_title``); ``None`` falls back to the first prompt.
    title: str | None = None
    # Session-cumulative spend in USD, as priced by genai-prices across turns. ``None``
    # until a turn is priced, so "unpriced" stays distinct from a genuine zero.
    cost: Decimal | None = None
