"""Shell commands the agent leaves running, followed in the tool call that started them."""

import asyncio
import os
import re

import pytest

from .peer import (
    FAIL_RESULT_FILE,
    FINISH_SHELL_FILE,
    HOLD_MODEL_FILE,
    TIMEOUT,
    Message,
    Peer,
    as_object,
)
from .v1 import V1Client


async def start(acp: V1Client) -> str:
    await acp.initialize(subagents={}, session={"notices": {}})
    parent = await acp.new_session()
    await allow_all(acp, parent)
    return parent


async def allow_all(acp: V1Client, parent: str) -> None:
    await acp.peer.call(
        "session/set_config_option", sessionId=parent, configId="permissions", value="all"
    )


def shell_updates(acp: V1Client, session: str, *, since: int = 0) -> list[Message]:
    updates = acp.peer.updates(session, since=since)
    calls = {
        update["toolCallId"]
        for update in acp.peer.updates(session)
        if update["sessionUpdate"] == "tool_call" and update.get("name") == "shell"
    }
    return [update for update in updates if update.get("toolCallId") in calls]


def text(update: Message) -> str:
    content = update["content"]
    assert isinstance(content, list)
    return "".join(str(as_object(as_object(item)["content"])["text"]) for item in content)


async def wait_for_status(acp: V1Client, session: str, status: str, *, since: int = 0) -> Message:
    return await acp.peer.wait_for_update(
        session, since=since, sessionUpdate="tool_call_update", status=status
    )


async def said(acp: V1Client, session: str, words: str, *, since: int) -> None:
    await acp.peer.wait_for_update(
        session,
        since=since,
        sessionUpdate="agent_message_chunk",
        content={"type": "text", "text": words},
    )


def finish(acp: V1Client, code: int = 0) -> None:
    (acp.workspace / FINISH_SHELL_FILE).write_text(str(code))


def pid(acp: V1Client, session: str) -> int:
    match = re.search(r"PID: (\d+)", str(shell_updates(acp, session)))
    assert match is not None
    return int(match[1])


async def wait_until_dead(process: int) -> None:
    async with asyncio.timeout(TIMEOUT):
        while True:
            try:
                os.kill(process, 0)
            except ProcessLookupError:
                return
            await asyncio.sleep(0.05)


async def run_in_background(acp: V1Client, parent: str) -> str:
    """Start a command that outlives its turn, and return its tool call ID."""
    await acp.prompt(parent, "Run a background command")
    update = await wait_for_status(acp, parent, "in_progress")
    return str(update["toolCallId"])


@pytest.mark.parametrize("prompt", ["Run a background command", "Run a slow command"])
@pytest.mark.parametrize(("code", "status"), [(0, "completed"), (3, "failed")])
async def test_command_is_followed_until_it_ends(
    acp: V1Client, prompt: str, code: int, status: str
) -> None:
    parent = await start(acp)
    await acp.prompt(parent, prompt)
    await acp.peer.wait_for_update(
        parent,
        since=0,
        status="in_progress",
        content=[{"type": "content", "content": {"type": "text", "text": "started\n"}}],
    )
    since = len(acp.peer.messages)
    finish(acp, code)
    ended = await wait_for_status(acp, parent, status, since=since)
    assert text(ended) == "started\nfinished\n"
    await said(acp, parent, f"Told that it finished (exit code {code})", since=since)


async def test_user_stops_a_command(acp: V1Client) -> None:
    parent = await start(acp)
    call = await run_in_background(acp, parent)
    since = len(acp.peer.messages)
    await acp.prompt(parent, f"/stop-shell {call}")
    [ended] = shell_updates(acp, parent, since=since)[-1:]
    assert ended["status"] == "failed"
    assert text(ended).endswith("[stopped by the user]")
    await wait_until_dead(pid(acp, parent))
    # The agent learns about it with the next message rather than by a turn of its own.
    await acp.prompt(parent, "Hello")
    await said(acp, parent, "Told that it was stopped by the user", since=since)


async def test_user_stops_a_command_while_the_agent_is_busy(acp: V1Client) -> None:
    parent = await start(acp)
    call = await run_in_background(acp, parent)
    hold = acp.workspace / HOLD_MODEL_FILE
    hold.touch()
    busy = await acp.peer.request(
        "session/prompt", sessionId=parent, prompt=[{"type": "text", "text": "Hello"}]
    )
    since = len(acp.peer.messages)
    await acp.prompt(parent, f"/stop-shell {call}")
    assert shell_updates(acp, parent, since=since)[-1]["status"] == "failed"
    assert busy not in acp.peer.responses
    hold.unlink()
    await acp.peer.response(busy)


