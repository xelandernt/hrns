import copy
import json
import os
import re
import subprocess
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from urllib.request import urlopen

import yaml
from config import DIRECTORY, Versions, load_config
from hrns_agent import hrns_agent
from inspect_ai import eval_set, task_with
from inspect_ai.dataset import Sample
from inspect_ai.log import EvalLog, read_eval_log
from inspect_ai.model import ChatCompletionChoice
from inspect_ai.model import _openai as inspect_openai
from inspect_ai.model._reasoning import reasoning_to_think_tag
from inspect_ai.util import SandboxEnvironmentSpec
from inspect_evals.swe_bench import swe_bench
from inspect_swe import codex_cli, opencode
from openai.types.chat import ChatCompletionMessage
from openai.types.chat.chat_completion import Choice, ChoiceLogprobs
from report import write_report

WORKSPACE = "/testbed"
GIT_SHA_RE = re.compile(r"^[0-9a-fA-F]{7,40}$")
REPO_ROOT = DIRECTORY.parent


def patch_inspect_completions_reasoning() -> None:
    """Preserve ContentReasoning in Inspect's /v1/chat/completions agent bridge.

    Upstream inspect_ai.model._openai.openai_chat_choices() discards the
    extra_body returned by openai_assistant_content(), silently stripping
    reasoning_content for DeepSeek/OpenAI-compatible models on every turn.
    Serializing reasoning via reasoning_to_think_tag matches Inspect's
    /v1/responses bridge so messages_from_openai() restores ContentReasoning
    and its internal="reasoning_content" source on the next turn.
    """

    def openai_chat_choices_with_reasoning(
        choices: list[ChatCompletionChoice],
    ) -> list[Choice]:
        oai_choices: list[Choice] = []
        for index, choice in enumerate(choices):
            content, _ = inspect_openai.openai_assistant_content(
                choice.message, reasoning_handler=reasoning_to_think_tag
            )
            tool_calls = (
                [inspect_openai.openai_chat_tool_call(tc) for tc in choice.message.tool_calls]
                if choice.message.tool_calls
                else None
            )
            message = ChatCompletionMessage(
                role="assistant", content=content, tool_calls=tool_calls
            )
            oai_choices.append(
                Choice(
                    finish_reason=inspect_openai.openai_finish_reason(choice.stop_reason),
                    index=index,
                    message=message,
                    logprobs=(
                        ChoiceLogprobs(**choice.logprobs.model_dump())
                        if choice.logprobs is not None
                        else None
                    ),
                )
            )
        return oai_choices

    inspect_openai.openai_chat_choices = openai_chat_choices_with_reasoning


@dataclass(frozen=True)
class HrnsSource:
    label: str
    install_spec: str
    build_context: Path


def latest_hrns_version() -> str:
    try:
        with urlopen("https://pypi.org/pypi/hrns/json", timeout=20) as response:
            version = json.load(response)["info"]["version"]
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise SystemExit(f"Could not resolve the latest hrns release from PyPI: {error}") from None
    if not isinstance(version, str) or not re.fullmatch(r"[A-Za-z0-9.!+_-]+", version):
        raise SystemExit("PyPI returned an invalid hrns version.")
    return version


def resolve_hrns_source(versions: Versions) -> HrnsSource:
    target = versions.hrns
    if target == "local":
        return HrnsSource(
            label=f"local:{REPO_ROOT / 'hrns_slim'}",
            install_spec="/tmp/hrns-build-context/hrns_slim[headless,server]",
            build_context=REPO_ROOT,
        )
    if target == "latest":
        version = latest_hrns_version()
        return HrnsSource(
            label=f"pypi:hrns=={version}",
            install_spec=f"hrns=={version}",
            build_context=DIRECTORY,
        )
    if GIT_SHA_RE.fullmatch(target):
        repo = str(versions.hrns_repo).rstrip("/")
        # Install hrns-slim directly from the subdirectory at that commit; the root
        # package is a meta-package that pins hrns-slim==<git-derived-version>.
        spec = f"hrns-slim[headless,server] @ git+{repo}@{target}#subdirectory=hrns_slim"
        return HrnsSource(
            label=f"git:{repo}@{target}",
            install_spec=spec,
            build_context=DIRECTORY,
        )
    return HrnsSource(
        label=f"pypi:hrns=={target}",
        install_spec=f"hrns=={target}",
        build_context=DIRECTORY,
    )


