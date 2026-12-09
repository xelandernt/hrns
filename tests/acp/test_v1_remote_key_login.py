"""ACP discovery and the authenticated HTTPS credential submission contract."""

import logging
from collections.abc import AsyncGenerator, Iterator
from contextlib import asynccontextmanager
from dataclasses import dataclass, field

import pytest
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


@dataclass
class KeyLoginState:
    saved: list[tuple[str, str, str, str]] = field(default_factory=list)
    discovery_unavailable: bool = False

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


@pytest.fixture
def login_state() -> KeyLoginState:
    return KeyLoginState()


@pytest.fixture
def client(login_state: KeyLoginState) -> Iterator[TestClient]:
    server = AcpServer[str]()
    server.add_agent("agent", factory=lambda _: Agent(TestModel()), deps=None)

    @asynccontextmanager
    async def lifespan(_: FastAPI) -> AsyncGenerator[None, None]:
        async with server:
            yield

    app = FastAPI(lifespan=lifespan)
    server.mount_acp(
        app,
        authenticate=login_state.authenticate,
        api_key_login=ApiKeyLogin(
            list_providers=login_state.providers, save_key=login_state.save_key
        ),
    )
    with TestClient(app, base_url="https://testserver", root_path=ROOT) as client:
        yield client


def initialize(client: TestClient, *, opt_in: bool = True, scheme: str = "wss") -> Message:
    with client.websocket_connect(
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
        assert websocket.receive()["type"] == "websocket.close"
    assert "error" not in response
    return as_object(response["result"])


def test_discovered_https_endpoint_saves_under_authenticated_principal(
    client: TestClient, login_state: KeyLoginState
) -> None:
    methods = json_array(initialize(client)["authMethods"])
    assert len(methods) == 1
    metadata = as_object(as_object(methods[0])["_meta"])
    descriptor = as_object(metadata[CAPABILITY])
    submit_path = f"{ROOT}/acp/agent/api-key-login"
    assert descriptor == {"providerId": "writer-provider", "path": submit_path}
    key = "synthetic-provider-key"
    payload = {"providerId": descriptor["providerId"], "apiKey": key}

    assert client.post(submit_path, json=payload).status_code == 401
    assert client.post(submit_path, headers=OTHER_HEADERS, json=payload).status_code == 403
    assert (
        client.post(
            f"http://testserver{submit_path}", headers=WRITER_HEADERS, json=payload
        ).status_code
        == 403
    )
    assert login_state.saved == []

    response = client.post(submit_path, headers=WRITER_HEADERS, json=payload)
    assert response.status_code == 204
    assert response.content == b""
    assert login_state.saved == [("writer", "agent", "writer-provider", key)]


def test_key_login_requires_secure_transport_and_client_opt_in(client: TestClient) -> None:
    assert initialize(client, opt_in=False)["authMethods"] == []
    assert initialize(client, scheme="ws")["authMethods"] == []


def test_provider_discovery_failure_keeps_acp_available(
    client: TestClient, login_state: KeyLoginState, caplog: pytest.LogCaptureFixture
) -> None:
    login_state.discovery_unavailable = True
    logger = "hrns.server.acp.adapter"
    with caplog.at_level(logging.WARNING, logger=logger):
        result = initialize(client)
    assert any(
        record.name == logger and record.levelno >= logging.WARNING for record in caplog.records
    )
    assert result["protocolVersion"] == 1
    assert result["authMethods"] == []
