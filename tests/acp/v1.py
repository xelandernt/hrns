"""Common ACP v1 requests and assertions."""

from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import IsolatedAsyncioTestCase

from .peer import Message, Peer, as_object


class V1Case(IsolatedAsyncioTestCase):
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


def json_array(value: object) -> list[object]:
    assert isinstance(value, list), value
    return value


def message_text(updates: list[Message], kind: str) -> str:
    return "".join(
        str(as_object(update["content"])["text"])
        for update in updates
        if update["sessionUpdate"] == kind
    )
