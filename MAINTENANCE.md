# Release maintenance

## Reasoning effort

Review the reasoning-effort rules before each release and when upgrading Pydantic AI
or its provider SDKs. Update the code when a provider changes its supported levels,
model IDs, catalog format, or request format.

| Code | What to review |
| --- | --- |
| [Native provider rules](hrns_slim/hrns/server/reasoning.py) | Check the OpenAI, Codex, and Gemini model tables, the DeepSeek levels, and the Claude rules for Anthropic and Bedrock. Check model aliases, endpoint differences, and whether the route can actually disable thinking. |
| [Copilot catalog handling](hrns_slim/hrns/server/runtime.py) | Copilot supplies its own levels in `capabilities.supports.reasoning_effort`. Update the parser if the catalog changes. Both context tiers use the same model entry. |
| [Shared effort values](hrns_slim/hrns/shared/config/settings.py) | Update `EffortLevel` and the [configuration reference](docs/tui/configuration.md#thinking) if Harness adds an effort value. `THINKING_LEVELS` derives from `EffortLevel`. |

Use the provider's documented levels for the exact model and endpoint. Check how the
Pydantic AI version in `uv.lock` serializes each provider setting. Its unified
`thinking` setting can map multiple choices to the same value. A route whose levels
cannot be verified uses the provider default.

- [OpenAI model reference](https://developers.openai.com/api/docs/models) and [Codex model catalog](https://github.com/openai/codex/blob/main/codex-rs/models-manager/models.json)
- [Gemini thinking levels](https://aistudio.google.com/docs/thinking#understanding-thinking-levels) and [DeepSeek thinking mode](https://api-docs.deepseek.com/guides/thinking_mode/)
- [Anthropic effort](https://platform.claude.com/docs/en/build-with-claude/effort) and [Bedrock adaptive thinking](https://docs.aws.amazon.com/bedrock/latest/userguide/claude-messages-adaptive-thinking.html)
- [Pydantic AI thinking](https://pydantic.dev/docs/ai/capabilities/thinking/) and [GitHub Copilot in Pydantic AI](https://pydantic.dev/docs/ai/models/github-copilot/#thinking)

Run `just lint` and `just build`. For changed routes, check that an advertised effort
reaches the provider with the intended value and that an unsupported effort from ACP
or `[model_settings].thinking` fails before inference. Check that the TUI skips an
unsupported saved preference. If catalog or routing behavior changes, check that a
mounted ACP client receives the updated choices after a route change. Record which
checks used a live provider and which used captured requests or mock metadata.

## MCP protocol compatibility

Review the native [MCP compatibility adapter](rust/src/mcp.rs) before each
release and when upgrading the Rust or Python MCP, FastMCP, or ACP SDKs.

- Check whether the current Playwright MCP release still needs the
  `initialize` handshake. Keep the fallback for supported upstream servers
  that still use it.
- Verify a handshake-era server and a `2026-07-28` server from the native
  client. Check the negotiated revision in `/mcp`, then use the ACP agent
  connection to discover the server, list tools, and call a tool. Record the
  package versions and which checks used a real server.
- Check that the ACP-facing discovery reports only capabilities the adapter
  serves. Verify that translated results satisfy the current MCP schema and
  preserve pagination, tool errors, and structured content. Review the
  startup timeout and OAuth challenge handling when SDK negotiation changes.
- Keep outer binding errors on the shared ACP codes (`-32002` unknown/disposed
  `serverId`, `-32004` active-request capacity, `-32603` backend failure) in
  both the Rust provider and the Python provider/caller, rather than the removed
  SDK-local `-3300x` constants.

See [MCP protocol versions](https://ts.sdk.modelcontextprotocol.io/v2/protocol-versions)
and the [MCP-over-ACP draft](https://agentclientprotocol.com/rfds/mcp-over-acp).

## Documentation & public Python API

Review the documentation whenever the public Python API (`hrns.server`, `hrns.client`,
`hrns.shared.config`), CLI flags, TUI slash commands, or `config.toml` schema change, and
before every release.

### Structure & conventions

- **Two primary tracks + API Reference:** Keep `README.md`, `docs/index.md`, and
  `zensical.toml` organized around the two audiences — **TUI & Client** (`docs/tui/`) and
  **Python Runtime** (`docs/runtime/`) — plus the generated **API Reference**
  (`docs/reference/`).
- **Hub pages (`index.md`, `docs/tui/index.md`, `docs/runtime/index.md`):** Keep the
  top-of-page audience disambiguation links, capability/availability matrices, and
  `grid cards` in sync when adding or removing pages.
- **Step-by-step & example-first guides:** Every public Python symbol must have both a
  copy-pasteable example in `docs/runtime/` or `docs/tui/headless.md` (with `{title="..."}`
  filenames, `# (1)!` annotations, `#>` expected output comments, or paired JSON payloads
  where helpful) and an entry in `docs/reference/` via `mkdocstrings`.
- **Cross-links via `autorefs`:** Prefer `[`Symbol`][hrns.module.Symbol]` over hardcoded
  relative paths to API reference sections so renamed or moved symbols fail loudly.
- **`README.md` discipline:** Follow `readme-authoring` — concise setup, copyable commands,
  both tracks represented, and links out to `docs/` instead of duplicating long references.
- **Keep `zensical.toml` in sync:** Whenever adding, renaming, or removing a doc page,
  update both `nav` and `[project.plugins.llmstxt.sections]` in `zensical.toml`.
- **Docstrings for `mkdocstrings`:** Use Google-style docstrings (`Args:` sections, concise
  summary line) on public classes, functions, and methods in `hrns_slim/hrns/` so generated
  API reference pages stay readable without leaking private/internal modules.

### Verification checklist

Run before releasing or merging documentation / public API changes:

1. `just docs-build` (`uv run --group docs zensical build --clean`) — must finish with
   `No issues found` (no broken anchors or missing pages).
2. Confirm zero unresolved `autorefs` links (`][hrns.`) appear in `site/**/*.html` and that
   `site/llms.txt` and `site/llms-full.txt` are generated.
3. Confirm every `python` code block in `README.md` and `docs/**/*.md` parses cleanly and
   every `from hrns... import ...` resolves against `hrns_slim/hrns/`, and every `json`
   code block parses as valid JSON.
4. Confirm all relative links in `README.md` point to existing files.
5. Run `just lint` if any Python docstrings in `hrns_slim/` were edited.

## ACP workspace paths

When upgrading Pydantic AI's workspace API, verify `session/new`, a live reconnect and
`session/load` after a restart, and `session/fork` with a sandbox-only path such as
`/workspace/<task-id>`. Do not create a matching directory on the hrns host. Verify
that a different `cwd` is rejected before restoring a cold session and that a
path rejected by the validator does not create a session.

A registration with a sandbox-only path supplies a side-effect-free `cwd_validator`
and a `session_config` that returns a custom workspace backend or ref. The validator
checks the untrusted path in the sandbox namespace and may run before store authorization.
The agent factory and `session_config` must run only after authorization succeeds.
hrns preserves the accepted sandbox path verbatim for reconnects. Without a custom
validator, verify that the host directory, symlink, and `workspace_root` checks still
apply and that both setup hooks receive the resolved host path. If upstream changes
its `local` or `windows` provider IDs, update
[ACP session hosting](hrns_slim/hrns/server/acp/host.py).

## Structured subagent output adapter

When upgrading `pydantic-ai-harness`, check whether `SubAgents` can accept a per-call
child output type or schema through a public API and return the validated object to
the caller. Harness `0.82.0` still uses the child agent's configured output type and
converts successful results to strings. HRNS bridges both behaviors in the
[structured subagent output adapter](hrns_slim/hrns/server/capabilities/subagent_output.py),
which overrides private Harness toolset hooks.

Remove the private-hook adapter once the supported Harness version can enforce the
per-call schema and preserve the result as structured data. Verify that direct
delegation and Code Mode both receive a validated dictionary, calls without a schema
still return text, and exhausted output retries surface as tool failures that the
script can catch. Check that the schema survives child-scoped approval and that
ACP v1 and v2 still emit the object in the parent tool's `rawOutput` and readable
JSON in the child transcript. Preserve the structured result through HRNS's tool
output limits when switching to the upstream API.

## Background shell jobs

When upgrading `pydantic-ai-harness`, check `acp/runtime_shells.py`, which imports the private
`shell._jobs.Job` (to read output and stop a job) and `shell._toolset.NO_JOB_NOTIFICATION_HINT` (to
replace a sentence of the `shell` tool's description). Use public APIs once Harness has them.
`tests/acp/test_v1_background_shells.py` covers the behavior.

## Compaction event delivery

When upgrading Pydantic AI or `pydantic-ai-harness`, check that compaction is still
reported while it runs. [`Compaction`](hrns_slim/hrns/server/capabilities/compaction.py)
depends on three upstream behaviors:

- Events emitted during the `compact_history` hook stay in the run's event stream until
  the hook returns. The compaction events are declared with `dispatch="immediate"` and
  delivered through `on_event` listeners to get around that. If upstream starts
  delivering hook events live, the listeners and the stream skip in
  [`SessionRuntime`](hrns_slim/hrns/server/acp/runtime.py) can be removed.
- An immediately dispatched event still reaches its position in the run's event stream
  afterwards. The runtime skips it there; if upstream stops yielding it, the skip is
  dead code, and if the skip is removed while upstream still yields it, automatic
  compaction reports every status twice.
- `SummarizingCompaction` runs `summarization_capabilities` hooks on the summary agent,
  and only starts that agent once it has found something to summarize. `CompactionStarted`
  is emitted from its `before_run` hook, which is what keeps a `/compact` with nothing to
  compact from showing a banner.

`test_compaction_is_reported_before_its_summary_is_written` and
`test_automatic_compaction_reports_each_status_once` in
[`tests/acp/test_v1_updates.py`](tests/acp/test_v1_updates.py) fail when immediate
dispatch or the summary agent's hook stops announcing compaction early, or when statuses
are duplicated. They keep passing if upstream starts delivering hook events live, so
check that case by hand. Run them after the upgrade, then confirm in the TUI that
`/compact` shows its banner before the summary arrives.

## Upstream Windows bugs to track

Check these upstream issues in [`pydantic/pydantic-ai`](https://github.com/pydantic/pydantic-ai)
when upgrading `pydantic-ai-slim` and `pydantic-ai-harness` (still unfixed on `main` /
`2.82.0` / `0.82.0`). Once fixed upstream, remove the temporary workarounds in
[host workspace helpers](hrns_slim/hrns/server/_workspace.py):

- **`WindowsWorkspaceBackend` EDR throttling & `_SPAWN_GRACE` timeout leak**:
  - `pydantic_ai_harness/shell/_persistent.py` (`output.emit()`) and `_jobs.py` (`job.read()`)
    spawn a new `pwsh.exe` subprocess every ~1s while polling a foreground shell command, and
    `pydantic_ai/workspaces/windows.py` (`_write_script`) writes a fresh `%TEMP%\pydantic-ai-*\script.ps1`
    with a protected DACL on every `shell=True` call.
  - On Windows hosts with endpoint protection (e.g. Trend Micro / Rapid7 / Defender), rapid
    `.ps1` drops trigger ~5s `CreateFileW` stalls after ~35–40 iterations.
  - `pydantic_ai/workspaces/_host.py` uses `_SPAWN_GRACE = 5.0` and re-raises a raw
    `TimeoutError` when `timeout` (`CONTROL_TIMEOUT = 30s`) has not elapsed, aborting the ACP
    turn (`-32603` / `Internal error`) and hitting the same stall during cleanup (`job.kill()`).
  - **Local workaround to remove once fixed upstream:** `_HrnsWindowsWorkspaceBackend` /
    `_HrnsWindowsWorkspace` in `hrns_slim/hrns/server/_workspace.py` intercepts
    `_powershell.read_script(...)` polls in `_run()` and reads the requested slice of the local
    log file directly in Python (skipping `.ps1` creation and `pwsh.exe` spawns).
- **`WorkspaceOverflowStore._confine` fails on Windows paths**:
  - `pydantic_ai_harness/tool_output_limits/_store.py` (`_confine`) compares
    `workspace.realpath(path)` (Windows backslashes) against
    `posixpath.join(real_working_dir, METADATA_DIR, SPILL_DIR) + '/'` (mixed separators),
    causing every large `read_file` spill on Windows to fail with `PermissionError` and fall
    back to truncation.
  - **Local workaround to remove once fixed upstream:** `host_overflow_store()` in
    `hrns_slim/hrns/server/_workspace.py` uses `LocalFileOverflowStore` rooted at
    `<working_dir>/.pydantic-ai-harness/tool-output` on `win32`.

## Detached shell supervisor environment

When upgrading `pydantic-ai-harness`, check for a supported way to set the environment
of the requested command separately from the detached shell launcher and supervisor.
In `0.74.0`, they share the workspace command environment. On macOS, exporting
`SHELLOPTS=noexec` reproduced `Shell supervisor exited with 0` before the command ran.
An explicit `[workspace] inherit_env` allowlist that omits `SHELLOPTS` avoids the failure.

Keep detached jobs and full inheritance by default until the harness offers that hook.
Once available, keep the supervisor on the platform startup environment and apply the
configured inheritance policy only to the requested command. Verify that detached job
handles, logs, and exit status still work, and that proxy and CA variables still reach
commands under both full and allowlisted inheritance.


