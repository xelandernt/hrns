"""Client identity and static bounds."""

from __future__ import annotations

from acp import PROTOCOL_VERSION

from .. import _version

#: Values shown to the agent in ``initialize``.
CLIENT_NAME = "hrns-client"
CLIENT_TITLE = "hrns terminal"
CLIENT_VERSION = _version.__version__

#: Stable ACP protocol version.
PROTOCOL_VERSION = PROTOCOL_VERSION

CONNECT_TIMEOUT = 20.0
MAX_MESSAGE_BYTES = 16 * 1024 * 1024

#: WebSocket transport bounds.
WS_PING_INTERVAL = 30.0
WS_PING_TIMEOUT = 30.0
WS_WRITE_LIMIT = 1024 * 1024
#: A peer that never acknowledges the close frame must not stall teardown; after a
#: failed handshake this used to add the library's 10-second default to every retry.
WS_CLOSE_TIMEOUT = 2.0