def sandbox_config(
    run_dir: Path, sample_ids: set[str] | None, hrns_source: HrnsSource, build_id: str
) -> Callable[[str, Sample], SandboxEnvironmentSpec]:
    def configure_sandbox(sandbox_type: str, sample: Sample) -> SandboxEnvironmentSpec:
        sample_id = str(sample.id)
        if sample_ids is not None and sample_id not in sample_ids:
            return SandboxEnvironmentSpec(type=sandbox_type)

        image = (sample.metadata or {}).get("image_name")
        if not isinstance(image, str) or not image:
            raise ValueError(f"SWE-bench did not resolve an image for {sample_id}.")
        compose = {
            "services": {
                "default": {
                    "platform": "linux/amd64",
                    "command": ["sleep", "infinity"],
                    "working_dir": WORKSPACE,
                    "network_mode": "none",
                    "build": {
                        "context": str(hrns_source.build_context),
                        "dockerfile": str(DIRECTORY / "Dockerfile"),
                        "args": {
                            "SWE_IMAGE": image,
                            "HRNS_INSTALL_SPEC": hrns_source.install_spec,
                            "BENCHMARK_BUILD_ID": build_id,
                        },
                    },
                }
            }
        }
        path = run_dir / f"{sample_id}.yaml"
        path.write_text(yaml.safe_dump(compose), encoding="utf-8")
        return SandboxEnvironmentSpec(type=sandbox_type, config=str(path))

    return configure_sandbox


def cleanup_docker_batch(images: list[str]) -> None:
    """Reclaim disk space after a batch by removing its SWE-bench images and build cache."""
    if images:
        subprocess.run(["docker", "rmi", "-f", *images], check=False, capture_output=True)
    subprocess.run(
        ["docker", "builder", "prune", "-f", "--reserved-space", "2GB"],
        check=False,
        capture_output=True,
    )
    subprocess.run(["docker", "image", "prune", "-f"], check=False, capture_output=True)


def chunked(items: list[str], size: int | None) -> list[list[str]]:
    if size is None or size >= len(items):
        return [items]
    return [items[i : i + size] for i in range(0, len(items), size)]


