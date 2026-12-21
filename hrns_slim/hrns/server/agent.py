"""Build the one agent every protocol adapter wraps."""

from __future__ import annotations

import os
from pathlib import Path

from pydantic_ai import Agent, DeferredToolRequests
from pydantic_ai.capabilities import RetryOnModelErrors
from pydantic_ai.exceptions import ModelConnectionError
from pydantic_ai.models import Model
from pydantic_ai.settings import ModelSettings
from pydantic_ai_harness import Skills as HarnessSkills
from pydantic_ai_harness.tool_output_limits import ToolOutputLimits

from hrns.server.capabilities import (
    AskUser,
    Coder,
    Compaction,
    Plan,
    SessionTitle,
    Skills,
    SubAgents,
)
from hrns.shared.config.settings import SkillsSettings, SubAgentsSettings, WorkspaceSettings

from ._workspace import host_overflow_store, host_workspace, report_tool_errors
from .approvals import require_approval
from .capabilities.subagent_output import limit_tool_output

__all__ = ["build_agent"]


def build_agent(
    model: Model | str | None = None,
    *,
    cwd: str | Path = ".",
    coder: Coder | None = None,
    skills: SkillsSettings | None = None,
    subagents: SubAgentsSettings | None = None,
    workspace: WorkspaceSettings | None = None,
    model_settings: ModelSettings | None = None,
    approval: bool = True,
    _allow_unconfigured: bool = False,
) -> Agent[None, str | DeferredToolRequests]:
    """Build the default coding agent.

    The model is explicit unless ``HRNS_MODEL`` is set. Everything else is a
    Pydantic AI capability: the workspace roots the tools and ``Coder`` supplies
    the coding behavior. Add more capabilities here; protocol adapters never need
    to know about them.

    Skills are on by default: ``<cwd>/.agents/skills`` and ``~/.agents/skills`` are
    picked up when they exist, and no capability is added when neither does. Pass
    :class:`~hrns.shared.config.SkillsSettings` to add libraries, narrow the selection,
    or turn the capability off. This setting owns skill discovery when a custom
    ``Coder`` is supplied as well.

    Subagents are on by default: ``delegate_task`` delegates to ``self`` or to roles
    discovered under ``.agents/agents``, ``.claude/agents``, and ``.codex/agents`` in
    the session working directory and ``~``. Subagents cannot delegate further. Pass
    :class:`~hrns.shared.config.SubAgentsSettings` to add directories or disable
    delegation.

    Shell commands inherit the hrns process environment by default. Pass
    :class:`~hrns.shared.config.WorkspaceSettings` to limit inheritance.

    Large tool results are saved to the workspace for bounded retrieval. Context is
    managed by :class:`~hrns.server.capabilities.Compaction` (automatic and manual
    ``/compact`` summarizing compaction).

    Approval is a capability. ACP turns tools marked ``unapproved`` into
    permission requests. Pass ``approval=False`` to disable that policy.
    """
    selected = model if _allow_unconfigured else model or os.environ.get("HRNS_MODEL")
    if selected is None and not _allow_unconfigured:
        raise ValueError("Pass model= or set HRNS_MODEL to a Pydantic AI model id.")

    resolved_skills = Skills.from_settings(skills or SkillsSettings(), cwd=cwd)
    resolved_coder = (
        Coder(skills=False, sub_agents=False)
        if coder is None
        else coder.visit_and_replace(
            lambda capability: (
                None if isinstance(capability, (HarnessSkills, Skills)) else capability
            )
        )
    )
    resolved_subagents = SubAgents.from_settings(
        subagents or SubAgentsSettings(), cwd=cwd, approval=approval
    )
    resolved_workspace = host_workspace(
        cwd, inherit_env=workspace.inherit_env if workspace else None
    )
    return Agent[None, str | DeferredToolRequests](
        selected,
        deps_type=type(None),
        output_type=[str, DeferredToolRequests],
        name="hrns",
        model_settings=model_settings,
        capabilities=[
            RetryOnModelErrors[None](retry_on=(ModelConnectionError,)),
            report_tool_errors(),
            resolved_workspace,
            *([resolved_coder] if resolved_coder is not None else []),
            # Post-execution hooks run in reverse order, so spills see the
            # result before Coder's truncation. An explicit workspace keeps
            # the dedicated result readers available alongside read_file.
            ToolOutputLimits(
                store=host_overflow_store(resolved_workspace.working_dir),
                tool_filter=limit_tool_output,
            ),
            Compaction(),
            Plan(),
            SessionTitle(),
            AskUser(),
            *([resolved_subagents] if resolved_subagents is not None else []),
            *([resolved_skills] if resolved_skills is not None else []),
            *([require_approval()] if approval else []),
        ],
    )
