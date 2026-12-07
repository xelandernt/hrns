"""ACP discovery and the authenticated HTTPS credential submission contract."""

from contextlib import asynccontextmanager
from unittest import TestCase

from fastapi import FastAPI
from fastapi.testclient import TestClient
from pydantic import SecretStr
from pydantic_ai import Agent
from pydantic_ai.models.test import TestModel
from starlette.requests import HTTPConnection

from hrns.server import AcpServer, ApiKeyLogin

from .peer import Message, as_object
from .v1 import json_array

CAPABILITY = "hrns/providers/api-key-login"
WRITER_HEADERS = {"Authorization": "Bearer fixture-writer"}
OTHER_HEADERS = {"Authorization": "Bearer fixture-other"}
ROOT = "/deploy"


class RemoteKeyLoginTests(TestCase):
    def setUp(self) -> None:
        self.saved: list[tuple[str, str, str, str]] = []
        self.discovery_unavailable = False
        server = AcpServer[str]()
        server.add_agent("agent", factory=lambda _: Agent(TestModel()), deps=None)

        @asynccontextmanager
        async def lifespan(_: FastAPI):
            async with server:
                yield

        app = FastAPI(lifespan=lifespan)
        server.mount_acp(
            app,
            authenticate=self.authenticate,
            api_key_login=ApiKeyLogin(list_providers=self.providers, save_key=self.save_key),
        )
        self.client = self.enterContext(
            TestClient(app, base_url="https://testserver", root_path=ROOT)
        )

    @staticmethod
    async def authenticate(connection: HTTPConnection) -> str | None:
        return {"Bearer fixture-writer": "writer", "Bearer fixture-other": "other"}.get(
            connection.headers.get("authorization", "")
        )

    async def providers(self, principal: str, agent_id: str) -> list[str]:
        if self.discovery_unavailable:
            raise ConnectionError("Fixture provider list unavailable")
        return [f"{principal}-provider"] if agent_id == "agent" else []

    async def save_key(
        self, principal: str, agent_id: str, provider_id: str, key: SecretStr
    ) -> None:
        self.saved.append((principal, agent_id, provider_id, key.get_secret_value()))

    def initialize(self, *, opt_in: bool = True, scheme: str = "wss") -> Message:
        with self.client.websocket_connect(
            f"{scheme}://testserver/acp/agent", headers=WRITER_HEADERS
        ) as websocket:
            websocket.send_json(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {"_meta": {CAPABILITY: opt_in}},
                    },
                }
            )
            response = as_object(websocket.receive_json())
            websocket.close()
            self.assertEqual(websocket.receive()["type"], "websocket.close")
        self.assertNotIn("error", response)
        return as_object(response["result"])

    def test_discovered_https_endpoint_saves_under_authenticated_principal(self) -> None:
        methods = json_array(self.initialize()["authMethods"])
        self.assertEqual(len(methods), 1)
        metadata = as_object(as_object(methods[0])["_meta"])
        descriptor = as_object(metadata[CAPABILITY])
        submit_path = f"{ROOT}/acp/agent/api-key-login"
        self.assertEqual(descriptor, {"providerId": "writer-provider", "path": submit_path})
        key = "synthetic-provider-key"
        payload = {"providerId": descriptor["providerId"], "apiKey": key}

        self.assertEqual(self.client.post(submit_path, json=payload).status_code, 401)
        self.assertEqual(
            self.client.post(submit_path, headers=OTHER_HEADERS, json=payload).status_code, 403
        )
        self.assertEqual(
            self.client.post(
                f"http://testserver{submit_path}", headers=WRITER_HEADERS, json=payload
            ).status_code,
            403,
        )
        self.assertEqual(self.saved, [])

        response = self.client.post(submit_path, headers=WRITER_HEADERS, json=payload)
        self.assertEqual(response.status_code, 204)
        self.assertEqual(response.content, b"")
        self.assertEqual(self.saved, [("writer", "agent", "writer-provider", key)])

    def test_key_login_requires_secure_transport_and_client_opt_in(self) -> None:
        self.assertEqual(self.initialize(opt_in=False)["authMethods"], [])
        self.assertEqual(self.initialize(scheme="ws")["authMethods"], [])

    def test_provider_discovery_failure_keeps_acp_available(self) -> None:
        self.discovery_unavailable = True
        with self.assertLogs("hrns.server.acp.adapter", level="WARNING"):
            result = self.initialize()
        self.assertEqual(result["protocolVersion"], 1)
        self.assertEqual(result["authMethods"], [])
