# Compare hrns, Codex CLI, and OpenCode with Inspect AI

## Proposed implementation

Keep the benchmark in a self-contained `benchmark/` directory in this repo. Configure the run and its environment in a gitignored TOML file. Record the layout in `ARCHITECTURE.md`.

| Path | Responsibility |
| --- | --- |
| `benchmark/hrns_agent.py` | Inspect agent for hrns. Start the sandbox bridge, write a fresh hrns provider config and session-store path inside the sandbox, then invoke `hrns run --json` with a fresh `hrns agent` child over stdio. Return Inspect's bridge state and surface CLI errors. |
| `benchmark/benchmark.py` | Select the same SWE-bench Verified task IDs for each run. Use the hrns adapter and the upstream Inspect SWE adapters for Codex CLI and OpenCode. Configure the shared model, budgets, and scorer and record the per-agent results. |
| `benchmark/requirements.txt` | Specify the evaluation dependencies independently of the hrns distribution. |

## Benchmark controls

- Run unmodified harness releases. Resolve the latest hrns release from PyPI at the start of each run and use the configured Codex and OpenCode versions. Preserve native prompts, tools, and context management. Use a fresh session and isolated configuration for each sample.
- Match the effective model endpoint, model version, reasoning effort, task IDs and prompts, starting checkouts, sandbox resources, network policy, and per-sample budgets. Keep optional web access and external tools out of the comparison using existing configuration.
- Stage the pinned CLIs outside the task checkout. Use identical SWE-bench base images and setup for the three runs on each task. Keep hrns's Python environment independent of the repository under evaluation.
- Use one shared SWE-bench scorer. Report pass rate, cost, wall-clock time, timeouts, and infrastructure errors. Record the sample IDs, image references, and harness and dependency versions with the results.

## Verification order

1. Run one hrns sample through the bridge in a sandbox. Verify that Inspect sees both the initial request and a follow-up carrying a native tool result, and that the CLI failure path is distinguishable from a scored result.
2. Run the same SWE-bench Verified sample with all three harnesses. Check the actual model and generation settings in the Inspect logs, plus the task input, sandbox configuration, and scorer. Settle any mismatch before interpreting the scores.
3. Use a fixed set of sample IDs for the comparison and retain raw Inspect logs alongside the summary. Agree on the model, reasoning effort, sample set, and budget before starting the wider run.

See [the task checklist](todo.md) for milestones and acceptance criteria.
