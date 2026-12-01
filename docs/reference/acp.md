# ACP adapter & stores API

Server-owned sessions, ACP stdio hosting, pluggable `SessionStore` protocols, client-routed
toolsets, permission policies, and tool-call presenters.

## Hosting & sessions (`hrns.server.acp.host`)

::: hrns.server.acp.host
    options:
      members:
        - AcpServer
        - RegisteredAgent
        - Session
        - TurnHandle
        - TurnResult

## Stdio transport (`hrns.server.acp.server`)

::: hrns.server.acp.server.run_acp_stdio

## Session & attachment types (`hrns.server.acp.session`)

::: hrns.server.acp.session
    options:
      members:
        - SessionContext
        - AcpSessionConfig
        - SessionConfigFunc
        - AcpSession
        - AcpAttachmentConfig
        - AttachmentConfigFunc

## Session stores (`hrns.server.acp.store`)

::: hrns.server.acp.store
    options:
      members:
        - SessionAccess
        - StoredSession
        - SessionSummary
        - SessionStore
        - ListableSessionStore
        - DeletableSessionStore
        - InMemorySessionStore
        - SessionStoreError

## Permissions (`hrns.server.acp.permission`)

::: hrns.server.acp.permission
    options:
      members:
        - DEFAULT_PERMISSION_MODES
        - READ_ONLY_TOOL_KINDS
        - ToolCallPermission
        - PermissionPolicy
        - default_permission_scope

## Tool-call presentation (`hrns.server.acp.presentation`)

::: hrns.server.acp.presentation
    options:
      members:
        - ToolCallPresentation
        - ToolCallPresenter
        - default_coding_presenter
        - chain_presenters
        - absolutize

## Client toolsets (`hrns.server.acp.toolsets` & `hrns.server.acp.mcp`)

::: hrns.server.acp.toolsets
    options:
      members:
        - AcpFileSystemToolset
        - AcpTerminalToolset
        - acp_filesystem
        - acp_terminal

::: hrns.server.acp.mcp.acp_mcp_toolsets

## Content & serialization (`hrns.server.acp.content` & `hrns.server.acp.serialize`)

::: hrns.server.acp.content
    options:
      members:
        - PromptContentBlock
        - prompt_blocks_to_user_content

::: hrns.server.acp.serialize
    options:
      members:
        - jsonable
        - bounded_jsonable
        - chunk_text
