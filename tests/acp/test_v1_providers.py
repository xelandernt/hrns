"""ACP v1 provider configuration and advertised authentication methods."""

import asyncio

from .peer import TIMEOUT, Message, as_object
from .v1 import V1Case, json_array


class ProvidersTests(V1Case):
    async def provider(self, provider_id: str) -> Message:
        result = await self.peer.call("providers/list")
        return next(
            as_object(row)
            for row in json_array(result["providers"])
            if as_object(row)["providerId"] == provider_id
        )

    async def initialize_providers(self) -> None:
        result = await self.initialize()
        self.assertIsInstance(as_object(result["agentCapabilities"])["providers"], dict)

    async def test_provider_route_can_be_set_and_disabled(self) -> None:
        # https://agentclientprotocol.com/rfds/custom-llm-endpoint#behavior
        await self.initialize_providers()
        original = await self.provider("secondary")
        self.assertIs(original["required"], False)
        self.assertIn("openai", json_array(original["supported"]))
        url = "https://gateway.invalid/v1"
        await self.peer.call(
            "providers/set",
            providerId="secondary",
            apiType="openai",
            baseUrl=url,
            headers={"Authorization": "Bearer synthetic-test-value"},
        )
        configured = await self.provider("secondary")
        self.assertEqual(configured["current"], {"apiType": "openai", "baseUrl": url})
        self.assertNotIn("synthetic-test-value", repr(configured))
        await self.peer.call("providers/disable", providerId="secondary")
        self.assertIsNone((await self.provider("secondary")).get("current"))
        await self.peer.call("providers/disable", providerId="does-not-exist")

    async def test_provider_rejects_bad_routes_and_required_disable(self) -> None:
        # https://agentclientprotocol.com/rfds/custom-llm-endpoint#behavior
        await self.initialize_providers()
        self.assertIs((await self.provider("primary"))["required"], True)
        error = await self.peer.error("providers/disable", providerId="primary")
        self.assertEqual(error["code"], -32602)
        for provider, api_type in (("primary", "_unsupported"), ("unknown", "openai")):
            with self.subTest(provider=provider, api_type=api_type):
                error = await self.peer.error(
                    "providers/set",
                    providerId=provider,
                    apiType=api_type,
                    baseUrl="https://gateway.invalid/v1",
                )
                self.assertEqual(error["code"], -32602)

    async def test_terminal_auth_is_advertised_to_capable_client(self) -> None:
        # https://agentclientprotocol.com/rfds/auth-methods#client-capability
        result = await self.initialize(auth={"terminal": True})
        methods = [as_object(row) for row in json_array(result["authMethods"])]
        method = next(row for row in methods if row.get("type") == "terminal")
        self.assertTrue(method["id"])
        self.assertTrue(method["name"])
        self.assertTrue(all(isinstance(arg, str) for arg in json_array(method["args"])))

    async def test_terminal_auth_is_omitted_without_client_capability(self) -> None:
        # https://agentclientprotocol.com/rfds/auth-methods#client-capability
        result = await self.initialize()
        methods = [as_object(row) for row in json_array(result["authMethods"])]
        self.assertNotIn("terminal", [method.get("type") for method in methods])

    async def test_api_key_auth_does_not_use_form_elicitation(self) -> None:
        # https://agentclientprotocol.com/protocol/v1/elicitation#form-mode
        result = await self.initialize(elicitation={"form": {}})
        ids = [as_object(row)["id"] for row in json_array(result["authMethods"])]
        if "primary:api-key" not in ids:
            return  # The agent may offer a different authentication flow.
        request = await self.peer.request("authenticate", methodId="primary:api-key")
        credential_forms = []
        async with asyncio.timeout(TIMEOUT):
            while request not in self.peer.responses:
                message = await self.peer.receive()
                if message.get("method") == "elicitation/create":
                    params = as_object(message["params"])
                    if params.get("mode") == "form":
                        props = as_object(as_object(params["requestedSchema"])["properties"])
                        if "api_key" in props or "api key" in str(params["message"]).lower():
                            credential_forms.append(params)
                    await self.peer.send(id=message["id"], result={"action": "cancel"})
        self.assertEqual(credential_forms, [], "ACP form elicitation must never collect API keys")
