"""Agent Client Protocol transport, registered sessions, and configuration types."""

from hrns.shared.config import PERMISSION_MODES, PermissionMode

from . import updates
from .adapter import PydanticAIACPAgent
from .content import PromptContentBlock, prompt_blocks_to_user_content
from .host import AcpServer, RegisteredAgent, Session, TurnHandle, TurnResult
from .mcp import acp_mcp_toolsets
from .permission import (
    DEFAULT_PERMISSION_MODES,
    PermissionPolicy,
    ToolCallPermission,
    default_permission_scope,
)
from .presentation import (
    ToolCallContent,
    ToolCallPresentation,
    ToolCallPresenter,
    absolutize,
    chain_presenters,
    default_coding_presenter,
)
from .serialize import bounded_jsonable, chunk_text, jsonable
from .server import run_acp_stdio
from .session import (
    AcpAttachmentConfig,
    AcpSession,
    AcpSessionConfig,
    AttachmentConfigFunc,
    McpServer,
    McpServers,
    SessionConfigFunc,
    SessionContext,
    SessionUpdate,
)
from .store import (
    DeletableSessionStore,
    InMemorySessionStore,
    ListableSessionStore,
    SessionAccess,
    SessionStore,
    SessionSummary,
    StoredSession,
)
from .toolsets import (
    AcpFileSystemToolset,
    AcpTerminalToolset,
    acp_filesystem,
    acp_terminal,
)

__all__ = [
    "AcpFileSystemToolset",
    "AcpAttachmentConfig",
    "AcpSession",
    "AcpSessionConfig",
    "AcpTerminalToolset",
    "DEFAULT_PERMISSION_MODES",
    "DeletableSessionStore",
    "InMemorySessionStore",
    "ListableSessionStore",
    "McpServer",
    "McpServers",
    "PERMISSION_MODES",
    "PermissionMode",
    "PermissionPolicy",
    "PromptContentBlock",
    "PydanticAIACPAgent",
    "SessionConfigFunc",
    "SessionAccess",
    "SessionStore",
    "SessionSummary",
    "SessionUpdate",
    "StoredSession",
    "ToolCallContent",
    "ToolCallPermission",
    "ToolCallPresentation",
    "ToolCallPresenter",
    "absolutize",
    "acp_filesystem",
    "acp_mcp_toolsets",
    "acp_terminal",
    "bounded_jsonable",
    "chain_presenters",
    "chunk_text",
    "AcpServer",
    "RegisteredAgent",
    "Session",
    "TurnHandle",
    "TurnResult",
    "AttachmentConfigFunc",
    "SessionContext",
    "default_coding_presenter",
    "default_permission_scope",
    "jsonable",
    "prompt_blocks_to_user_content",
    "run_acp_stdio",
    "updates",
]
