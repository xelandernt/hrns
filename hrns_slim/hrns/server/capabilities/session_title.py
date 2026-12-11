"""Agent-driven session naming, independent of client protocols."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Generator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field, replace

from pydantic_ai import RunContext
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import FunctionToolset

__all__ = ["RENAME_SESSION_TOOL_NAME", "SessionTitle", "SessionTitleSetter", "bind_session_title"]

RENAME_SESSION_TOOL_NAME = "rename_session"

#: Persists a title for the bound session and returns the title actually stored,
#: or ``None`` when the requested title was blank.
SessionTitleSetter = Callable[[str], Awaitable[str | None]]

_session_title: ContextVar[SessionTitleSetter | None] = ContextVar(
    "hrns_session_title", default=None
)


@contextmanager
def bind_session_title(setter: SessionTitleSetter) -> Generator[None, None, None]:
    """Bind the current session's title setter without mutating the shared agent."""
    token = _session_title.set(setter)
    try:
        yield
    finally:
        _session_title.reset(token)


@dataclass
class SessionTitle(AbstractCapability[AgentDepsT]):
    """A ``rename_session`` tool for runs bound to a session.

    The hrns ACP runtime binds its session's title setter. Runs without a binding,
    such as direct ``agent.run`` calls, get neither the tool nor its instructions.
    """

    id: str | None = "hrns.session_title"
    _setter: SessionTitleSetter | None = field(default=None, init=False, repr=False)

    async def for_run(self, ctx: RunContext[AgentDepsT]) -> SessionTitle[AgentDepsT]:
        clone = replace(self)
        clone._setter = _session_title.get()
        return clone

    def get_instructions(self) -> str | None:
        if self._setter is None:
            return None
        return (
            f"At the start of a new session, call {RENAME_SESSION_TOOL_NAME} once with a short, "
            "descriptive title for the user's task. Do not rename the session again "
            "unless the user asks."
        )

    def get_toolset(self) -> FunctionToolset[AgentDepsT] | None:
        setter = self._setter
        if setter is None:
            return None
        tools = FunctionToolset[AgentDepsT](id="hrns.session_title")

        @tools.tool_plain(name=RENAME_SESSION_TOOL_NAME)
        async def rename_session(title: str) -> str:
            """Set the title of the current session.

            Args:
                title: A short, descriptive title of at most 80 characters.
            """
            stored = await setter(title)
            if stored is None:
                return "Title must not be blank; the session was not renamed."
            return f"Session renamed to {stored!r}."

        return tools
