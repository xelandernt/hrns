"""Messages to background subagents, from the user and from the main agent.

ACP has clients message a child only through its parent, so the user's messages are prompts to the
parent session: https://agentclientprotocol.com/rfds/subagents
"""

import asyncio

import pytest

from .peer import (
    CHILD_ENDED_FILE,
    FAIL_SETUP_FILE,
    HOLD_CHILD_END_FILE,
    HOLD_CHILD_FILE,
    HOLD_SETUP_FILE,
    RECALL_MESSAGE,
    TIMEOUT,
    Message,
    Peer,
    as_object,
)
from .v1 import V1Client, message_text

FROM_USER = "Result received with the user's message"


async def start(acp: V1Client) -> str:
    await acp.initialize(subagents={}, session={"notices": {}})
    parent = await acp.new_session()
    await set_permissions(acp, parent, "all")
    return parent


async def set_permissions(acp: V1Client, parent: str, value: str) -> None:
    await acp.peer.call(
        "session/set_config_option", sessionId=parent, configId="permissions", value=value
    )


def child_states(acp: V1Client, parent: str, *, since: int = 0) -> list[tuple[str, str]]:
    states = [
        (str(update["sessionId"]), as_object(update["state"]))
        for update in acp.peer.updates(parent, since=since)
        if update["sessionUpdate"] == "subagent_update"
    ]
    return [(child, str(state.get("stopReason", state["state"]))) for child, state in states]


async def said(acp: V1Client, session: str, text: str, *, since: int) -> None:
    await acp.peer.wait_for_update(
        session,
        since=since,
        sessionUpdate="agent_message_chunk",
        content={"type": "text", "text": text},
    )


async def finished_child(acp: V1Client, parent: str) -> str:
    """Let a subagent finish and the main agent get its result."""
    since = len(acp.peer.messages)
    await acp.prompt(parent, "Delegate work")
    await said(acp, parent, "Result received", since=since)
    return child_states(acp, parent, since=since)[0][0]


def incoming(updates: list[Message], child: str) -> list[tuple[object, object]]:
    """The senders and texts of the messages that ``child``'s transcript shows as received."""
    return [
        (update.get("senderSessionId"), as_object(update["content"][0])["text"])
        for update in updates
        if update["sessionUpdate"] == "session_message"
        and update.get("recipientSessionId") == child
        and isinstance(update["content"], list)
    ]


async def test_user_continues_a_finished_subagent(acp: V1Client) -> None:
    parent = await start(acp)
    child = await finished_child(acp, parent)
    since = len(acp.peer.messages)
    result = await acp.prompt(parent, f"/tell {child} {RECALL_MESSAGE}")
    assert result["stopReason"] == "end_turn"
    await said(acp, parent, FROM_USER, since=since)
    updates = acp.peer.updates(child, since=since)
    assert message_text(updates, "agent_message_chunk") == "Recalled for the user: True"
    assert incoming(updates, child) == [(None, RECALL_MESSAGE)]
    assert child_states(acp, parent, since=since) == [(child, "running"), (child, "end_turn")]


async def test_user_messages_a_subagent_while_the_main_agent_is_busy(acp: V1Client) -> None:
    parent = await start(acp)
    child = await finished_child(acp, parent)
    await set_permissions(acp, parent, "ask")
    since = len(acp.peer.messages)
    busy = await acp.peer.request(
        "session/prompt", sessionId=parent, prompt=[{"type": "text", "text": "Run permission tool"}]
    )
    permission = await acp.peer.wait_for_request(
        "session/request_permission", pending=busy, since=since
    )
    await acp.prompt(parent, f"/tell self {RECALL_MESSAGE}")
    await said(acp, child, "Recalled for the user: True", since=since)
    assert busy not in acp.peer.responses
    await acp.peer.send(id=permission["id"], result={"outcome": {"outcome": "cancelled"}})
    await acp.peer.response(busy)


async def test_running_subagent_reads_the_users_message(acp: V1Client) -> None:
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    parent = await start(acp)
    await acp.prompt(parent, "Delegate work")
    child = child_states(acp, parent)[0][0]
    since = len(acp.peer.messages)
    await acp.prompt(parent, f"/tell {child.rpartition(':')[2]} {RECALL_MESSAGE}")
    assert incoming(acp.peer.updates(child, since=since), child) == [(None, RECALL_MESSAGE)]
    hold.unlink()
    await said(acp, parent, FROM_USER, since=since)
    text = message_text(acp.peer.updates(child, since=since), "agent_message_chunk")
    assert text == "Child fixture replyRecalled for the user: True"
    assert child_states(acp, parent, since=since) == [(child, "end_turn")]


async def test_main_agent_continues_a_finished_subagent(acp: V1Client) -> None:
    parent = await start(acp)
    child = await finished_child(acp, parent)
    since = len(acp.peer.messages)
    await acp.prompt(parent, "Message the subagent")
    await said(acp, parent, "Result received", since=since)
    updates = acp.peer.updates(child, since=since)
    assert message_text(updates, "agent_message_chunk") == "Recalled for the main agent: True"
    assert incoming(updates, child) == [(parent, RECALL_MESSAGE)]