def main() -> None:
    patch_inspect_completions_reasoning()
    config = load_config()
    os.environ.update(config.env)
    hrns_source = resolve_hrns_source(config.versions)
    model_slug = config.model.slug
    run = config.run
    run_id = run.run_name or datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    output = DIRECTORY / "benchmark-results" / run_id
    sandboxes = output / "sandboxes"
    sandboxes.mkdir(parents=True, exist_ok=True)
    selected_ids = set(run.sample_ids) if run.sample_ids is not None else None
    # Override inspect_evals' default 30-message cap unless explicitly configured.
    task = task_with(
        swe_bench(sandbox_config=sandbox_config(sandboxes, selected_ids, hrns_source, run_id)),
        message_limit=run.message_limit,
    )
    dataset_order = [str(sample.id) for sample in task.dataset]
    image_by_id = {
        str(sample.id): str((sample.metadata or {}).get("image_name", ""))
        for sample in task.dataset
    }
    dataset_ids = set(dataset_order)
    if selected_ids is not None:
        missing = selected_ids - dataset_ids
        if missing:
            raise SystemExit(f"Unknown SWE-bench Verified sample IDs: {', '.join(sorted(missing))}")
        ordered_ids = list(run.sample_ids or [])
    else:
        ordered_ids = dataset_order
    sample_count = len(ordered_ids)
    batches = chunked(ordered_ids, run.batch_size)

    provenance = {
        "run_id": run_id,
        "config": config.model_dump(mode="json"),
        "hrns_source": hrns_source.label,
        "hrns_install_spec": hrns_source.install_spec,
        "opencode_model": config.model.resolved_opencode_model,
        "sample_count": sample_count,
        "batches": len(batches),
    }
    (output / "run.json").write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")

    agents = {
        "hrns-code-mode-off": hrns_agent(model_slug, WORKSPACE, code_mode=False),
        "hrns-code-mode-on": hrns_agent(model_slug, WORKSPACE, code_mode=True),
        "codex": codex_cli(
            version=config.versions.codex,
            cwd=WORKSPACE,
            web_search="disabled",
        ),
        "opencode": opencode(
            version=config.versions.opencode,
            opencode_model=config.model.resolved_opencode_model,
            cwd=WORKSPACE,
            env={
                "OPENCODE_PERMISSION": json.dumps({"websearch": "deny", "webfetch": "deny"}),
                "OPENCODE_CONFIG_CONTENT": json.dumps(
                    {
                        "websearch": False,
                        "permission": {"websearch": "deny", "webfetch": "deny"},
                    }
                ),
            },
        ),
    }

    model_args: dict[str, object] = {}
    if config.model.provider == "openai":
        model_args = {"responses_api": True, "responses_store": False}

    print(f"hrns source: {hrns_source.label}", flush=True)
    print(f"Model: {config.model.name}", flush=True)
    print(
        f"Samples: {sample_count} across {len(batches)} batch(es) (epochs={run.epochs})",
        flush=True,
    )
    print(
        f"Parallelism: max_tasks={run.max_tasks}, max_samples={run.max_samples}, "
        f"max_sandboxes={run.max_sandboxes}",
        flush=True,
    )
    print(f"Benchmark results: {output}", flush=True)

    logs_by_harness: dict[str, list[EvalLog]] = {name: [] for name in agents}
    for batch_idx, batch_ids in enumerate(batches, start=1):
        batch_dir = output / f"batch-{batch_idx:03d}" if len(batches) > 1 else output
        batch_dir.mkdir(parents=True, exist_ok=True)
        print(
            f"\n--- Batch {batch_idx}/{len(batches)} ({len(batch_ids)} samples) -> {batch_dir} ---",
            flush=True,
        )
        tasks = [
            task_with(copy.copy(task), name=name, solver=agent) for name, agent in agents.items()
        ]
        _success, batch_logs = eval_set(
            tasks,
            log_dir=str(batch_dir),
            model=config.model.name,
            model_base_url=config.model.resolved_endpoint,
            model_args=model_args,
            reasoning_effort=config.model.reasoning_effort,
            reasoning_summary="none",
            sample_id=batch_ids,
            epochs=run.epochs,
            fail_on_error=False,
            time_limit=run.time_limit,
            token_limit=run.token_limit,
            max_samples=run.max_samples,
            max_tasks=run.max_tasks,
            max_sandboxes=run.max_sandboxes,
            max_retries=0,
            retry_attempts=1,
            cache=False,
            display="plain",
        )
        # eval_set returns header-only EvalLog entries; load full logs for summary metrics.
        for name, header_log in zip(agents, batch_logs, strict=True):
            full_log = read_eval_log(header_log.location) if header_log.location else header_log
            logs_by_harness[name].append(full_log)

        write_report(output, logs_by_harness, sample_count * run.epochs)

        if run.cleanup_docker_after_batch and len(batches) > 1:
            batch_images = [image_by_id[sid] for sid in batch_ids if image_by_id.get(sid)]
            print(
                f"Cleaning up {len(batch_images)} batch Docker image(s) and build cache...",
                flush=True,
            )
            cleanup_docker_batch(batch_images)

    if any(
        log.status != "success" or any(sample.error for sample in log.samples or [])
        for harness_logs in logs_by_harness.values()
        for log in harness_logs
    ):
        raise SystemExit(f"Some evaluations failed. See {output / 'summary.json'}.")


if __name__ == "__main__":
    main()
