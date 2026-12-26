"""Run the production ACP server with a deterministic model."""

import asyncio
import json
import re
import sys
from collections.abc import AsyncIterator
from functools import partialmethod
from pathlib import Path

from acp import schema
from acp.interfaces import Client
from pydantic_ai import Agent, RunContext
from pydantic_ai.capabilities import Hooks, LocalWorkspace
from pydantic_ai.exceptions import ModelAPIError, ModelHTTPError
from pydantic_ai.messages import (
    CompactionPart,
    ModelMessage,
    ModelRequest,
    TextContent,
    ToolReturnPart,
    UserPromptPart,
)
from pydantic_ai.models import ModelRequestContext
from pydantic_ai.models.function import AgentInfo, DeltaToolCall, DeltaToolCalls, FunctionModel
from pydantic_ai.run import AgentRunResult
from pydantic_ai.usage import UsageLimits
from pydantic_ai_harness.shell import Shell
from pydantic_ai_harness.sub_agents import DelegationTasks

from hrns.server.acp import (
    AcpAttachmentConfig,
    AcpServer,
    AcpSession,
    SessionContext,
    acp_mcp_toolsets,
    run_acp_stdio,
)
from hrns.server.acp.mcp import _ORIGINAL_TOOL_NAME
from hrns.server.approvals import require_approval
from hrns.server.capabilities import AskUser, Compaction, Plan, SubAgents
from hrns.server.local_sessions import LocalSessionStore
from hrns.server.model_resolver import RuntimeModelResolver
from hrns.server.models import ResolvedModel
from hrns.server.providers import ProviderConfig
from hrns.shared.config.settings import HrnsConfig, ProviderEntry

from .peer import (
    CHILD_ENDED_FILE,
    FAIL_RESULT_FILE,
    FAIL_SETUP_FILE,
    FAIL_SUMMARY_FILE,
    FINISH_SHELL_FILE,
    HOLD_CHILD_END_FILE,
    HOLD_CHILD_FILE,
    HOLD_MODEL_FILE,
    HOLD_SETUP_FILE,
    RECALL_MESSAGE,
)

#: A prompt that makes the agent compact its context before answering, as a threshold would.
AUTO_COMPACT_PROMPT = "Compact automatically"

BACKGROUND_COMMAND = (
    f"echo started; while [ ! -s {FINISH_SHELL_FILE} ]; do sleep 0.05; done; "
    f"echo finished; exit $(cat {FINISH_SHELL_FILE})"
)

TOOL_CALLS: dict[str, tuple[str, dict[str, object]]] = {
    "Run permission tool": ("permission_tool", {}),
    "Run MCP tool": ("echo", {"text": "wire value"}),
    "Write a plan": (
        "write_plan",
        {
            "items": [
                {"content": "Check ACP frames", "priority": "high", "status": "in_progress"},
            ]
        },
    ),
    "Clear the plan": ("write_plan", {"items": []}),
    "Delegate work": ("delegate_task", {"agent_name": "self", "task": "Do fixture work"}),
    "Delegate and wait": (
        "delegate_task",
        {"agent_name": "self", "task": "Do fixture work", "background": False},
    ),
    "Run a background command": (
        "shell",
        {"command": BACKGROUND_COMMAND, "mode": "background"},
    ),
    "Run a slow command": ("shell", {"command": BACKGROUND_COMMAND, "timeout": 0.5}),
    "Delegate a background command": (
        "delegate_task",
        {"agent_name": "self", "task": "Run a background command", "background": False},
    ),
    "Ask a question": (
        "ask_user_question",
        {
            "questions": [
                {
                    "question": "Which direction?",
                    "header": "Direction",
                    "options": [
                        {"label": "North", "description": "Choose north"},
                        {"label": "South", "description": "Choose south"},
                    ],
                },
            ]
        },
    ),
}


