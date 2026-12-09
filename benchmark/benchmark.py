import json
import os
import re
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from urllib.request import urlopen

import yaml
from config import DIRECTORY, Versions, load_config
from hrns_agent import hrns_agent
from inspect_ai import eval
from inspect_ai.dataset import Sample
from inspect_ai.log import EvalLog
from inspect_ai.util import SandboxEnvironmentSpec
from inspect_evals.swe_bench import swe_bench
from inspect_swe import codex_cli, opencode
from report import write_report

WORKSPACE = "/testbed"
GIT_SHA_RE = re.compile(r"^[0-9a-fA-F]{7,40}$")


@dataclass(frozen=True)
class HrnsSource:
    label: str
    install_spec: str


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
    if target == "latest":
        version = latest_hrns_version()
        return HrnsSource(label=f"pypi:hrns=={version}", install_spec=f"hrns=={version}")
    if GIT_SHA_RE.fullmatch(target):
        repo = str(versions.hrns_repo).rstrip("/")
        # Install hrns-slim directly from the subdirectory at that commit; the root
        # package is a meta-package that pins hrns-slim==<git-derived-version>.
        spec = f"hrns-slim[headless,server] @ git+{repo}@{target}#subdirectory=hrns_slim"
        return HrnsSource(label=f"git:{repo}@{target}", install_spec=spec)
    return HrnsSource(label=f"pypi:hrns=={target}", install_spec=f"hrns=={target}")


def sandbox_config(
    run_dir: Path, sample_ids: set[str], hrns_install_spec: str, run_id: str
) -> Callable[[str, Sample], SandboxEnvironmentSpec]:
    def configure_sandbox(sandbox_type: str, sample: Sample) -> SandboxEnvironmentSpec:
        sample_id = str(sample.id)
        if sample_id not in sample_ids:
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
                        "context": str(DIRECTORY),
                        "dockerfile": "Dockerfile",
                        "args": {
                            "SWE_IMAGE": image,
                            "HRNS_INSTALL_SPEC": hrns_install_spec,
                            "BENCHMARK_BUILD_ID": run_id,
                        },
                    },
                }
            }
        }
        path = run_dir / f"{sample_id}.yaml"
        path.write_text(yaml.safe_dump(compose), encoding="utf-8")
        return SandboxEnvironmentSpec(type=sandbox_type, config=str(path))

    return configure_sandbox


def main() -> None:
    config = load_config()
    os.environ.update(config.env)
    hrns_source = resolve_hrns_source(config.versions)
    model_slug = config.model.slug
    run = config.run
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    output = DIRECTORY / "benchmark-results" / run_id
    sandboxes = output / "sandboxes"
    sandboxes.mkdir(parents=True)
    task = swe_bench(
        sandbox_config=sandbox_config(
            sandboxes, set(run.sample_ids), hrns_source.install_spec, run_id
        )
    )
    missing = set(run.sample_ids) - {str(sample.id) for sample in task.dataset}
    if missing:
        raise SystemExit(f"Unknown SWE-bench Verified sample IDs: {', '.join(sorted(missing))}")

    provenance = {
        "config": config.model_dump(mode="json"),
        "hrns_source": hrns_source.label,
        "hrns_install_spec": hrns_source.install_spec,
        "opencode_model": config.model.resolved_opencode_model,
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
            env={"OPENCODE_PERMISSION": json.dumps({"websearch": "deny", "webfetch": "deny"})},
        ),
    }

    model_args: dict[str, object] = {}
    if config.model.provider == "openai":
        model_args = {"responses_api": True, "responses_store": False}

    logs: dict[str, EvalLog] = {}
    print(f"hrns source: {hrns_source.label}", flush=True)
    print(f"Model: {config.model.name}", flush=True)
    print(f"Benchmark results: {output}", flush=True)
    for name, agent in agents.items():
        (log,) = eval(
            task,
            solver=agent,
            model=config.model.name,
            model_base_url=config.model.resolved_endpoint,
            model_args=model_args,
            reasoning_effort=config.model.reasoning_effort,
            reasoning_summary="none",
            sample_id=run.sample_ids,
            epochs=run.epochs,
            fail_on_error=False,
            time_limit=run.time_limit,
            token_limit=run.token_limit,
            max_samples=run.max_samples,
            max_retries=0,
            cache=False,
            display="plain",
            log_dir=str(output / name),
        )
        logs[name] = log
        write_report(output, logs, len(run.sample_ids) * run.epochs)

    if any(
        log.status != "success" or any(sample.error for sample in log.samples or [])
        for log in logs.values()
    ):
        raise SystemExit(f"Some evaluations failed. See {output / 'summary.json'}.")


if __name__ == "__main__":
    main()
