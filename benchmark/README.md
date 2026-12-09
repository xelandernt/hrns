# Harness benchmark

Run hrns (both `code_mode = false` and `code_mode = true`), Codex CLI, and OpenCode on the same SWE-bench Verified instances with Inspect AI. The benchmark uses the agents' native prompts, tools, and context management.

## Run

Start Docker with the Compose plugin, and install `just` and `uv`. From the repository root:

```sh
cp benchmark/config.example.toml benchmark/config.toml
```

Edit `benchmark/config.toml` with the model, endpoint, optional reasoning effort, optional `sample_ids` (omit to run all 500 SWE-bench Verified instances), optional `run_name` (re-running with the same `run_name` resumes completed batches/samples via `inspect_ai.eval_set`), optional `batch_size` / `cleanup_docker_after_batch` (reclaims SWE-bench Docker images and build cache between batches), agent versions, budgets (`time_limit`, `token_limit`, optional `message_limit`), and parallelism (`max_tasks`, `max_samples`, `max_sandboxes`). Setting `max_tasks = 4` runs all four harnesses concurrently within a shared `max_sandboxes` Docker container pool. Put `DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, or any other settings the Inspect process needs under `[env]` as strings. Git ignores `config.toml`, and the benchmark omits `[env]` from `run.json`.

- **Providers**: Supports Inspect model names such as `deepseek/deepseek-flash`, `deepseek/deepseek-reasoner`, `deepseek/deepseek-chat`, or `openai/gpt-5.2`. For `openai/*`, Inspect uses the OpenAI Responses API (`responses_api=True`, `responses_store=False`); for `deepseek/*`, Inspect uses DeepSeek's Chat Completions API while bridging each agent's local protocol transparently.
- **Agent versions**:
  - `versions.hrns`: `"latest"` (latest PyPI release), `"local"` (builds directly from the local `hrns_slim/` working tree), a specific PyPI version like `"0.0.41"`, or a 7–40 character GitHub commit SHA (installed from source via `versions.hrns_repo`, defaulting to `https://github.com/xelandernt/hrns.git`). Every run benchmarks both `hrns-code-mode-off` (`code_mode = false`) and `hrns-code-mode-on` (`code_mode = true`) with everything else default.
  - `versions.codex`: a specific semver (e.g. `"0.137.0"`), `"latest"`, or `"auto"`.
  - `versions.opencode`: a specific semver (e.g. `"1.14.42"`), `"latest"`, `"stable"`, or `"auto"`.

```sh
just benchmark
```

Each run installs the configured `hrns` release or commit into a fresh Python environment in the image build. Inspect runs fresh Linux AMD64 containers without internet access. Inspect SWE stages the configured Codex and OpenCode releases from the host. The model endpoint and credentials are available to Inspect on the host. The first run downloads the dataset, Docker images, and agent binaries.

The runner disables provider-generated reasoning summaries for all three agents. This also skips Inspect's account capability probe, which would otherwise make a separate model request outside the sample logs.

## Results and metrics

Each run writes raw Inspect `.eval` files, `summary.json`, and non-secret settings with the resolved hrns source in `benchmark/benchmark-results/<run>/`.

| Metric | What Inspect records |
| --- | --- |
| Correctness | SWE-bench scores each gradeable sample as resolved or unresolved. Inspect exports the individual scores, mean, standard deviation, and scored sample counts. Read the scored count alongside the expected count and error/limit counts. |
| Tokens and cost | Per-model usage at sample and evaluation level includes uncached input, output, total, cache reads and writes, and reasoning tokens when reported. Inspect estimates model cost in USD where pricing data is available. The summary uses `null` for unavailable cost. The estimate excludes Docker and other infrastructure costs. |
| Time | Per-sample wall and working time, per-model-call duration when available, and evaluation start/end timestamps. Working time can exclude waiting for retries, resources, or approval. |
| Model calls | The summary counts logged `ModelEvent` records, including calls beyond the main turn loop. Inspect separately records top-level turns, call errors, HTTP retries, and provider request IDs when available. Model-event count and HTTP request count can differ. |
| Errors and limits | Inspect records sample errors and retries and which limit ended a sample. The summary counts errors and limit stops separately from scores. |
| Tools | Inspect logs tool calls it executes itself as tool events. For these external agents, native tool proposals and returned results appear in the model transcript. Treat those as observations from the agent, since Inspect has no complete independent count of native tool executions. |

See the [Inspect log schema](https://inspect.aisi.org.uk/reference/inspect_ai.log.html), [model usage fields](https://inspect.aisi.org.uk/reference/inspect_ai.model.html#modelusage), and [bridge transcript behavior](https://inspect.aisi.org.uk/agent-bridge.html#transcript).

## SWE-bench Verified results (DeepSeek Flash)

Partial SWE-bench Verified run across the first 79 instances (7 full 10-task batches plus partial Batch 8; 22 Astropy + 57 Django tasks) before stopping the run early.

- **Model**: `deepseek/deepseek-flash` (`reasoning_effort = "high"`)
- **Versions**: `hrns` local (`hrns_slim/`), `codex 0.175.0`, `opencode 2.4.6`
- **Budgets**: `time_limit = 900s`, `token_limit = 5,000,000`, `message_limit = none`
- **Filtering**: Excludes samples that errored (including Batch 8 cancellation errors) or hit `time_limit` / `token_limit`.
- **Wall time note for `hrns`**: Mid-run (during Batch 5), we fixed `hrns` (`hrns/server/_workspace.py`) so its workspace `PATH` includes the Python environment's `bin/` directory where `pydantic-ai-harness[coder]` installs `ripgrep` (`rg`). Previously `hrns` fell back to a slow per-file POSIX shell search while Codex and OpenCode both had `rg`. `hrns` wall times below are averaged strictly over post-update runs (30 clean runs for `hrns-code-mode-off`, 31 for `hrns-code-mode-on`; Batches 6–8 averages are also shown in notes).
- **Cost**: Estimated from logged token usage at DeepSeek Flash off-peak rates (`$0.15/1M` cache miss, `$0.003/1M` cache hit, `$0.60/1M` output; peak rates are 2×).

### Clean completed runs (excluding errors and time/token limit hits)

| Harness | Resolved | Clean Rate | Excluded (err / time / token) | Avg Wall Time *(Median)* | Avg Model Calls | Cost / Task (Off-Peak) | Cost / Resolved (Off-Peak) |
| --- | :---: | :---: | :---: | ---: | ---: | ---: | ---: |
| **opencode (2.4.6)** | 62 / 73 | **84.9%** | 2 / 1 / 2 | 282s *(231s)* | 32.1 | **$0.0154** | **$0.0182** |
| **hrns-code-mode-off** | 57 / 69 | **82.6%** | 0 / 2 / 4 | 314s *(227s)*\* | 34.1 | $0.0172 | $0.0208 |
| **hrns-code-mode-on** | 57 / 69 | **82.6%** | 3 / 3 / 2 | 331s *(247s)*\* | 34.6 | $0.0184 | $0.0223 |
| **codex (0.175.0)** | 62 / 76 | **81.6%** | 2 / 0 / 1 | **245s** *(200s)* | **25.9** | $0.0196 | $0.0241 |

\*Post-update `hrns` wall time only (all clean runs started after the `rg` `PATH` fix landed mid-Batch 5). Before the fix, `hrns` averaged 384s (`code_mode = false`, median 354s) and 448s (`code_mode = true`, median 421s); in fully post-fix Batches 6–8, `hrns-code-mode-off` averaged **289s** (median **223s**) and `hrns-code-mode-on` averaged **325s** (median **247s**), compared to Codex's **222s** (median **200s**) and OpenCode's **264s** (median **240s**) on those same batches.

*(Of the excluded errors: 2 each for `hrns-code-mode-on`, `codex`, and `opencode` were `CancelledError`s from stopping Batch 8 mid-flight; `hrns-code-mode-on` had 1 runtime startup timeout in Batch 5 under local Docker build load.)*

### Paired clean subset (66 tasks where all 4 harnesses completed cleanly)

| Harness | Resolved | Rate | Avg Wall Time *(Post-Update B6–8, n=24)* | Cost / Task (Off-Peak) | Cost / Resolved (Off-Peak) |
| --- | :---: | :---: | ---: | ---: | ---: |
| **opencode (2.4.6)** | 56 / 66 | **84.8%** | 262s *(262s)* | **$0.0137** | **$0.0162** |
| **hrns-code-mode-off** | 54 / 66 | **81.8%** | — *(289s)* | $0.0166 | $0.0203 |
| **hrns-code-mode-on** | 54 / 66 | **81.8%** | — *(300s)* | $0.0174 | $0.0213 |
| **codex (0.175.0)** | 54 / 66 | **81.8%** | 209s *(210s)* | $0.0167 | $0.0205 |

### Key takeaways

- **Accuracy**: All four harnesses performed within ~3 percentage points on clean completed runs (**81.6%–84.9%**), and tied at **81.8%** on the 66-task paired subset (`opencode` slightly ahead at **84.8%**). Both `hrns` modes edged out Codex overall (**82.6%** vs **81.6%**).
- **Speed**: Fixing `hrns` to expose its bundled `rg` binary cut `hrns` median wall time by **~36–41%** (`354s → 227s` with `code_mode = false`, `421s → 247s` with `code_mode = true`), bringing `hrns-code-mode-off` slightly faster than OpenCode's median (`223s` vs `240s` in Batches 6–8) and close behind Codex (`200s`).
- **Cost**: Both `hrns` variants were **cheaper per task and per resolved fix than Codex** (`$0.0172–$0.0184/task` vs `$0.0196/task`), with OpenCode lowest at `$0.0154/task`.