def prompt_text(part: UserPromptPart) -> str:
    if isinstance(part.content, str):
        return part.content
    return "".join(
        item if isinstance(item, str) else item.content
        for item in part.content
        if isinstance(item, (str, TextContent))
    )


async def compact_on_request(
    ctx: RunContext[None], request_context: ModelRequestContext
) -> ModelRequestContext:
    last = request_context.messages[-1]
    if isinstance(last, ModelRequest) and any(
        isinstance(part, UserPromptPart) and prompt_text(part) == AUTO_COMPACT_PROMPT
        for part in last.parts
    ):
        ctx.request_compaction(reason="threshold")
    return request_context


async def hold_ended_child(
    _ctx: RunContext[None], *, result: AgentRunResult[object]
) -> AgentRunResult[object]:
    hold = Path(sys.argv[1]) / HOLD_CHILD_END_FILE
    if DelegationTasks.child_id() is not None and hold.exists():
        hold.with_name(CHILD_ENDED_FILE).touch()
        while hold.exists():
            await asyncio.sleep(0.01)
    return result


async def stream(
    messages: list[ModelMessage], info: AgentInfo
) -> AsyncIterator[str | DeltaToolCalls]:
    hold = Path(sys.argv[1]) / HOLD_MODEL_FILE
    while hold.exists():
        await asyncio.sleep(0.01)
    echo_name = next(
        (
            tool.name
            for tool in info.function_tools
            if (tool.metadata or {}).get(_ORIGINAL_TOOL_NAME) == "echo"
        ),
        "echo",
    )
    last = messages[-1]
    if isinstance(last, ModelRequest):
        if any(
            isinstance(part, UserPromptPart) and "<task_output" in prompt_text(part)
            for part in last.parts
        ):
            if (Path(sys.argv[1]) / FAIL_RESULT_FILE).exists():
                raise ModelHTTPError(500, "fixture")
            quoted = any(
                isinstance(part, UserPromptPart) and f"- {RECALL_MESSAGE}" in prompt_text(part)
                for part in last.parts
            )
            earlier = any(
                isinstance(part, UserPromptPart) and "Its result before that" in prompt_text(part)
                for part in last.parts
            )
            yield (
                "Result received"
                + (" with the user's message" if quoted else "")
                + (" and an earlier result" if earlier else "")
            )
            return
        ended = re.findall(r"background command with PID \d+ (.+?)\. Its output", str(last.parts))
        if ended:
            if (Path(sys.argv[1]) / FAIL_RESULT_FILE).exists():
                raise ModelHTTPError(500, "fixture")
            yield f"Told that it {' and '.join(ended)}"
            return
        for part in last.parts:
            if isinstance(part, UserPromptPart):
                text = prompt_text(part)
                plain = text.removeprefix("<agent_message>").removesuffix("</agent_message>")
                if (Path(sys.argv[1]) / FAIL_SUMMARY_FILE).exists() and text.startswith(
                    "You are a context summarization assistant"
                ):
                    raise ModelAPIError("fixture", "Summary fixture failure")
                if text == "Report history":
                    summaries = sum(
                        isinstance(inner, CompactionPart)
                        for message in messages
                        for inner in message.parts
                    )
                    yield f"History: {len(messages)} messages, {summaries} summaries"
                    return
                if "Give particular weight to: focus-marker" in text:
                    yield "Focused summary"
                    return
                if RECALL_MESSAGE in (text, plain):
                    seen = "Do fixture work" in str(messages[0])
                    voice = "the user" if text == RECALL_MESSAGE else "the main agent"
                    yield f"Recalled for {voice}: {seen}"
                    return
                if text == "Message the subagent":
                    task_id = re.findall(r"Task ([0-9a-f]{32}) is running", str(messages))[-1]
                    args = {"task_id": task_id, "message": RECALL_MESSAGE}
                    yield {0: DeltaToolCall(name="message_subagent", json_args=json.dumps(args))}
                    return
                if plain in TOOL_CALLS:
                    name, args = TOOL_CALLS[plain]
                    if name == "echo":
                        name = echo_name
                    if any(tool.name == name for tool in info.function_tools):
                        yield {0: DeltaToolCall(name=name, json_args=json.dumps(args))}
                        return
                if plain == "Do fixture work":
                    while (Path(sys.argv[1]) / HOLD_CHILD_FILE).exists():
                        await asyncio.sleep(0.01)
                    yield "Child fixture reply"
                    return
            if isinstance(part, ToolReturnPart) and part.tool_name in {
                "permission_tool",
                echo_name,
                "ask_user_question",
            }:
                yield str(part.content)
                return
    yield "Fixture reply"


