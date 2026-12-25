"""Usage limits shared by all runs that one prompt leads to."""

from __future__ import annotations

from copy import copy
from dataclasses import dataclass, field, fields

from pydantic_ai import UsageLimitExceeded
from pydantic_ai.usage import RunUsage, UsageLimits


@dataclass(repr=False)
class SharedUsageLimits(UsageLimits):
    """Limits that also count what other runs of the same prompt have used.

    Runs count into the `RunUsage` they were given, so `runs` stays current while they run.
    """

    #: The usage of every run the prompt led to, shared by the limits of all of them.
    runs: list[RunUsage] = field(default_factory=list[RunUsage])
    #: The entries of `runs` that these limits do not add, because the checked run or an earlier
    #: run of the same turn counts into them.
    own: list[RunUsage] = field(default_factory=list[RunUsage])

    @classmethod
    def for_prompt(cls, limits: UsageLimits) -> SharedUsageLimits:
        return cls(**{item.name: getattr(limits, item.name) for item in fields(UsageLimits)})

    def for_new_run(self) -> SharedUsageLimits:
        """Return the same limits for a turn, or for a subagent that no turn waits for."""
        shared = copy(self)
        shared.own = []
        return shared

    def track(self, usage: RunUsage) -> RunUsage:
        """Count the run that is given ``usage`` and these limits."""
        self.runs.append(usage)
        self.own.append(usage)
        return usage

    def exhausted(self) -> bool:
        """Return whether another turn could not send a model request."""
        try:
            self.for_new_run().check_before_request(RunUsage())
        except UsageLimitExceeded:
            return True
        return False

    def _with_other_runs(self, usage: RunUsage) -> RunUsage:
        total = copy(usage)
        for run in self.runs:
            if not any(run is own for own in self.own):
                total.incr(run)
        return total

    def check_before_request(self, usage: RunUsage) -> None:
        super().check_before_request(self._with_other_runs(usage))

    def check_cost(self, usage: RunUsage, *, warn_if_cost_unavailable: bool = True) -> None:
        super().check_cost(
            self._with_other_runs(usage), warn_if_cost_unavailable=warn_if_cost_unavailable
        )

    def _check_token_limits(self, usage: RunUsage) -> None:
        super()._check_token_limits(self._with_other_runs(usage))

    def check_before_tool_call(self, projected_usage: RunUsage) -> None:
        super().check_before_tool_call(self._with_other_runs(projected_usage))