async def test_subagent_continues_after_a_restart(acp: V1Client) -> None:
    parent = await start(acp)
    child = await finished_child(acp, parent)
    await acp.peer.close()
    acp.peer = await Peer.start(acp.workspace)
    try:
        await acp.initialize(subagents={}, session={"notices": {}})
        await acp.peer.call("session/load", sessionId=parent, **acp.setup_params)
        since = len(acp.peer.messages)
        await acp.prompt(parent, f"/tell {child} {RECALL_MESSAGE}")
        await said(acp, parent, FROM_USER, since=since)
        text = message_text(acp.peer.updates(child, since=since), "agent_message_chunk")
        assert text == "Recalled for the user: True"
        since = len(acp.peer.messages)
        await acp.peer.call("session/load", sessionId=parent, **acp.setup_params)
        replayed = acp.peer.updates(child, since=since)
        assert (None, RECALL_MESSAGE) in incoming(replayed, child)
        assert child_states(acp, parent, since=since)[-1] == (child, "end_turn")
    finally:
        await acp.peer.close()


async def test_subagent_that_cannot_be_messaged_gives_a_notice(acp: V1Client) -> None:
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    parent = await start(acp)

    async def refused(target: str, reason: str) -> None:
        since = len(acp.peer.messages)
        await acp.prompt(parent, f"/tell {target} {RECALL_MESSAGE}")
        notice = await acp.peer.wait_for_update(parent, since=since, sessionUpdate="notice")
        assert reason in str(notice["description"])

    await refused("nobody", "no subagent")
    # One that the main agent waits for
    busy = await acp.peer.request(
        "session/prompt", sessionId=parent, prompt=[{"type": "text", "text": "Delegate and wait"}]
    )
    await acp.peer.wait_for_update(parent, since=0, sessionUpdate="subagent_update")
    waited_for = child_states(acp, parent)[0][0]
    await refused(waited_for, "waiting for")
    hold.unlink()
    await acp.peer.response(busy)
    await refused(waited_for, "cannot continue here")
    # One that the user stopped
    hold.touch()
    since = len(acp.peer.messages)
    await acp.prompt(parent, "Delegate work")
    stopped = child_states(acp, parent, since=since)[0][0]
    await acp.peer.send(method="session/cancel", params={"sessionId": stopped})
    while child_states(acp, parent, since=since)[-1] != (stopped, "cancelled"):
        await acp.peer.receive()
    await refused(stopped, "cannot continue here")


async def tell(acp: V1Client, parent: str, target: str, message: str = RECALL_MESSAGE) -> int:
    """Send a message without waiting for the answer."""
    return await acp.peer.request(
        "session/prompt",
        sessionId=parent,
        prompt=[{"type": "text", "text": f"/tell {target} {message}"}],
    )


async def tell_ended_child(acp: V1Client, parent: str) -> str:
    """Message a subagent that has ended, but whose end nobody was told about yet."""
    hold = acp.workspace / HOLD_CHILD_END_FILE
    hold.touch()
    await acp.prompt(parent, "Delegate work")
    child = child_states(acp, parent)[0][0]
    async with asyncio.timeout(TIMEOUT):
        while not (acp.workspace / CHILD_ENDED_FILE).exists():
            await asyncio.sleep(0.01)
    await acp.prompt(parent, f"/tell {child} {RECALL_MESSAGE}")
    return child


async def finish_while_busy(acp: V1Client, parent: str) -> tuple[str, int, object]:
    """Let a subagent finish while a turn waits for the user, so the main agent has no result yet.

    Returns the subagent, the turn's request and the permission request that it waits for.
    """
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    await acp.prompt(parent, "Delegate work")
    child = child_states(acp, parent)[0][0]
    await set_permissions(acp, parent, "ask")
    since = len(acp.peer.messages)
    busy = await acp.peer.request(
        "session/prompt", sessionId=parent, prompt=[{"type": "text", "text": "Run permission tool"}]
    )
    permission = await acp.peer.wait_for_request(
        "session/request_permission", pending=busy, since=since
    )
    hold.unlink()
    await child_ends(acp, parent, child, since=since)
    return child, busy, permission["id"]


async def child_ends(acp: V1Client, parent: str, child: str, *, since: int) -> None:
    while child_states(acp, parent, since=since)[-1:] != [(child, "end_turn")]:
        await acp.peer.receive()


async def test_message_that_arrives_too_late_continues_the_subagent(acp: V1Client) -> None:
    parent = await start(acp)
    since = len(acp.peer.messages)
    child = await tell_ended_child(acp, parent)
    (acp.workspace / HOLD_CHILD_END_FILE).unlink()
    await said(acp, parent, f"{FROM_USER} and an earlier result", since=since)
    updates = acp.peer.updates(child, since=since)
    text = message_text(updates, "agent_message_chunk")
    assert text == "Child fixture replyRecalled for the user: True"
    assert incoming(updates, child).count((None, RECALL_MESSAGE)) == 1


