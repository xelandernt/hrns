"""Run the production ACP server with a deterministic model."""

import sys
from collections.abc import AsyncIterator
from pathlib import Path

from acp import schema
from acp.interfaces import Client
from pydantic_ai import Agent
from pydantic_ai.messages import ModelMessage, ModelRequest, ToolReturnPart, UserPromptPart
from pydantic_ai.models.function import AgentInfo, DeltaToolCall, DeltaToolCalls, FunctionModel

from hrns.server.acp import (
    AcpAttachmentConfig,
    AcpSession,
    SessionContext,
    acp_mcp_toolsets,
    run_acp_stdio,
)
from hrns.server.approvals import require_approval
from hrns.server.local_sessions import LocalSessionStore
from hrns.server.model_resolver import RuntimeModelResolver
from hrns.server.models import ResolvedModel
from hrns.server.providers import ProviderConfig
from hrns.shared.config.settings import HrnsConfig, ProviderEntry


async def stream(
    messages: list[ModelMessage], info: AgentInfo
) -> AsyncIterator[str | DeltaToolCalls]:
    last = messages[-1]
    if isinstance(last, ModelRequest):
        for part in last.parts:
            if isinstance(part, UserPromptPart):
                if part.content in ("Run permission tool", ["Run permission tool"]):
                    yield {0: DeltaToolCall(name="permission_tool", json_args="{}")}
                    return
                if part.content in ("Run MCP tool", ["Run MCP tool"]):
                    tool = next(
                        (tool.name for tool in info.function_tools if tool.name == "echo"), None
                    )
                    if tool:
                        yield {0: DeltaToolCall(name=tool, json_args='{"text": "wire value"}')}
                        return
            if isinstance(part, ToolReturnPart) and part.tool_name in {"permission_tool", "echo"}:
                yield str(part.content)
                return
    yield "Fixture reply"


def attachment_config(session: AcpSession) -> AcpAttachmentConfig[None]:
    return AcpAttachmentConfig(toolsets=acp_mcp_toolsets(session))


def factory(_: SessionContext) -> Agent[None, str]:
    agent = Agent(
        FunctionModel(stream_function=stream),
        name="acp_conformance",
        capabilities=[require_approval()],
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
    run_acp_stdio(
        factory,
        session_store=LocalSessionStore(Path(sys.argv[1]) / "sessions.sqlite3"),
        model_resolver=resolver,
        attachment_config=attachment_config,
        mcp_capabilities=schema.McpCapabilities(acp=True, http=True, sse=True),
        _auth_methods=auth.methods,
        _authenticate=auth.authenticate,
    )
