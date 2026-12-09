"""ACP v1 provider configuration and advertised authentication methods."""

import asyncio

import pytest

from .peer import TIMEOUT, Message, as_object
from .v1 import V1Client, json_array


async def provider(acp: V1Client, provider_id: str) -> Message:
    result = await acp.peer.call("providers/list")
    return next(
        as_object(row)
        for row in json_array(result["providers"])
        if as_object(row)["providerId"] == provider_id
    )


async def initialize_providers(acp: V1Client) -> None:
    result = await acp.initialize()
    assert isinstance(as_object(result["agentCapabilities"])["providers"], dict)


async def test_provider_route_can_be_set_and_disabled(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/custom-llm-endpoint#behavior
    await initialize_providers(acp)
    original = await provider(acp, "secondary")
    assert original["required"] is False
    assert "openai" in json_array(original["supported"])
    url = "https://gateway.invalid/v1"
    await acp.peer.call(
        "providers/set",
        providerId="secondary",
        apiType="openai",
        baseUrl=url,
        headers={"Authorization": "Bearer synthetic-test-value"},
    )
    configured = await provider(acp, "secondary")
    assert configured["current"] == {"apiType": "openai", "baseUrl": url}
    assert "synthetic-test-value" not in repr(configured)
    await acp.peer.call("providers/disable", providerId="secondary")
    assert (await provider(acp, "secondary")).get("current") is None
    await acp.peer.call("providers/disable", providerId="does-not-exist")


async def test_provider_rejects_bad_routes_and_required_disable(
    acp: V1Client, subtests: pytest.Subtests
) -> None:
    # https://agentclientprotocol.com/rfds/custom-llm-endpoint#behavior
    await initialize_providers(acp)
    assert (await provider(acp, "primary"))["required"] is True
    error = await acp.peer.error("providers/disable", providerId="primary")
    assert error["code"] == -32602
    for provider_id, api_type in (("primary", "_unsupported"), ("unknown", "openai")):
        with subtests.test(provider=provider_id, api_type=api_type):
            error = await acp.peer.error(
                "providers/set",
                providerId=provider_id,
                apiType=api_type,
                baseUrl="https://gateway.invalid/v1",
            )
            assert error["code"] == -32602


async def test_terminal_auth_is_advertised_to_capable_client(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/auth-methods#client-capability
    result = await acp.initialize(auth={"terminal": True})
    methods = [as_object(row) for row in json_array(result["authMethods"])]
    method = next(row for row in methods if row.get("type") == "terminal")
    assert method["id"]
    assert method["name"]
    assert all(isinstance(arg, str) for arg in json_array(method["args"]))


async def test_terminal_auth_is_omitted_without_client_capability(acp: V1Client) -> None:
    # https://agentclientprotocol.com/rfds/auth-methods#client-capability
    result = await acp.initialize()
    methods = [as_object(row) for row in json_array(result["authMethods"])]
    assert "terminal" not in [method.get("type") for method in methods]


async def test_api_key_auth_does_not_use_form_elicitation(acp: V1Client) -> None:
    # https://agentclientprotocol.com/protocol/v1/elicitation#form-mode
    result = await acp.initialize(elicitation={"form": {}})
    ids = [as_object(row)["id"] for row in json_array(result["authMethods"])]
    if "primary:api-key" not in ids:
        return  # The agent may offer a different authentication flow.
    request = await acp.peer.request("authenticate", methodId="primary:api-key")
    credential_forms = []
    async with asyncio.timeout(TIMEOUT):
        while request not in acp.peer.responses:
            message = await acp.peer.receive()
            if message.get("method") == "elicitation/create":
                params = as_object(message["params"])
                if params.get("mode") == "form":
                    props = as_object(as_object(params["requestedSchema"])["properties"])
                    if "api_key" in props or "api key" in str(params["message"]).lower():
                        credential_forms.append(params)
                await acp.peer.send(id=message["id"], result={"action": "cancel"})
    assert credential_forms == [], "ACP form elicitation must never collect API keys"
