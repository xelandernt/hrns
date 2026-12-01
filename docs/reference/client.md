# Client & headless API

Programmatic ACP client, headless runner, interaction policies, transports, target helpers,
and typed client events from `hrns.client` and `hrns.shared.config`.

## ACP client (`hrns.client.client` & `hrns.client.session`)

::: hrns.client.client
    options:
      members:
        - HrnsAcpClient
        - DEFAULT_INTERACTION_POLICY

::: hrns.client.session
    options:
      members:
        - SessionProxy
        - SessionLifecycle

## Headless runner (`hrns.client.headless`)

::: hrns.client.headless
    options:
      members:
        - run_headless
        - RunOutcome
        - HeadlessRun

## Interaction policies (`hrns.client.interactions`)

::: hrns.client.interactions
    options:
      members:
        - InteractionPolicy
        - RequireInteractions
        - HeadlessInteractions
        - PermissionRequest
        - PermissionDecision
        - ElicitationRequest
        - ElicitationAnswer
        - auto_permission

## Targets & transports (`hrns.client.launch` & `hrns.client.transport`)

::: hrns.client.launch
    options:
      members:
        - ConnectionTarget
        - profile_target
        - remote_target
        - transport_for
        - local_cwd
        - remote_cwd

::: hrns.client.transport
    options:
      members:
        - AgentTransport
        - StdioAgentTransport
        - WebSocketAgentTransport
        - ConnectionBundle

## Events (`hrns.client.events`)

::: hrns.client.events
    options:
      members:
        - ConnectionEvent
        - UserMessageReplayed
        - AgentTextChunk
        - ToolEvent
        - PlanChanged
        - CompactionEvent
        - CompactionSummaryChunk
        - CommandsUpdated
        - ConfigOptionsUpdated
        - UsageUpdated
        - TurnStarted
        - TurnCompleted
        - SubagentUpdated
        - SessionInfoChanged
        - SessionsListed

## Shared configuration (`hrns.shared.config`)

::: hrns.shared.config.settings
    options:
      members:
        - HrnsConfig
        - Profile
        - ProviderEntry
        - SkillsSettings
        - SubAgentsSettings
        - ThinkingSettings
        - TuiSettings
        - default_config_path
