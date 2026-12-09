"""Run the shipped hrns CLI inside the same sandbox as the benchmark scorer."""

from __future__ import annotations

import json
from pathlib import PurePosixPath

from inspect_ai.agent import Agent, AgentState, agent, sandbox_agent_bridge
from inspect_ai.model import user_prompt
from inspect_ai.util import sandbox

RUNTIME = PurePosixPath("/opt/hrns-benchmark/venv/bin/hrns")


@agent
def hrns_agent(model_slug: str, cwd: str, *, code_mode: bool = False) -> Agent:
    async def execute(state: AgentState) -> AgentState:
        async with sandbox_agent_bridge(state) as bridge:
            container = sandbox()
            config = "/tmp/hrns-inspect.toml"
            model = json.dumps(model_slug)
            code_mode_toml = "true" if code_mode else "false"
            await container.write_file(
                config,
                f"""provider = "inspect"
model = {model}
code_mode = {code_mode_toml}
store = "/tmp/hrns-inspect.sqlite"

[providers.inspect]
type = "openai-responses"
base_url = "http://127.0.0.1:{bridge.port}/v1"
api_key_env = "HRNS_INSPECT_PROXY"
custom_models = [{model}]
""",
            )

            # The ACP subprocess filters its inherited environment. Give the
            # child only a placeholder key for the loopback proxy explicitly.
            outcome = await container.exec(
                [
                    str(RUNTIME),
                    "run",
                    "--config",
                    config,
                    "--cwd",
                    cwd,
                    "--json",
                    "--allow-all",
                    "--stdio",
                    "--",
                    "env",
                    "HRNS_INSPECT_PROXY=inspect",
                    str(RUNTIME),
                    "agent",
                    "--config",
                    config,
                    "--",
                    user_prompt(state.messages).text,
                ],
                cwd=cwd,
                concurrency=False,
            )
            if not outcome.success:
                raise RuntimeError(
                    f"hrns exited {outcome.returncode}: {outcome.stderr}\n{outcome.stdout}"
                )
            if not json.loads(outcome.stdout)["ok"]:
                raise RuntimeError(f"hrns did not complete successfully: {outcome.stdout}")
        return bridge.state

    return execute