async def test_closing_keeps_the_result_of_a_subagent_about_to_continue(acp: V1Client) -> None:
    parent = await start(acp)
    since = len(acp.peer.messages)
    child = await tell_ended_child(acp, parent)
    # The subagent is done, but cannot continue before the session closes.
    (acp.workspace / HOLD_SETUP_FILE).touch()
    (acp.workspace / HOLD_CHILD_END_FILE).unlink()
    await child_ends(acp, parent, child, since=since)
    await acp.peer.close()
    (acp.workspace / HOLD_SETUP_FILE).unlink()
    acp.peer = await Peer.start(acp.workspace)
    try:
        await acp.initialize(subagents={}, session={"notices": {}})
        await acp.peer.call("session/load", sessionId=parent, **acp.setup_params)
        since = len(acp.peer.messages)
        # The next prompt carries the result.
        await acp.prompt(parent, "Continue")
        await said(acp, parent, FROM_USER, since=since)
    finally:
        await acp.peer.close()


async def test_result_the_main_agent_has_not_seen_is_kept(acp: V1Client) -> None:
    parent = await start(acp)
    child, busy, permission = await finish_while_busy(acp, parent)
    since = len(acp.peer.messages)
    await acp.prompt(parent, f"/tell {child} {RECALL_MESSAGE}")
    await child_ends(acp, parent, child, since=since)
    await acp.peer.send(id=permission, result={"outcome": {"outcome": "cancelled"}})
    await said(acp, parent, f"{FROM_USER} and an earlier result", since=since)
    await acp.peer.response(busy)


async def test_message_waits_for_a_turn_that_takes_the_result(acp: V1Client) -> None:
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    parent = await start(acp)
    await acp.prompt(parent, "Delegate work")
    child = child_states(acp, parent)[0][0]
    setup = acp.workspace / HOLD_SETUP_FILE
    setup.touch()
    since = len(acp.peer.messages)
    hold.unlink()
    await child_ends(acp, parent, child, since=since)
    told = await tell(acp, parent, child)
    # A later request is answered, so the message has been received.
    await set_permissions(acp, parent, "all")
    setup.unlink()
    await acp.peer.response(told)
    await said(acp, parent, FROM_USER, since=since)
    replies = message_text(acp.peer.updates(parent, since=since), "agent_message_chunk")
    assert replies == f"Result received{FROM_USER}"


async def test_message_that_was_not_sent_is_not_reported(acp: V1Client) -> None:
    parent = await start(acp)
    child, busy, permission = await finish_while_busy(acp, parent)
    failure = acp.workspace / FAIL_SETUP_FILE
    failure.touch()
    since = len(acp.peer.messages)
    refused = await acp.peer.response(await tell(acp, parent, child))
    assert "error" in refused
    failure.unlink()
    assert not acp.peer.updates(child, since=since)
    await acp.prompt(parent, f"/tell {child} Something else")
    await child_ends(acp, parent, child, since=since)
    await acp.peer.send(id=permission, result={"outcome": {"outcome": "cancelled"}})
    await said(acp, parent, "Result received and an earlier result", since=since)
    await acp.peer.response(busy)


async def test_fork_does_not_continue_the_subagents_of_its_source(acp: V1Client) -> None:
    parent = await start(acp)
    await finished_child(acp, parent)
    forked = await acp.peer.call("session/fork", sessionId=parent, **acp.setup_params)
    fork = str(forked["sessionId"])
    since = len(acp.peer.messages)
    await acp.prompt(fork, f"/tell self {RECALL_MESSAGE}")
    notice = await acp.peer.wait_for_update(fork, since=since, sessionUpdate="notice")
    assert "no subagent" in str(notice["description"])


async def test_name_means_the_running_subagent(acp: V1Client) -> None:
    parent = await start(acp)
    for _ in range(2):
        await finished_child(acp, parent)
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    since = len(acp.peer.messages)
    await acp.prompt(parent, "Delegate work")
    running = child_states(acp, parent, since=since)[0][0]
    await acp.prompt(parent, f"/tell self {RECALL_MESSAGE}")
    assert incoming(acp.peer.updates(running, since=since), running)[-1] == (None, RECALL_MESSAGE)
    hold.unlink()
    await said(acp, parent, FROM_USER, since=since)


async def test_only_the_latest_subagents_are_kept(acp: V1Client) -> None:
    parent = await start(acp)
    children = [await finished_child(acp, parent) for _ in range(21)]
    since = len(acp.peer.messages)
    await acp.prompt(parent, f"/tell {children[0]} {RECALL_MESSAGE}")
    notice = await acp.peer.wait_for_update(parent, since=since, sessionUpdate="notice")
    assert "too old" in str(notice["description"])
    await acp.prompt(parent, f"/tell {children[1]} {RECALL_MESSAGE}")
    await said(acp, parent, FROM_USER, since=since)


@pytest.mark.parametrize("agent_args", [("4",)])
async def test_message_from_the_user_renews_the_usage_limits(acp: V1Client) -> None:
    parent = await start(acp)
    child = await finished_child(acp, parent)
    for _ in range(3):
        since = len(acp.peer.messages)
        await acp.prompt(parent, f"/tell {child} {RECALL_MESSAGE}")
        await said(acp, parent, FROM_USER, since=since)