def attachment_config(session: AcpSession) -> AcpAttachmentConfig[None]:
    return AcpAttachmentConfig(toolsets=acp_mcp_toolsets(session))


def factory(session: SessionContext) -> Agent[None, str]:
    agent = Agent(
        FunctionModel(stream_function=stream),
        name="acp_conformance",
        capabilities=[
            require_approval(),
            Plan(),
            AskUser(),
            Compaction(keep_messages=2),
            Hooks(before_model_request=compact_on_request, after_run=hold_ended_child),
            SubAgents(cwd=session.cwd),
            LocalWorkspace(session.cwd),
            Shell(tools=["shell"]),
        ],
    )

    @agent.tool_plain
    def permission_tool() -> str:
        """Return a fixed string after permission is granted."""
        return "Tool executed"

    return agent


class FixtureResolver(RuntimeModelResolver):
    def _api_key(self, name: str, entry: ProviderEntry) -> str:
        # Keep setup checks independent of environment secrets and the OS keyring.
        return "fixture-key"

    async def ensure_model_ready(self, model_id: str) -> None:
        workspace = Path(sys.argv[1])
        while (workspace / HOLD_SETUP_FILE).exists():
            await asyncio.sleep(0.01)
        if (workspace / FAIL_SETUP_FILE).exists():
            raise RuntimeError("Setup fixture failure")
        await super().ensure_model_ready(model_id)

    def _build_model(
        self, model_id: str, config: ProviderConfig | None, *, extended: bool
    ) -> ResolvedModel:
        return ResolvedModel(model=FunctionModel(stream_function=stream))


class Authentication:
    def __init__(self, resolver: RuntimeModelResolver) -> None:
        self.resolver = resolver

    def methods(self, terminal: bool) -> list[schema.AuthMethodAgent | schema.TerminalAuthMethod]:
        return self.resolver.auth_methods(terminal_supported=terminal)

    async def authenticate(
        self,
        method: str,
        client: Client,
        capabilities: schema.ClientCapabilities | None,
        request_id: int | str,
    ) -> None:
        await self.resolver.authenticate_method(
            method, conn=client, capabilities=capabilities, request_id=request_id
        )


if __name__ == "__main__":
    resolver = FixtureResolver(
        HrnsConfig(
            provider="primary",
            model="fixture",
            providers={
                "primary": ProviderEntry(type="openai", custom_models=["fixture"]),
                "secondary": ProviderEntry(type="openai", custom_models=["fixture"]),
                "aws": ProviderEntry(type="bedrock"),
            },
        )
    )
    auth = Authentication(resolver)
    if len(sys.argv) > 2:
        # Only `add_agent` takes usage limits, and `run_acp_stdio` calls it.
        limits = UsageLimits(request_limit=int(sys.argv[2]))
        setattr(AcpServer, "add_agent", partialmethod(AcpServer.add_agent, usage_limits=limits))
    run_acp_stdio(
        factory,
        session_store=LocalSessionStore(Path(sys.argv[1]) / "sessions.sqlite3"),
        model_resolver=resolver,
        attachment_config=attachment_config,
        mcp_capabilities=schema.McpCapabilities(acp=True, http=True, sse=True),
        _auth_methods=auth.methods,
        _authenticate=auth.authenticate,
    )
