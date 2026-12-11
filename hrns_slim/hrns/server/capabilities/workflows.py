"""Model-facing tools for a saved workflow catalog."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Generator
from contextlib import contextmanager
from contextvars import ContextVar
from pathlib import Path

from pydantic import JsonValue
from pydantic_ai import RunContext
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.exceptions import ToolFailed
from pydantic_ai.tools import AgentDepsT, ToolAnnotations
from pydantic_ai.toolsets import FunctionToolset

from ..workflow_execution import execute_workflow
from ..workflow_store import Workflow, WorkflowStore

_current_principal: ContextVar[object | None] = ContextVar("hrns_workflow_principal", default=None)


@contextmanager
def bind_workflow_principal(principal: object | None) -> Generator[None]:
    token = _current_principal.set(principal)
    try:
        yield
    finally:
        _current_principal.reset(token)


class Workflows(AbstractCapability[AgentDepsT]):
    """Expose saved workflows backed by a local SQLite catalog.

    `principal` maps the calling ACP principal to a stable catalog key.
    Return `None` to use the shared catalog, or raise `ToolFailed` to deny access.
    """

    def __init__(
        self,
        path: Path,
        *,
        principal: Callable[[object | None], str | None] | None = None,
        approval: bool = True,
    ) -> None:
        self._store = WorkflowStore(path)
        self._principal = principal
        self._toolset = FunctionToolset[AgentDepsT](id="hrns.workflows")
        direct = ToolAnnotations(model_facing=True)

        self._toolset.add_function(self.list_workflows, annotations=direct)
        self._toolset.add_function(
            self.create_workflow, requires_approval=approval, annotations=direct
        )
        self._toolset.add_function(
            self.replace_workflow, requires_approval=approval, annotations=direct
        )
        self._toolset.add_function(
            self.delete_workflow, requires_approval=approval, annotations=direct
        )
        self._toolset.add_function(
            self.run_workflow,
            takes_ctx=True,
            requires_approval=approval,
            annotations=direct,
            sequential=True,
        )

    def get_toolset(self) -> FunctionToolset[AgentDepsT]:
        return self._toolset

    def _scope(self) -> str:
        value = self._principal(_current_principal.get()) if self._principal is not None else None
        return "" if value is None else f"principal:{value}"

    async def list_workflows(self, name: str | None = None) -> list[dict[str, object]]:
        """List workflows with their revision, input schema and required tools. Pass a name to read its source."""
        scope = self._scope()
        if name is None:
            workflows = await asyncio.to_thread(self._store.list_workflows, scope)
            return [
                {**workflow.model_dump(exclude={"code"}), "revision": workflow.revision}
                for workflow in workflows
            ]
        workflow = await asyncio.to_thread(self._store.get, scope, name)
        return [{**workflow.model_dump(), "revision": workflow.revision}]

    async def create_workflow(
        self,
        name: str,
        description: str,
        code: str,
        input_schema: dict[str, JsonValue],
        required_tools: list[str],
    ) -> str:
        """Save a new Code Mode script. Read its argument dictionary as `inputs`. Declare every tool by its original name. The last expression is the result."""
        workflow = Workflow(
            name=name,
            description=description,
            code=code,
            input_schema=input_schema,
            required_tools=tuple(required_tools),
        )
        await asyncio.to_thread(self._store.save, self._scope(), workflow)
        return workflow.revision

    async def replace_workflow(
        self,
        name: str,
        description: str,
        code: str,
        input_schema: dict[str, JsonValue],
        required_tools: list[str],
    ) -> str:
        """Replace an existing workflow definition, including its inputs and required tools."""
        workflow = Workflow(
            name=name,
            description=description,
            code=code,
            input_schema=input_schema,
            required_tools=tuple(required_tools),
        )
        await asyncio.to_thread(self._store.save, self._scope(), workflow, replace=True)
        return workflow.revision

    async def delete_workflow(self, name: str) -> str:
        """Delete a saved workflow by name."""
        await asyncio.to_thread(self._store.delete, self._scope(), name)
        return f"Deleted workflow {name!r}."

    async def run_workflow(
        self, ctx: RunContext[AgentDepsT], name: str, revision: str, arguments: dict[str, JsonValue]
    ) -> object:
        """Run a saved workflow. Use the revision and the argument schema from list_workflows."""
        workflow = await asyncio.to_thread(self._store.get, self._scope(), name)
        if workflow.revision != revision:
            raise ToolFailed(
                f"Workflow {name!r} changed. Call list_workflows to read its current revision."
            )
        return await execute_workflow(ctx, workflow, arguments)
