"""A raw newline-delimited JSON-RPC peer shared by the ACP version suites."""

import asyncio
import json
import os
import sys
from pathlib import Path

Message = dict[str, object]
TIMEOUT = 8
#: While a file with this name exists in the workspace, the fixture model waits before replying.
HOLD_MODEL_FILE = "hold-model"
#: While a file with this name exists in the workspace, the fixture summary model fails.
FAIL_SUMMARY_FILE = "fail-summary"
#: While a file with this name exists in the workspace, the fixture subagent waits before replying.
HOLD_CHILD_FILE = "hold-child"
#: While a file with this name exists in the workspace, requests with a subagent's result fail.
FAIL_RESULT_FILE = "fail-result"
#: While a file with this name exists in the workspace, a finished fixture subagent cannot settle, so
#: it reads no more messages. The file named `CHILD_ENDED_FILE` appears once it got there.
HOLD_CHILD_END_FILE = "hold-child-end"
CHILD_ENDED_FILE = "child-ended"
#: While a file with this name exists in the workspace, runs of the main agent cannot start.
HOLD_SETUP_FILE = "hold-setup"
#: While a file with this name exists in the workspace, runs of the main agent fail to start.
FAIL_SETUP_FILE = "fail-setup"
#: The background command of the fixture agent runs until this file holds its exit code.
FINISH_SHELL_FILE = "finish-shell"
#: A message after which the fixture subagent tells who sent it and whether it knows its first task.
RECALL_MESSAGE = "Recall your task"


def as_object(value: object) -> Message:
    if not isinstance(value, dict):
        raise AssertionError(f"Expected a JSON object, received {value!r}")
    return value


class Peer:
    def __init__(
        self,
        process: asyncio.subprocess.Process,
        stdin: asyncio.StreamWriter,
        stdout: asyncio.StreamReader,
    ) -> None:
        self.process = process
        self.stdin = stdin
        self.stdout = stdout
        self.messages: list[Message] = []
        self.responses: dict[object, Message] = {}
        self.next_id = 0

    @classmethod
    async def start(cls, workspace: Path, *agent_args: str) -> "Peer":
        env = {
            key: value for key, value in os.environ.items() if not key.upper().startswith("HRNS_")
        }
        env["PYDANTIC_AI_NO_BANNER"] = "1"
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-m",
            "tests.acp.agent",
            str(workspace),
            *agent_args,
            env=env,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        assert process.stdin is not None and process.stdout is not None
        return cls(process, process.stdin, process.stdout)

    async def close(self) -> None:
        self.stdin.close()
        try:
            await asyncio.wait_for(self.process.wait(), TIMEOUT)
        except TimeoutError:
            self.process.kill()
            await self.process.wait()
            raise
        if self.process.returncode != 0:
            raise AssertionError(f"HRNS exited with status {self.process.returncode}")

    async def send(self, **fields: object) -> None:
        self.stdin.write(json.dumps({"jsonrpc": "2.0", **fields}).encode() + b"\n")
        await self.stdin.drain()

    async def receive(self) -> Message:
        line = await self.stdout.readline()
        if not line:
            raise AssertionError(f"HRNS closed stdout. Recent traffic: {self.messages[-5:]!r}")
        message = as_object(json.loads(line))
        assert message.get("jsonrpc") == "2.0", message
        self.messages.append(message)
        if "id" in message and "method" not in message:
            assert ("result" in message) != ("error" in message), message
            assert message["id"] not in self.responses, message
            self.responses[message["id"]] = message
        return message

    async def wait_for_request(self, method: str, *, pending: int, since: int) -> Message:
        async with asyncio.timeout(TIMEOUT):
            while True:
                for message in self.messages[since:]:
                    if message.get("method") == method and "id" in message:
                        return message
                if pending in self.responses:
                    raise AssertionError(
                        f"Expected {method} before the response, received {self.responses[pending]!r}"
                    )
                since = len(self.messages)
                await self.receive()

    async def wait_for_update(self, session_id: str, *, since: int, **fields: object) -> Message:
        async with asyncio.timeout(TIMEOUT):
            while True:
                for update in self.updates(session_id, since=since):
                    if fields.items() <= update.items():
                        return update
                since = len(self.messages)
                await self.receive()

    def updates(self, session_id: object, *, since: int = 0) -> list[Message]:
        updates = []
        for message in self.messages[since:]:
            if message.get("method") == "session/update":
                assert "id" not in message, message
                params = as_object(message["params"])
                if params["sessionId"] == session_id:
                    updates.append(as_object(params["update"]))
        return updates

    async def error(self, method: str, **params: object) -> Message:
        response = await self.response(await self.request(method, **params))
        if "error" not in response:
            raise AssertionError(f"{method} succeeded: {response['result']!r}")
        return as_object(response["error"])

    async def request(self, method: str, **params: object) -> int:
        self.next_id += 1
        await self.send(id=self.next_id, method=method, params=params)
        return self.next_id

    async def response(self, request_id: int) -> Message:
        async with asyncio.timeout(TIMEOUT):
            while request_id not in self.responses:
                await self.receive()
        return self.responses[request_id]

    async def call(self, method: str, **params: object) -> Message:
        response = await self.response(await self.request(method, **params))
        if "error" in response:
            raise AssertionError(f"{method} returned {response['error']!r}")
        return as_object(response["result"])
