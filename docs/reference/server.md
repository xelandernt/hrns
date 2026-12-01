# Server & hosting API

Core entry points for building coding agents, hosting ACP + AG-UI servers, configuring tool
approval policies, and authenticating FastAPI mounts.

## `hrns.server`

::: hrns.server.agent.build_agent

::: hrns.server.host.HrnsServer

## `hrns.server.approvals`

::: hrns.server.approvals
    options:
      members:
        - READ_ONLY_TOOLS
        - require_approval

## `hrns.server.fastapi`

::: hrns.server.fastapi
    options:
      members:
        - Authenticator
        - mount_acp_routes

## `hrns.server.ag_ui`

::: hrns.server.ag_ui.Observation
