"""Run the production ACP server with a deterministic model."""

import sys
from collections.abc import AsyncIterator
from pathlib import Path

from pydantic_ai import Agent
from pydantic_ai.messages import ModelMessage, ModelRequest, ToolReturnPart, UserPromptPart
from pydantic_ai.models.function import AgentInfo, DeltaToolCall, DeltaToolCalls, FunctionModel

from hrns.server.acp import SessionContext, run_acp_stdio
from hrns.server.approvals import require_approval
from hrns.server.local_sessions import LocalSessionStore


async def stream(messages: list[ModelMessage], _: AgentInfo) -> AsyncIterator[str | DeltaToolCalls]:
    last = messages[-1]
    if isinstance(last, ModelRequest) and any(
        isinstance(part, UserPromptPart)
        and part.content in ("Run permission tool", ["Run permission tool"])
        for part in last.parts
    ):
        yield {0: DeltaToolCall(name="permission_tool", json_args="{}")}
        return
    if isinstance(last, ModelRequest):
        for part in last.parts:
            if isinstance(part, ToolReturnPart) and part.tool_name == "permission_tool":
                yield str(part.content)
                return
    yield "Fixture reply"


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


if __name__ == "__main__":
    run_acp_stdio(factory, session_store=LocalSessionStore(Path(sys.argv[1]) / "sessions.sqlite3"))
