"""ACP v1 turn interactions and cancellation."""

from .peer import Message, as_object
from .v1 import V1Case, json_array, message_text


class InteractionsTests(V1Case):
    async def permission_prompt(self, session_id: str) -> tuple[int, Message]:
        start = len(self.peer.messages)
        request_id = await self.peer.request(
            "session/prompt",
            sessionId=session_id,
            prompt=[{"type": "text", "text": "Run permission tool"}],
        )
        permission = await self.peer.wait_for_request(
            "session/request_permission", pending=request_id, since=start
        )
        self.assertNotIn(request_id, self.peer.responses)
        self.assertEqual(as_object(permission["params"])["sessionId"], session_id)
        return request_id, permission

    async def test_permission_selection_and_tool_updates_use_same_call_id(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/tool-calls#requesting-permission
        await self.initialize()
        session_id = await self.new_session()
        request_id, permission = await self.permission_prompt(session_id)
        params = as_object(permission["params"])
        tool_id = as_object(params["toolCall"])["toolCallId"]
        selected = next(
            as_object(option)["optionId"]
            for option in json_array(params["options"])
            if as_object(option)["kind"] == "allow_once"
        )
        await self.peer.send(
            id=permission["id"],
            result={"outcome": {"outcome": "selected", "optionId": selected}},
        )
        result = as_object((await self.peer.response(request_id))["result"])
        self.assertEqual(result["stopReason"], "end_turn")
        updates = [
            update
            for update in self.peer.updates(session_id)
            if update.get("toolCallId") == tool_id
        ]
        self.assertEqual(updates[0]["sessionUpdate"], "tool_call")
        self.assertEqual(updates[-1]["sessionUpdate"], "tool_call_update")
        self.assertEqual(updates[-1]["status"], "completed")
        self.assertEqual(
            message_text(self.peer.updates(session_id), "agent_message_chunk"), "Tool executed"
        )

    async def test_cancel_finishes_prompt_with_cancelled_stop_reason(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/prompt-turn#cancellation
        await self.initialize()
        session_id = await self.new_session()
        request_id, permission = await self.permission_prompt(session_id)
        await self.peer.send(method="session/cancel", params={"sessionId": session_id})
        await self.peer.send(id=permission["id"], result={"outcome": {"outcome": "cancelled"}})
        result = as_object((await self.peer.response(request_id))["result"])
        self.assertEqual(result["stopReason"], "cancelled")
        self.assertEqual((await self.prompt(session_id, "New turn"))["stopReason"], "end_turn")

    async def test_close_cancels_the_active_prompt(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/session-setup#closing-a-session
        self.assertIsInstance((await self.session_capabilities())["close"], dict)
        session_id = await self.new_session()
        request_id, _ = await self.permission_prompt(session_id)
        self.assertEqual(await self.peer.call("session/close", sessionId=session_id), {})
        result = as_object((await self.peer.response(request_id))["result"])
        self.assertEqual(result["stopReason"], "cancelled")

    async def test_cancel_request_returns_a_protocol_cancellation(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/cancellation#cancel_request-notification
        await self.initialize()
        session_id = await self.new_session()
        request_id, _ = await self.permission_prompt(session_id)
        await self.peer.send(method="$/cancel_request", params={"requestId": request_id})
        response = await self.peer.response(request_id)
        if "error" in response:
            self.assertEqual(as_object(response["error"])["code"], -32800)
        else:
            self.assertEqual(as_object(response["result"])["stopReason"], "cancelled")

    async def test_form_elicitation_scopes_the_question_to_the_session(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/elicitation#creating-an-elicitation
        await self.initialize(elicitation={"form": {}})
        session_id = await self.new_session()
        start = len(self.peer.messages)
        request_id = await self.peer.request(
            "session/prompt",
            sessionId=session_id,
            prompt=[{"type": "text", "text": "Ask a question"}],
        )
        elicitation = await self.peer.wait_for_request(
            "elicitation/create", pending=request_id, since=start
        )
        params = as_object(elicitation["params"])
        self.assertEqual(params["sessionId"], session_id)
        self.assertEqual(params["mode"], "form")
        self.assertNotIn("requestId", params)
        properties = as_object(as_object(params["requestedSchema"])["properties"])
        property_id, options = next(
            (key, json_array(as_object(prop)["oneOf"]))
            for key, prop in properties.items()
            if "oneOf" in as_object(prop)
        )
        self.assertIn("North", [as_object(option)["const"] for option in options])
        await self.peer.send(
            id=elicitation["id"], result={"action": "accept", "content": {property_id: "North"}}
        )
        result = as_object((await self.peer.response(request_id))["result"])
        self.assertEqual(result["stopReason"], "end_turn")
        self.assertIn("North", message_text(self.peer.updates(session_id), "agent_message_chunk"))

    async def test_form_elicitation_does_not_call_clients_without_form_support(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/elicitation#capability-negotiation
        await self.initialize()
        session_id = await self.new_session()
        result = await self.prompt(session_id, "Ask a question")
        self.assertEqual(result["stopReason"], "end_turn")
        self.assertNotIn("elicitation/create", [msg.get("method") for msg in self.peer.messages])
