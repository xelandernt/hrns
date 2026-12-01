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

