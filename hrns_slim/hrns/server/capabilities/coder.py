"""The bundled coding capability: the harness `Coder` plus the `apply_changes` batch tool."""

from __future__ import annotations

from dataclasses import dataclass, replace

from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.tools import AgentDepsT
from pydantic_ai_harness.coder import Coder as _Coder
from pydantic_ai_harness.tool_output_limits import ToolOutputLimits

from .changes import ApplyChanges
from .subagent_output import limit_tool_output

__all__ = ["Coder"]

_PARALLEL_EFFICIENCY_INSTRUCTIONS = (
    "Execution efficiency:\n"
    "- Parallelize independent read-only actions in a single turn: issue multiple `read_file`, "
    "`grep`, or non-mutating `shell` calls together instead of one per turn. Batch multi-file "
    "edits into one `apply_changes` call once the edits are known.\n"
    "- Search selectively: use `grep` or a scoped `list_files(path=..., glob=...)` targeting the "
    "relevant subdirectory; avoid calling `list_files(path='.')` without a narrow path or glob on "
    "large repositories.\n"
    "- Move from exploration to editing once you have located the relevant code; avoid redundant "
    "searches or unnecessary repository archaeology.\n"
    "- Test narrowly first: run only the specific test module, test case, or focused reproduction "
    "covering your change instead of the entire repository test suite. Do not launch full test "
    "suites in background mode or write `sleep` polling loops; run targeted foreground commands "
    "that finish quickly."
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
        self.capabilities = [
            *(
                replace(capability, tool_filter=limit_tool_output)
                if isinstance(capability, ToolOutputLimits)
                and capability.id == "coder_tool_output_limits"
                else capability
                for capability in self.capabilities
            ),
            ApplyChanges(),
            _ExecutionEfficiency(),
        ]
        super().__post_init__()
