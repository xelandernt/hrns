import json
from collections import Counter
from pathlib import Path

from inspect_ai.event import ModelEvent
from inspect_ai.log import EvalLog, EvalSample
from inspect_ai.model import ModelUsage


def sample_result(sample: EvalSample) -> dict[str, object]:
    calls = [event for event in sample.events if isinstance(event, ModelEvent)]
    usage = list(sample.model_usage.values())
    return {
        "id": sample.id,
        "epoch": sample.epoch,
        "scores": {name: score.value for name, score in (sample.scores or {}).items()},
        "wall_seconds": sample.total_time,
        "working_seconds": sample.working_time,
        "top_level_turns": sample.turn_count,
        "model_calls": len(calls),
        "model_names": sorted({event.model for event in calls}),
        "served_model_names": sorted({event.output.model for event in calls if event.output.model}),
        "reasoning_efforts": sorted(
            {event.config.reasoning_effort or "default" for event in calls}
        ),
        "model_api_retries": sum(event.retries or 0 for event in calls),
        "model_call_errors": sum(event.error is not None for event in calls),
        "model_usage": {name: tokens.model_dump() for name, tokens in sample.model_usage.items()},
        "estimated_cost_usd": estimated_cost(usage),
        "limit": sample.limit.model_dump(mode="json") if sample.limit else None,
        "error": sample.error.message if sample.error else None,
    }


def estimated_cost(usage: list[ModelUsage]) -> float | None:
    costs = [tokens.total_cost for tokens in usage]
    return sum(cost for cost in costs if cost is not None) if costs and None not in costs else None


def _merge_model_usage(logs: list[EvalLog]) -> dict[str, ModelUsage]:
    merged: dict[str, ModelUsage] = {}
    for log in logs:
        for name, tokens in log.stats.model_usage.items():
            if name not in merged:
                merged[name] = tokens.model_copy()
            else:
                merged[name] = merged[name] + tokens
    return merged


def write_report(output: Path, logs: dict[str, list[EvalLog]], expected: int) -> None:
    report = {}
    for harness, harness_logs in logs.items():
        eval_samples = [sample for log in harness_logs for sample in (log.samples or [])]
        samples = [sample_result(sample) for sample in eval_samples]
        limits = Counter(sample.limit.type for sample in eval_samples if sample.limit)
        resolved = sum(
            any(score == 1.0 for score in sample["scores"].values())
            for sample in samples
            if isinstance(sample["scores"], dict)
        )
        scored = sum(bool(sample["scores"]) for sample in samples)
        merged_usage = _merge_model_usage(harness_logs)
        statuses = [log.status for log in harness_logs]
        if all(status == "success" for status in statuses) and statuses:
            status = "success"
        elif any(status == "error" for status in statuses):
            status = "error"
        else:
            status = statuses[-1] if statuses else "started"
        errors = [log.error.message for log in harness_logs if log.error]
        report[harness] = {
            "status": status,
            "batches_completed": len(harness_logs),
            "expected_samples": expected,
            "logged_samples": len(samples),
            "scored_samples": scored,
            "resolved_samples": resolved,
            "resolve_rate": resolved / expected if expected else 0.0,
            "scored_resolve_rate": resolved / scored if scored else 0.0,
            "sample_errors": sum(bool(sample["error"]) for sample in samples),
            "limit_counts": dict(limits),
            "model_calls": sum(
                isinstance(event, ModelEvent) for sample in eval_samples for event in sample.events
            ),
            "model_usage": {name: tokens.model_dump() for name, tokens in merged_usage.items()},
            "estimated_cost_usd": estimated_cost(list(merged_usage.values())),
            "error": "; ".join(errors) if errors else None,
            "samples": samples,
        }

    (output / "summary.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
