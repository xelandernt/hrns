"""Fixtures for the ACP runtime conformance suite."""

from collections.abc import AsyncIterator
from pathlib import Path

import pytest

from .peer import Peer
from .v1 import V1Client


@pytest.fixture
def agent_args() -> tuple[str, ...]:
    return ()


@pytest.fixture
async def acp(tmp_path: Path, agent_args: tuple[str, ...]) -> AsyncIterator[V1Client]:
    workspace = tmp_path.resolve()
    peer = await Peer.start(workspace, *agent_args)
    try:
        yield V1Client(workspace, peer)
    finally:
        await peer.close()
