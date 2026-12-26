"""Opt-in ACP v1 updates and the associated fallback behavior."""

import asyncio

import pytest

from .peer import (
    FAIL_RESULT_FILE,
    FAIL_SUMMARY_FILE,
    HOLD_CHILD_FILE,
    HOLD_MODEL_FILE,
    TIMEOUT,
    as_object,
)
from .v1 import V1Client, json_array, message_text


async def test_plan_operations_advertise_and_remove_the_same_plan(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/agent-plan#plan-operations
    await acp.initialize(plan={})
    session_id = await acp.new_session()
    await acp.prompt(session_id, "Write a plan")
    await acp.prompt(session_id, "Clear the plan")
    updates = acp.peer.updates(session_id)
    plan = as_object(next(row for row in updates if row["sessionUpdate"] == "plan_update")["plan"])
    assert plan["type"] == "items"
    assert plan["entries"] == [
        {"content": "Check ACP frames", "priority": "high", "status": "in_progress"}
    ]
    removed = [row for row in updates if row["sessionUpdate"] == "plan_removed"]
    assert [row["planId"] for row in removed] == [plan["planId"]]


async def test_plan_without_opt_in_falls_back_to_legacy_checklist(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/agent-plan#plan-operations
    await acp.initialize()
    session_id = await acp.new_session()
    await acp.prompt(session_id, "Write a plan")
    updates = acp.peer.updates(session_id)
    kinds = [row["sessionUpdate"] for row in updates]
    assert "plan_update" not in kinds
    assert "plan_removed" not in kinds
    assert "plan" in kinds


async def test_advertised_command_runs_as_prompt_and_notice_is_live_only(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/slash-commands#running-commands
    # https://agentclientprotocol.com/rfds/session-notices
    await acp.initialize(session={"notices": {}})
    session_id = await acp.new_session()
    result = await acp.prompt(session_id, "/compact")
    assert result["stopReason"] == "end_turn"
    updates = acp.peer.updates(session_id)
    commands = [
        as_object(command)
        for update in updates
        if update["sessionUpdate"] == "available_commands_update"
        for command in json_array(update["availableCommands"])
    ]
    assert "compact" in [command["name"] for command in commands]
    notices = [row for row in updates if row["sessionUpdate"] == "notice"]
    assert notices
    assert notices[-1]["severity"] == "info"
    assert notices[-1]["title"]
    start = len(acp.peer.messages)
    await acp.peer.call("session/load", sessionId=session_id, **acp.setup_params)
    assert "notice" not in [
        row["sessionUpdate"] for row in acp.peer.updates(session_id, since=start)
    ]


async def test_notice_is_gated_on_client_capability(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-notices
    await acp.initialize()
    session_id = await acp.new_session()
    await acp.prompt(session_id, "/compact")
    updates = acp.peer.updates(session_id)
    assert "notice" not in [row["sessionUpdate"] for row in updates]


async def test_compaction_reports_a_terminal_status_for_the_same_id(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-compaction
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    start = len(acp.peer.messages)
    await acp.prompt(session_id, "/compact")
    updates = acp.peer.updates(session_id, since=start)
    compactions = [row for row in updates if row["sessionUpdate"] == "compaction_update"]
    assert [row["status"] for row in compactions] == ["in_progress", "completed"]
    assert compactions[0]["compactionId"] == compactions[-1]["compactionId"]


async def test_compaction_is_reported_before_its_summary_is_written(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-compaction
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    hold = acp.workspace / HOLD_MODEL_FILE
    hold.touch()
    try:
        start = len(acp.peer.messages)
        request = await acp.peer.request(
            "session/prompt", sessionId=session_id, prompt=[{"type": "text", "text": "/compact"}]
        )
        async with asyncio.timeout(TIMEOUT):
            while "compaction_update" not in [
                row["sessionUpdate"] for row in acp.peer.updates(session_id, since=start)
            ]:
                await acp.peer.receive()
        updates = acp.peer.updates(session_id, since=start)
        assert [row["sessionUpdate"] for row in updates] == [
            "user_message_chunk",
            "compaction_update",
        ]
        assert updates[-1]["status"] == "in_progress"
        assert request not in acp.peer.responses
    finally:
        hold.unlink()
    await acp.peer.response(request)
    compactions = [
        row
        for row in acp.peer.updates(session_id, since=start)
        if row["sessionUpdate"] == "compaction_update"
    ]
    assert [row["status"] for row in compactions] == ["in_progress", "completed"]


async def test_automatic_compaction_reports_each_status_once(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#session-compaction
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    start = len(acp.peer.messages)
    await acp.prompt(session_id, "Compact automatically")
    updates = acp.peer.updates(session_id, since=start)
    compactions = [row for row in updates if row["sessionUpdate"] == "compaction_update"]
    assert [row["status"] for row in compactions] == ["in_progress", "completed"]
    assert compactions[0]["compactionId"] == compactions[-1]["compactionId"]
    kinds = [row["sessionUpdate"] for row in updates]
    assert kinds.index("agent_message_chunk") > kinds.index("compaction_update")


async def test_compaction_applies_summary_to_history(acp: V1Client) -> None:
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    await acp.prompt(session_id, "/compact")
    start = len(acp.peer.messages)
    await acp.prompt(session_id, "Report history")
    report = message_text(acp.peer.updates(session_id, since=start), "agent_message_chunk")
    parts = report.split()
    assert parts[0] == "History:"
    assert int(parts[1]) < 7
    assert int(parts[3]) == 1


async def test_compaction_passes_focus_to_summary(acp: V1Client) -> None:
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    start = len(acp.peer.messages)
    await acp.prompt(session_id, "/compact focus-marker")
    compactions = [
        row
        for row in acp.peer.updates(session_id, since=start)
        if row["sessionUpdate"] == "compaction_update"
    ]
    assert [row["status"] for row in compactions] == ["in_progress", "completed"]
    summary = json_array(compactions[-1]["summary"])
    assert "".join(str(as_object(block)["text"]) for block in summary) == "Focused summary"


async def test_failed_automatic_compaction_reports_a_single_terminal_status(acp: V1Client) -> None:
    await acp.initialize(session={"compaction": {}})
    session_id = await acp.new_session()
    for index in range(3):
        await acp.prompt(session_id, f"Turn {index}")
    fail = acp.workspace / FAIL_SUMMARY_FILE
    fail.touch()
    try:
        start = len(acp.peer.messages)
        result = await acp.prompt(session_id, "Compact automatically")
    finally:
        fail.unlink(missing_ok=True)
    updates = acp.peer.updates(session_id, since=start)
    compactions = [row for row in updates if row["sessionUpdate"] == "compaction_update"]
    assert [row["status"] for row in compactions] == ["in_progress", "failed"]
    assert compactions[0]["compactionId"] == compactions[-1]["compactionId"]
    assert compactions[-1]["error"] == "Compaction did not produce a summary"
    assert result["stopReason"] == "end_turn"
    assert message_text(updates, "agent_message_chunk") == "Fixture reply"


async def test_announced_child_precedes_its_updates_live_and_in_replay(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/subagents#announcing-and-updating-an-association
    await acp.initialize(subagents={})
    parent = await acp.new_session()
    await acp.peer.call(
        "session/set_config_option", sessionId=parent, configId="permissions", value="all"
    )
    await acp.prompt(parent, "Delegate work")
    child = check_child_order(acp, parent, 0)
    start = len(acp.peer.messages)
    await acp.peer.call("session/load", sessionId=parent, **acp.setup_params)
    assert check_child_order(acp, parent, start) == child


async def test_child_updates_are_gated_live_and_in_replay(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/subagents#capability-negotiation
    await acp.initialize()
    parent = await acp.new_session()
    await acp.peer.call(
        "session/set_config_option", sessionId=parent, configId="permissions", value="all"
    )
    await acp.prompt(parent, "Delegate work")
    await acp.peer.call("session/load", sessionId=parent, **acp.setup_params)
    for message in acp.peer.messages:
        if message.get("method") != "session/update":
            continue
        params = as_object(message["params"])
        assert params["sessionId"] == parent
        assert as_object(params["update"])["sessionUpdate"] not in {
            "subagent_update",
            "session_message",
            "session_message_chunk",
        }


async def finish_child_after_turn(acp: V1Client) -> tuple[str, int]:
    """Let a subagent finish once its parent's prompt was answered."""
    await acp.initialize(subagents={}, session={"notices": {}})
    parent = await acp.new_session()
    await acp.peer.call(
        "session/set_config_option", sessionId=parent, configId="permissions", value="all"
    )
    hold = acp.workspace / HOLD_CHILD_FILE
    hold.touch()
    result = await acp.prompt(parent, "Delegate work")
    assert result["stopReason"] == "end_turn"
    updates = acp.peer.updates(parent)
    assert message_text(updates, "agent_message_chunk") == "Fixture reply"
    answered = len(acp.peer.messages)
    hold.unlink()
    return parent, answered


async def test_child_continues_after_the_prompt_and_its_result_wakes_the_parent(
    acp: V1Client,
) -> None:
    # https://agentclientprotocol.com/rfds/subagents#announcing-and-updating-an-association
    parent, answered = await finish_child_after_turn(acp)
    await acp.peer.wait_for_update(
        parent,
        since=answered,
        sessionUpdate="agent_message_chunk",
        content={"type": "text", "text": "Result received"},
    )
    child = check_child_order(acp, parent, 0)
    updates = acp.peer.updates(child, since=answered)
    assert message_text(updates, "agent_message_chunk") == "Child fixture reply"
    ended = [
        as_object(update["state"])
        for update in acp.peer.updates(parent, since=answered)
        if update["sessionUpdate"] == "subagent_update"
    ]
    assert [(state["state"], state["stopReason"]) for state in ended] == [("idle", "end_turn")]


async def test_next_prompt_delivers_a_result_whose_own_turn_failed(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/subagents#announcing-and-updating-an-association
    fail = acp.workspace / FAIL_RESULT_FILE
    fail.touch()
    parent, answered = await finish_child_after_turn(acp)
    await acp.peer.wait_for_update(parent, since=answered, sessionUpdate="notice", severity="error")
    fail.unlink()
    start = len(acp.peer.messages)
    await acp.prompt(parent, "Continue")
    updates = acp.peer.updates(parent, since=start)
    assert message_text(updates, "agent_message_chunk") == "Result received"


@pytest.mark.parametrize("agent_args", [("3",)])
async def test_usage_limits_cover_subagents_and_the_turns_they_start(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/subagents#announcing-and-updating-an-association
    # The prompt uses two of the three requests, and the subagent the last one.
    parent, answered = await finish_child_after_turn(acp)
    await acp.peer.wait_for_update(
        parent, since=answered, sessionUpdate="notice", severity="warning"
    )
    start = len(acp.peer.messages)
    updates = acp.peer.updates(parent, since=answered)
    assert message_text(updates, "agent_message_chunk") == ""
    result = await acp.prompt(parent, "Continue")
    assert result["stopReason"] == "end_turn"
    updates = acp.peer.updates(parent, since=start)
    assert message_text(updates, "agent_message_chunk") == "Result received"


def check_child_order(acp: V1Client, parent: str, since: int) -> str:
    child: str | None = None
    for message in acp.peer.messages[since:]:
        if message.get("method") != "session/update":
            continue
        params = as_object(message["params"])
        update = as_object(params["update"])
        if params["sessionId"] == parent and update["sessionUpdate"] == "subagent_update":
            child_id = update["sessionId"]
            assert isinstance(child_id, str)
            child = child or child_id
            assert child == child_id
        if params["sessionId"] != parent:
            assert params["sessionId"] == child, "Child update preceded its association"
    assert child is not None
    assert "Child fixture reply" in message_text(
        acp.peer.updates(child, since=since), "agent_message_chunk"
    )
    return child
