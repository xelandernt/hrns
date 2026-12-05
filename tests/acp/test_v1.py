"""ACP v1 behavior exercised against HRNS over stdio."""

from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import IsolatedAsyncioTestCase

from .peer import Message, Peer, as_object


class AcpV1Tests(IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.workspace = Path(directory.name).resolve()
        self.peer = await Peer.start(self.workspace)
        self.addAsyncCleanup(self.peer.close)

    async def initialize(self, **client_capabilities: object) -> Message:
        return await self.peer.call(
            "initialize",
            protocolVersion=1,
            clientCapabilities=client_capabilities,
            clientInfo={"name": "hrns-conformance", "version": "1"},
        )

    async def test_initialize_negotiates_requested_v1(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/initialization#version-negotiation
        result = await self.initialize()
        self.assertEqual(result["protocolVersion"], 1)
        capabilities = as_object(result["agentCapabilities"])
        self.assertIs(capabilities["loadSession"], True)
        self.assertEqual(result.get("authMethods", []), [])

    async def test_unknown_method_uses_json_rpc_method_not_found(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/error
        await self.initialize()
        response = await self.peer.response(await self.peer.request("session/unknown"))
        self.assertEqual(as_object(response["error"])["code"], -32601)

    @property
    def setup_params(self) -> Message:
        return {"cwd": str(self.workspace), "mcpServers": []}

    async def new_session(self, **params: object) -> str:
        result = await self.peer.call("session/new", **(self.setup_params | params))
        session_id = result["sessionId"]
        self.assertIsInstance(session_id, str)
        assert isinstance(session_id, str)
        self.assertTrue(session_id)
        return session_id

    async def prompt(self, session_id: str, text: str) -> Message:
        return await self.peer.call(
            "session/prompt", sessionId=session_id, prompt=[{"type": "text", "text": text}]
        )

    async def session_capabilities(self, **client_capabilities: object) -> Message:
        result = await self.initialize(**client_capabilities)
        return as_object(as_object(result["agentCapabilities"])["sessionCapabilities"])

    async def test_v1_session_list_filters_and_reports_unique_ids(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-list#listing-sessions
        self.assertIsInstance((await self.session_capabilities())["list"], dict)
        alternate = self.workspace / "alternate"
        alternate.mkdir()
        first = await self.new_session()
        second = await self.new_session(cwd=str(alternate))
        self.assertNotEqual(first, second)
        all_sessions = await self.peer.call("session/list")
        self.assertCountEqual(
            [as_object(row)["sessionId"] for row in json_array(all_sessions["sessions"])],
            [first, second],
        )
        filtered = json_array(
            (await self.peer.call("session/list", cwd=str(alternate)))["sessions"]
        )
        self.assertEqual(len(filtered), 1)
        self.assertEqual(as_object(filtered[0])["sessionId"], second)
        self.assertEqual(as_object(filtered[0])["cwd"], str(alternate))
        empty = await self.peer.call("session/list", cwd=str(self.workspace / "unmatched"))
        self.assertEqual(empty["sessions"], [])

    async def test_prompt_streams_text_before_returning_end_turn(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/prompt-turn#the-prompt-turn-lifecycle
        await self.initialize()
        session_id = await self.new_session()
        start = len(self.peer.messages)
        result = await self.prompt(session_id, "Fixture prompt")
        self.assertEqual(result["stopReason"], "end_turn")
        updates = self.peer.updates(session_id, since=start)
        self.assertEqual(message_text(updates, "agent_message_chunk"), "Fixture reply")
        self.assertFalse(any(update["sessionUpdate"] == "cursor_update" for update in updates))

    async def test_load_replays_user_and_agent_messages_before_response(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-setup#loading-a-session
        self.assertIsInstance((await self.session_capabilities())["close"], dict)
        session_id = await self.new_session()
        await self.prompt(session_id, "Replay this")
        self.assertEqual(await self.peer.call("session/close", sessionId=session_id), {})
        start = len(self.peer.messages)
        await self.peer.call("session/load", sessionId=session_id, **self.setup_params)
        replay = self.peer.updates(session_id, since=start)
        self.assertEqual(message_text(replay, "user_message_chunk"), "Replay this")
        self.assertEqual(message_text(replay, "agent_message_chunk"), "Fixture reply")
        self.assertNotIn("cursor_update", [update["sessionUpdate"] for update in replay])
        self.assertEqual((await self.prompt(session_id, "Continue"))["stopReason"], "end_turn")

    async def test_closing_twice_is_idempotent(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-setup#closing-a-session
        self.assertIsInstance((await self.session_capabilities())["close"], dict)
        session_id = await self.new_session()
        self.assertEqual(await self.peer.call("session/close", sessionId=session_id), {})
        response = await self.peer.response(
            await self.peer.request("session/close", sessionId=session_id)
        )
        self.assertIn(
            response.get("result")
            if "result" in response
            else as_object(response["error"])["code"],
            ({}, -32002),
            response,
        )

    async def test_delete_removes_session_from_list(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-delete#semantics
        self.assertIsInstance((await self.session_capabilities())["delete"], dict)
        session_id = await self.new_session()
        await self.peer.call("session/close", sessionId=session_id)
        self.assertEqual(await self.peer.call("session/delete", sessionId=session_id), {})
        self.assertEqual((await self.peer.call("session/list"))["sessions"], [])

    async def test_deleting_twice_is_idempotent(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-delete#semantics
        self.assertIsInstance((await self.session_capabilities())["delete"], dict)
        session_id = await self.new_session()
        await self.peer.call("session/close", sessionId=session_id)
        await self.peer.call("session/delete", sessionId=session_id)
        response = await self.peer.response(
            await self.peer.request("session/delete", sessionId=session_id)
        )
        self.assertIn(
            response.get("result")
            if "result" in response
            else as_object(response["error"])["code"],
            ({}, -32002),
            response,
        )

    async def test_list_rejects_an_invalid_pagination_cursor(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-list#pagination
        self.assertIsInstance((await self.session_capabilities())["list"], dict)
        error = await self.peer.error("session/list", cursor="invalid cursor")
        self.assertEqual(error["code"], -32602)

    async def test_title_on_closed_session_is_returned_by_list(self) -> None:
        # https://agentclientprotocol.com/rfds/session-set-title#notifications-and-sessionlist
        capabilities = await self.session_capabilities()
        self.assertIsInstance(capabilities["title"], dict)
        session_id = await self.new_session()
        await self.peer.call("session/close", sessionId=session_id)
        result = await self.peer.call("session/set_title", sessionId=session_id, title="New title")
        self.assertEqual(result["title"], "New title")
        listing = await self.peer.call("session/list")
        self.assertEqual(as_object(json_array(listing["sessions"])[0])["title"], result["title"])

    async def test_title_validation_and_missing_session(self) -> None:
        # https://agentclientprotocol.com/rfds/session-set-title#errors
        self.assertIsInstance((await self.session_capabilities())["title"], dict)
        session_id = await self.new_session()
        invalid = await self.peer.error("session/set_title", sessionId=session_id, title=" ")
        self.assertEqual(invalid["code"], -32602)
        missing = await self.peer.error("session/set_title", sessionId="unknown", title="Title")
        self.assertEqual(missing["code"], -32002)

    async def test_fork_copies_history_and_is_immediately_promptable(self) -> None:
        # https://agentclientprotocol.com/rfds/session-fork#implementation-details-and-plan
        self.assertIsInstance((await self.session_capabilities())["fork"], dict)
        source = await self.new_session()
        await self.prompt(source, "Original")
        fork = (await self.peer.call("session/fork", sessionId=source, **self.setup_params))[
            "sessionId"
        ]
        self.assertIsInstance(fork, str)
        assert isinstance(fork, str)
        self.assertNotEqual(source, fork)
        self.assertEqual((await self.prompt(fork, "Branch"))["stopReason"], "end_turn")
        for session, expected in ((source, "Original"), (fork, "OriginalBranch")):
            start = len(self.peer.messages)
            await self.peer.call("session/load", sessionId=session, **self.setup_params)
            self.assertEqual(
                message_text(self.peer.updates(session, since=start), "user_message_chunk"),
                expected,
            )

    async def test_fork_at_cursor_copies_only_the_prefix(self) -> None:
        # https://agentclientprotocol.com/rfds/session-fork#forking-at-a-cursor
        capabilities = await self.session_capabilities(session={"cursors": {}})
        self.assertIsInstance(capabilities["fork"], dict)
        source = await self.new_session()
        await self.prompt(source, "Keep this")
        first_turn = self.peer.updates(source)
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
        self.assertTrue(any(update.get("messageId") == anchor["messageId"] for update in earlier))
        await self.prompt(source, "Leave this behind")
        fork = await self.peer.call(
            "session/fork", sessionId=source, cursorId=cursor["cursorId"], **self.setup_params
        )
        start = len(self.peer.messages)
        await self.peer.call("session/load", sessionId=fork["sessionId"], **self.setup_params)
        replay = self.peer.updates(fork["sessionId"], since=start)
        self.assertEqual(message_text(replay, "user_message_chunk"), "Keep this")
        self.assertNotIn(cursor["cursorId"], [update.get("cursorId") for update in replay])
        error = await self.peer.error(
            "session/fork",
            sessionId=fork["sessionId"],
            cursorId=cursor["cursorId"],
            **self.setup_params,
        )
        self.assertEqual(error["code"], -32602)

    async def test_invalid_fork_cursor_does_not_fall_back_to_whole_session(self) -> None:
        # https://agentclientprotocol.com/rfds/session-cursors#passing-a-cursor-to-a-method
        self.assertIsInstance(
            (await self.session_capabilities(session={"cursors": {}}))["fork"], dict
        )
        source = await self.new_session()
        error = await self.peer.error(
            "session/fork", sessionId=source, cursorId="unknown", **self.setup_params
        )
        self.assertEqual(error["code"], -32602)
        sessions = json_array((await self.peer.call("session/list"))["sessions"])
        self.assertEqual([as_object(row)["sessionId"] for row in sessions], [source])

    async def test_set_config_option_returns_complete_configuration(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-config-options#setting-a-config-option
        await self.initialize()
        created = await self.peer.call("session/new", **self.setup_params)
        before = {
            as_object(option)["id"]: as_object(option)
            for option in json_array(created["configOptions"])
        }
        options = json_array(before["permissions"]["options"])
        selection = next(
            as_object(option)["value"]
            for option in options
            if as_object(option)["value"] != before["permissions"]["currentValue"]
        )
        changed = await self.peer.call(
            "session/set_config_option",
            sessionId=created["sessionId"],
            configId="permissions",
            value=selection,
        )
        expected = before | {"permissions": before["permissions"] | {"currentValue": selection}}
        self.assertEqual(
            {as_object(option)["id"]: option for option in json_array(changed["configOptions"])},
            expected,
        )


def json_array(value: object) -> list[object]:
    assert isinstance(value, list), value
    return value


def message_text(updates: list[Message], kind: str) -> str:
    return "".join(
        str(as_object(update["content"])["text"])
        for update in updates
        if update["sessionUpdate"] == kind
    )
