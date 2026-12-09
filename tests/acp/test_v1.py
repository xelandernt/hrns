"""ACP v1 behavior exercised against HRNS over stdio."""

from collections import Counter

import pytest

from .peer import as_object
from .v1 import V1Client, json_array, message_text


async def test_initialize_negotiates_requested_v1(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/initialization#version-negotiation
    result = await acp.initialize()
    assert result["protocolVersion"] == 1
    capabilities = as_object(result["agentCapabilities"])
    assert capabilities["loadSession"] is True
    assert isinstance(result["authMethods"], list)


async def test_unknown_method_uses_json_rpc_method_not_found(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/error
    await acp.initialize()
    response = await acp.peer.response(await acp.peer.request("session/unknown"))
    assert as_object(response["error"])["code"] == -32601


async def test_requests_before_initialization_are_rejected(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/error#requests-before-initialization
    error = await acp.peer.error("session/new", **acp.setup_params)
    assert error["code"] == -32600
    assert (await acp.initialize())["protocolVersion"] == 1


async def test_unknown_session_uses_resource_not_found(
    acp: V1Client, subtests: pytest.Subtests
) -> None:
    # https://agentclientprotocol.com/protocol/v1/error#unknown-sessions
    await acp.initialize()
    missing = "never-created"
    cases = {
        "session/load": acp.setup_params,
        "session/prompt": {"prompt": [{"type": "text", "text": "Missing session"}]},
        "session/set_config_option": {"configId": "permissions", "value": "all"},
    }
    for method, params in cases.items():
        with subtests.test(method=method):
            error = await acp.peer.error(method, sessionId=missing, **params)
            data = as_object(error["data"])
            assert (error["code"], data.get("sessionId")) == (-32002, missing), error


async def test_v1_session_list_filters_and_reports_unique_ids(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-list#listing-sessions
    assert isinstance((await acp.session_capabilities())["list"], dict)
    alternate = acp.workspace / "alternate"
    alternate.mkdir()
    first = await acp.new_session()
    second = await acp.new_session(cwd=str(alternate))
    assert first != second
    all_sessions = await acp.peer.call("session/list")
    assert Counter(
        as_object(row)["sessionId"] for row in json_array(all_sessions["sessions"])
    ) == Counter([first, second])
    filtered = json_array((await acp.peer.call("session/list", cwd=str(alternate)))["sessions"])
    assert len(filtered) == 1
    assert as_object(filtered[0])["sessionId"] == second
    assert as_object(filtered[0])["cwd"] == str(alternate)
    empty = await acp.peer.call("session/list", cwd=str(acp.workspace / "unmatched"))
    assert empty["sessions"] == []


async def test_prompt_streams_text_before_returning_end_turn(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#the-prompt-turn-lifecycle
    await acp.initialize()
    session_id = await acp.new_session()
    start = len(acp.peer.messages)
    result = await acp.prompt(session_id, "Fixture prompt")
    assert result["stopReason"] == "end_turn"
    updates = acp.peer.updates(session_id, since=start)
    assert message_text(updates, "agent_message_chunk") == "Fixture reply"
    assert not any(update["sessionUpdate"] == "cursor_update" for update in updates)


async def test_load_replays_user_and_agent_messages_before_response(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-setup#loading-a-session
    assert isinstance((await acp.session_capabilities())["close"], dict)
    session_id = await acp.new_session()
    await acp.prompt(session_id, "Replay this")
    assert await acp.peer.call("session/close", sessionId=session_id) == {}
    start = len(acp.peer.messages)
    await acp.peer.call("session/load", sessionId=session_id, **acp.setup_params)
    replay = acp.peer.updates(session_id, since=start)
    assert message_text(replay, "user_message_chunk") == "Replay this"
    assert message_text(replay, "agent_message_chunk") == "Fixture reply"
    assert "cursor_update" not in [update["sessionUpdate"] for update in replay]
    assert (await acp.prompt(session_id, "Continue"))["stopReason"] == "end_turn"


async def test_closing_twice_is_idempotent(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-setup#closing-a-session
    assert isinstance((await acp.session_capabilities())["close"], dict)
    session_id = await acp.new_session()
    assert await acp.peer.call("session/close", sessionId=session_id) == {}
    response = await acp.peer.response(
        await acp.peer.request("session/close", sessionId=session_id)
    )
    assert (
        response.get("result") if "result" in response else as_object(response["error"])["code"]
    ) in ({}, -32002), response


async def test_delete_removes_session_from_list(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-delete#semantics
    assert isinstance((await acp.session_capabilities())["delete"], dict)
    session_id = await acp.new_session()
    await acp.peer.call("session/close", sessionId=session_id)
    assert await acp.peer.call("session/delete", sessionId=session_id) == {}
    assert (await acp.peer.call("session/list"))["sessions"] == []


async def test_deleting_twice_is_idempotent(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-delete#semantics
    assert isinstance((await acp.session_capabilities())["delete"], dict)
    session_id = await acp.new_session()
    await acp.peer.call("session/close", sessionId=session_id)
    await acp.peer.call("session/delete", sessionId=session_id)
    response = await acp.peer.response(
        await acp.peer.request("session/delete", sessionId=session_id)
    )
    assert (
        response.get("result") if "result" in response else as_object(response["error"])["code"]
    ) in ({}, -32002), response


async def test_list_rejects_an_invalid_pagination_cursor(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-list#pagination
    assert isinstance((await acp.session_capabilities())["list"], dict)
    error = await acp.peer.error("session/list", cursor="invalid cursor")
    assert error["code"] == -32602


async def test_session_list_follows_opaque_pagination_cursors(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-list#pagination
    assert isinstance((await acp.session_capabilities())["list"], dict)
    # One more than the page size used by the local store fixture.
    created = [await acp.new_session() for _ in range(101)]
    page = await acp.peer.call("session/list")
    cursors: set[str] = set()
    listed = []
    while True:
        listed.extend(as_object(row)["sessionId"] for row in json_array(page["sessions"]))
        cursor = page.get("nextCursor")
        if cursor is None:
            break
        assert isinstance(cursor, str), page
        assert cursor not in cursors
        cursors.add(cursor)
        page = await acp.peer.call("session/list", cursor=cursor)
    assert cursors
    assert Counter(listed) == Counter(created)


async def test_title_on_closed_session_is_returned_by_list(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/session-set-title#notifications-and-sessionlist
    capabilities = await acp.session_capabilities()
    assert isinstance(capabilities["title"], dict)
    session_id = await acp.new_session()
    await acp.peer.call("session/close", sessionId=session_id)
    result = await acp.peer.call("session/set_title", sessionId=session_id, title="New title")
    assert result["title"] == "New title"
    listing = await acp.peer.call("session/list")
    assert as_object(json_array(listing["sessions"])[0])["title"] == result["title"]


async def test_title_validation_and_missing_session(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/session-set-title#errors
    assert isinstance((await acp.session_capabilities())["title"], dict)
    session_id = await acp.new_session()
    invalid = await acp.peer.error("session/set_title", sessionId=session_id, title=" ")
    assert invalid["code"] == -32602
    missing = await acp.peer.error("session/set_title", sessionId="unknown", title="Title")
    assert missing["code"] == -32002


async def test_fork_copies_history_and_is_immediately_promptable(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/session-fork#implementation-details-and-plan
    assert isinstance((await acp.session_capabilities())["fork"], dict)
    source = await acp.new_session()
    await acp.prompt(source, "Original")
    fork = (await acp.peer.call("session/fork", sessionId=source, **acp.setup_params))["sessionId"]
    assert isinstance(fork, str)
    assert source != fork
    assert (await acp.prompt(fork, "Branch"))["stopReason"] == "end_turn"
    for session, expected in ((source, "Original"), (fork, "OriginalBranch")):
        start = len(acp.peer.messages)
        await acp.peer.call("session/load", sessionId=session, **acp.setup_params)
        assert (
            message_text(acp.peer.updates(session, since=start), "user_message_chunk") == expected
        )


async def test_fork_at_cursor_copies_only_the_prefix(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/session-fork#forking-at-a-cursor
    capabilities = await acp.session_capabilities(session={"cursors": {}})
    assert isinstance(capabilities["fork"], dict)
    source = await acp.new_session()
    await acp.prompt(source, "Keep this")
    first_turn = acp.peer.updates(source)
    cursor = next(
        update
        for update in first_turn
        if update["sessionUpdate"] == "cursor_update"
        and as_object(update.get("anchor"))["type"] == "agent_message"
        and as_object(update["anchor"])["position"] == "after"
        and as_object(update.get("capabilities")).get("fork") is not None
    )
    anchor = as_object(cursor["anchor"])
    earlier = first_turn[: first_turn.index(cursor)]
    assert any(update.get("messageId") == anchor["messageId"] for update in earlier)
    await acp.prompt(source, "Leave this behind")
    fork = await acp.peer.call(
        "session/fork", sessionId=source, cursorId=cursor["cursorId"], **acp.setup_params
    )
    start = len(acp.peer.messages)
    await acp.peer.call("session/load", sessionId=fork["sessionId"], **acp.setup_params)
    replay = acp.peer.updates(fork["sessionId"], since=start)
    assert message_text(replay, "user_message_chunk") == "Keep this"
    assert cursor["cursorId"] not in [update.get("cursorId") for update in replay]
    error = await acp.peer.error(
        "session/fork",
        sessionId=fork["sessionId"],
        cursorId=cursor["cursorId"],
        **acp.setup_params,
    )
    assert error["code"] == -32602


async def test_invalid_fork_cursor_does_not_fall_back_to_whole_session(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/session-cursors#passing-a-cursor-to-a-method
    assert isinstance((await acp.session_capabilities(session={"cursors": {}}))["fork"], dict)
    source = await acp.new_session()
    error = await acp.peer.error(
        "session/fork", sessionId=source, cursorId="unknown", **acp.setup_params
    )
    assert error["code"] == -32602
    sessions = json_array((await acp.peer.call("session/list"))["sessions"])
    assert [as_object(row)["sessionId"] for row in sessions] == [source]


async def test_set_config_option_returns_complete_configuration(
    acp: V1Client, subtests: pytest.Subtests
) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-config-options#setting-a-config-option
    await acp.initialize()
    created = await acp.peer.call("session/new", **acp.setup_params)
    before = {
        as_object(option)["id"]: as_object(option)
        for option in json_array(created["configOptions"])
    }
    selections = {
        "permissions": json_array(before["permissions"]["options"]),
        "model": [
            option
            for group in json_array(before["model"]["options"])
            for option in json_array(as_object(group)["options"])
        ],
    }
    for config_id, options in selections.items():
        with subtests.test(config_id=config_id):
            value = next(
                as_object(option)["value"]
                for option in options
                if as_object(option)["value"] != before[config_id]["currentValue"]
            )
            changed = await acp.peer.call(
                "session/set_config_option",
                sessionId=created["sessionId"],
                configId=config_id,
                value=value,
            )
            after = {
                as_object(option)["id"]: as_object(option)
                for option in json_array(changed["configOptions"])
            }
            assert after[config_id]["currentValue"] == value
            other = "model" if config_id == "permissions" else "permissions"
            assert after[other]["currentValue"] == before[other]["currentValue"]
            loaded = await acp.peer.call(
                "session/load", sessionId=created["sessionId"], **acp.setup_params
            )
            assert changed["configOptions"] == loaded["configOptions"]
            before = after
