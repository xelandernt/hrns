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
