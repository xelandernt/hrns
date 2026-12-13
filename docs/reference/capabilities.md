# Capabilities API

Reusable Pydantic AI capabilities shipped in `hrns.server.capabilities`.

## Coding & batch edits

::: hrns.server.capabilities.coder.Coder

::: hrns.server.capabilities.changes.ApplyChanges

## Context compaction

::: hrns.server.capabilities.compaction
    options:
      members:
        - Compaction
        - CompactionLifecycleEvent
        - CompactionStarted
        - CompactionSummaryChunkEvent
        - CompactionCompleted
        - CompactionFailed
        - CompactionCancelled

## Slash commands

::: hrns.server.capabilities.commands
    options:
      members:
        - SlashCommands
        - SlashCommand
        - SupportsSlashCommands
        - CommandContext
        - CommandHandled
        - CommandPrompt
        - CommandNotice
        - CommandResult
        - find_slash_commands
        - parse_slash_command

## Planning

::: hrns.server.capabilities.plan
    options:
      members:
        - Plan
        - PlanItem
        - PlanStore
        - PlanUpdated
        - bind_plan_store

## User questions

::: hrns.server.capabilities.ask_user.AskUser

## Skills

::: hrns.server.capabilities.skills
    options:
      members:
        - Skills
        - SkillInfo
        - find_skills
        - bind_invoked_skills

## Subagents

::: hrns.server.capabilities.subagents
    options:
      members:
        - SubAgents
        - SubAgentInfo
        - SubAgentLifecycle
        - SubAgentModelContext
        - find_subagents
        - bind_subagent_model_context
        - bind_subagent_event_handler
        - bind_subagent_deferred_handler
        - bind_subagent_lifecycle
