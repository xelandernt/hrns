"""The bundled coding capability: the harness `Coder` plus the `apply_changes` batch tool."""

from __future__ import annotations

from dataclasses import dataclass

from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.tools import AgentDepsT
from pydantic_ai_harness.coder import Coder as _Coder

from .changes import ApplyChanges

__all__ = ["Coder"]

_PARALLEL_EFFICIENCY_INSTRUCTIONS = (
    "Batch independent read-only tool calls (such as multiple `read_file`, `grep`, `list_files`, "
    "or non-mutating `shell` commands) in the same turn instead of issuing them one by one. "
    "Batch multi-file edits into a single `apply_changes` call when the edits are known. "
    "Move from exploration to editing once you have located the relevant code; avoid redundant "
    "searches or unnecessary repository archaeology."
)


@dataclass
class _ExecutionEfficiency(AbstractCapability[AgentDepsT]):
    """Concise guidance encouraging parallel tool batching and focused edits."""

    def get_instructions(self) -> str:
        return _PARALLEL_EFFICIENCY_INSTRUCTIONS


class Coder(_Coder[AgentDepsT]):
    """The harness `Coder` with `apply_changes` and parallel tool-batching guidance.

    Every harness tool, instruction, guardrail, and context-management capability stays as
    it is. `apply_changes` batches writes and edits for many files into one approved call,
    validates the whole set before writing anything, and reports each file individually.
    Bind it exactly like the harness `Coder`, next to `LocalWorkspace(...)` or a sandbox.
    """

    def __post_init__(self) -> None:
        # Runs inside `CombinedCapability.__init__`, before the composition is normalized, so
        # the extra capabilities are flattened in like any other child.
        self.capabilities = [*self.capabilities, ApplyChanges(), _ExecutionEfficiency()]
        super().__post_init__()
