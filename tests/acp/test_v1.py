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
