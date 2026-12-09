"""Fixtures for the ACP runtime conformance suite."""

from collections.abc import AsyncIterator
from pathlib import Path

import pytest

from .peer import Peer
from .v1 import V1Client


@pytest.fixture
async def acp(tmp_path: Path) -> AsyncIterator[V1Client]:
    workspace = tmp_path.resolve()
    peer = await Peer.start(workspace)
    try:
        yield V1Client(workspace, peer)
    finally:
        await peer.close()
