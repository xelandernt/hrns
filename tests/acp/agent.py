"""Run the production ACP server with a deterministic model."""

from pydantic_ai import Agent
from pydantic_ai.models.test import TestModel

from hrns.server.acp import SessionContext, run_acp_stdio


def factory(_: SessionContext) -> Agent[None, str]:
    return Agent(TestModel(custom_output_text="Fixture reply"), name="acp_conformance")


if __name__ == "__main__":
    run_acp_stdio(factory)