async def test_stopping_an_unknown_command_is_reported(acp: V1Client) -> None:
    parent = await start(acp)
    await acp.prompt(parent, "/stop-shell nothing")
    await acp.peer.wait_for_update(
        parent, since=0, sessionUpdate="notice", title="No command was stopped"
    )


async def test_closing_the_session_stops_its_commands(acp: V1Client) -> None:
    parent = await start(acp)
    await run_in_background(acp, parent)
    process = pid(acp, parent)
    await acp.peer.call("session/close", sessionId=parent)
    await wait_until_dead(process)
    since = len(acp.peer.messages)
    await acp.peer.call("session/load", sessionId=parent, cwd=str(acp.workspace), mcpServers=[])
    assert shell_updates(acp, parent, since=since)[-1]["status"] == "failed"
    await acp.prompt(parent, "Hello")
    await said(acp, parent, "Told that it was stopped by hrns when the session closed", since=since)


async def test_command_is_lost_with_its_server(acp: V1Client) -> None:
    crashing = V1Client(acp.workspace, await Peer.start(acp.workspace))
    parent = await start(crashing)
    await run_in_background(crashing, parent)
    process = pid(crashing, parent)
    crashing.peer.process.kill()
    await crashing.peer.process.wait()
    await acp.initialize(subagents={}, session={"notices": {}})
    await acp.peer.call("session/load", sessionId=parent, cwd=str(acp.workspace), mcpServers=[])
    assert shell_updates(acp, parent)[-1]["status"] == "failed"
    os.kill(process, 0)
    finish(acp)
    await wait_until_dead(process)


async def test_subagents_command_shows_in_its_own_transcript(acp: V1Client) -> None:
    parent = await start(acp)
    await acp.prompt(parent, "Delegate a background command")
    child = next(
        str(update["sessionId"])
        for update in acp.peer.updates(parent)
        if update["sessionUpdate"] == "subagent_update"
    )
    await wait_for_status(acp, child, "in_progress")
    since = len(acp.peer.messages)
    finish(acp)
    ended = await wait_for_status(acp, child, "completed", since=since)
    assert text(ended) == "started\nfinished\n"


async def test_report_of_a_failed_turn_comes_again(acp: V1Client) -> None:
    parent = await start(acp)
    await run_in_background(acp, parent)
    since = len(acp.peer.messages)
    (acp.workspace / FAIL_RESULT_FILE).touch()
    finish(acp)
    await acp.peer.wait_for_update(
        parent, since=since, title="Could not continue with a background result"
    )
    (acp.workspace / FAIL_RESULT_FILE).unlink()
    await acp.prompt(parent, "Hello")
    await said(acp, parent, "Told that it finished (exit code 0)", since=since)


async def test_command_stops_with_the_server(acp: V1Client) -> None:
    leaving = V1Client(acp.workspace, await Peer.start(acp.workspace))
    parent = await start(leaving)
    await run_in_background(leaving, parent)
    process = pid(leaving, parent)
    await leaving.peer.close()
    await wait_until_dead(process)


@pytest.mark.parametrize("agent_args", [("2",)])
async def test_command_starts_no_turn_beyond_the_usage_limits(acp: V1Client) -> None:
    parent = await start(acp)
    await run_in_background(acp, parent)
    since = len(acp.peer.messages)
    finish(acp)
    await acp.peer.wait_for_update(
        parent, since=since, title="A background command finished after the usage limit was reached"
    )
    await acp.prompt(parent, "Hello")
    await said(acp, parent, "Told that it finished (exit code 0)", since=since)


async def test_cancelling_a_turn_leaves_its_command_running(acp: V1Client) -> None:
    parent = await start(acp)
    call = await run_in_background(acp, parent)
    hold = acp.workspace / HOLD_MODEL_FILE
    hold.touch()
    since = len(acp.peer.messages)
    busy = await acp.peer.request(
        "session/prompt", sessionId=parent, prompt=[{"type": "text", "text": "Hello"}]
    )
    # A cancellation has nothing to cancel before the turn has started.
    await acp.peer.wait_for_update(
        parent,
        since=since,
        sessionUpdate="user_message_chunk",
        content={"type": "text", "text": "Hello"},
    )
    await acp.peer.send(method="session/cancel", params={"sessionId": parent})
    await acp.peer.response(busy)
    os.kill(pid(acp, parent), 0)
    hold.unlink()
    assert all(
        update["status"] == "in_progress" for update in shell_updates(acp, parent, since=since)
    )
    await acp.prompt(parent, f"/stop-shell {call}")
    assert shell_updates(acp, parent, since=since)[-1]["status"] == "failed"
