"""ACP v1 turn interactions and cancellation."""

from .peer import Message, as_object
from .v1 import V1Client, json_array, message_text


async def permission_prompt(acp: V1Client, session_id: str) -> tuple[int, Message]:
    start = len(acp.peer.messages)
    request_id = await acp.peer.request(
        "session/prompt",
        sessionId=session_id,
        prompt=[{"type": "text", "text": "Run permission tool"}],
    )
    permission = await acp.peer.wait_for_request(
        "session/request_permission", pending=request_id, since=start
    )
    assert request_id not in acp.peer.responses
    assert as_object(permission["params"])["sessionId"] == session_id
    return request_id, permission


async def test_permission_selection_and_tool_updates_use_same_call_id(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/tool-calls#requesting-permission
    await acp.initialize()
    session_id = await acp.new_session()
    request_id, permission = await permission_prompt(acp, session_id)
    params = as_object(permission["params"])
    tool_id = as_object(params["toolCall"])["toolCallId"]
    selected = next(
        as_object(option)["optionId"]
        for option in json_array(params["options"])
        if as_object(option)["kind"] == "allow_once"
    )
    await acp.peer.send(
        id=permission["id"],
        result={"outcome": {"outcome": "selected", "optionId": selected}},
    )
    result = as_object((await acp.peer.response(request_id))["result"])
    assert result["stopReason"] == "end_turn"
    updates = [
        update for update in acp.peer.updates(session_id) if update.get("toolCallId") == tool_id
    ]
    assert updates[0]["sessionUpdate"] == "tool_call"
    assert updates[-1]["sessionUpdate"] == "tool_call_update"
    assert updates[-1]["status"] == "completed"
    assert message_text(acp.peer.updates(session_id), "agent_message_chunk") == "Tool executed"


async def test_cancel_finishes_prompt_with_cancelled_stop_reason(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/prompt-turn#cancellation
    await acp.initialize()
    session_id = await acp.new_session()
    request_id, permission = await permission_prompt(acp, session_id)
    await acp.peer.send(method="session/cancel", params={"sessionId": session_id})
    await acp.peer.send(id=permission["id"], result={"outcome": {"outcome": "cancelled"}})
    result = as_object((await acp.peer.response(request_id))["result"])
    assert result["stopReason"] == "cancelled"
    assert (await acp.prompt(session_id, "New turn"))["stopReason"] == "end_turn"


async def test_close_cancels_the_active_prompt(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/session-setup#closing-a-session
    assert isinstance((await acp.session_capabilities())["close"], dict)
    session_id = await acp.new_session()
    request_id, _ = await permission_prompt(acp, session_id)
    assert await acp.peer.call("session/close", sessionId=session_id) == {}
    result = as_object((await acp.peer.response(request_id))["result"])
    assert result["stopReason"] == "cancelled"


async def test_cancel_request_returns_a_protocol_cancellation(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/cancellation#cancel_request-notification
    await acp.initialize()
    session_id = await acp.new_session()
    request_id, _ = await permission_prompt(acp, session_id)
    await acp.peer.send(method="$/cancel_request", params={"requestId": request_id})
    response = await acp.peer.response(request_id)
    if "error" in response:
        assert as_object(response["error"])["code"] == -32800
    else:
        assert as_object(response["result"])["stopReason"] == "cancelled"


async def test_form_elicitation_scopes_the_question_to_the_session(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/elicitation#creating-an-elicitation
    await acp.initialize(elicitation={"form": {}})
    session_id = await acp.new_session()
    start = len(acp.peer.messages)
    request_id = await acp.peer.request(
        "session/prompt",
        sessionId=session_id,
        prompt=[{"type": "text", "text": "Ask a question"}],
    )
    elicitation = await acp.peer.wait_for_request(
        "elicitation/create", pending=request_id, since=start
    )
    params = as_object(elicitation["params"])
    assert params["sessionId"] == session_id
    assert params["mode"] == "form"
    assert "requestId" not in params
    properties = as_object(as_object(params["requestedSchema"])["properties"])
    property_id, options = next(
        (key, json_array(as_object(prop)["oneOf"]))
        for key, prop in properties.items()
        if "oneOf" in as_object(prop)
    )
    assert "North" in [as_object(option)["const"] for option in options]
    await acp.peer.send(
        id=elicitation["id"], result={"action": "accept", "content": {property_id: "North"}}
    )
    result = as_object((await acp.peer.response(request_id))["result"])
    assert result["stopReason"] == "end_turn"
    assert "North" in message_text(acp.peer.updates(session_id), "agent_message_chunk")


async def test_form_elicitation_does_not_call_clients_without_form_support(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/elicitation#capability-negotiation
    await acp.initialize()
    session_id = await acp.new_session()
    result = await acp.prompt(session_id, "Ask a question")
    assert result["stopReason"] == "end_turn"
    assert "elicitation/create" not in [msg.get("method") for msg in acp.peer.messages]
