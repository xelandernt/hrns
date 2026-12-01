---
description: "Embed @xelandernt/hrns-tui in web apps, serve the standalone Ratzilla browser bundle, and choose the right hrns-slim installation extra."
---

# Browser terminal & release artifacts

Each GitHub release publishes the Python packages, native Ratatui wheels, standalone Ratzilla
browser bundle, and mountable npm package at matching versions.

## Artifacts & install extras

| Artifact | Contents |
| --- | --- |
| `hrns` | PyPI wrapper for `hrns-slim[client,headless,server]` |
| `hrns-slim` | Shared CLI, headless runner, Python server, and configuration |
| `hrns-tui` | Native Ratatui executable wheel (Linux x64 glibc, macOS arm64/x64, Windows x64) |
| `@xelandernt/hrns-tui` | Mountable Ratzilla browser terminal on npm |
| `hrns-web.zip` | Standalone Ratzilla static site attached to the GitHub release |

| Install command | What it installs |
| --- | --- |
| `pip install 'hrns>0.0.28'` | Native TUI, headless runner, and Python server |
| `pip install 'hrns[ag-ui]>0.0.28'` | Full install plus AG-UI observation |
| `pip install 'hrns-slim[client]>0.0.28'` | Native TUI and shared CLI |
| `pip install 'hrns-slim[headless]>0.0.28'` | Python `hrns run` runner and `hrns.client` |
| `pip install 'hrns-slim[server]'` | Python server (`AcpServer`, `build_agent`, FastAPI/stdio) |
| `pip install 'hrns-slim[server,ag-ui]'` | Python server plus `HrnsServer` AG-UI mounts |

The version floor (`>0.0.28`) excludes historical releases that shipped the legacy Python terminal.

## Embed the browser terminal (`@xelandernt/hrns-tui`)

Install `@xelandernt/hrns-tui` with npm. See the
[npm package README](https://github.com/xelandernt/hrns/tree/main/rust/npm#react) for mount API,
cleanup, and Vite configuration. Embedded terminals use the same ACP WebSocket endpoint and
server authentication as the standalone bundle.

To build the npm package from a checkout (requires Node.js, Rust `wasm32-unknown-unknown`, and
the `wasm-bindgen` version in `rust/Cargo.lock`):

```sh
cd rust/npm
npm ci
npm run build
npm pack
```

## Serve the standalone browser bundle (`hrns-web.zip`)

Unpack `hrns-web.zip` (or build locally from `rust/` with `npm ci --prefix npm && trunk build --locked --release`)
and serve `dist/` over HTTPS on the **same origin** as your authenticated ACP mount.

The app defaults to `/acp/agent` and accepts connection and presentation query parameters:

| Query parameter | Meaning |
| --- | --- |
| `endpoint` | Absolute `wss://` ACP URL (`ws://` allowed on loopback only; no embedded credentials) |
| `cwd` | Absolute remote workspace path (optional when `session` is set and the server supports `session/list`) |
| `session` | Saved session ID to load |
| `theme` | `dark` or `light` |
| `permission` | `ask`, `reads`, or `all` |

!!! note "Browser security boundary"
    The browser build advertises **form elicitation only** — it never advertises client filesystem,
    terminal, or MCP capabilities and never launches a local agent. For cookie authentication and
    `Origin` header validation, see [Serve the browser client with ACP authentication](../runtime/auth-and-stores.md#serve-the-browser-client-with-acp-authentication).

## Release & local build verification

Reproduce version-matched Python artifacts locally:

```sh
python scripts/release_native_dependency.py
UV_DYNAMIC_VERSIONING_BYPASS=0.1.0 just build
python scripts/release_native_dependency.py --verify dist
python scripts/release_native_dependency.py --revert
```

Always run `--revert` before `uv sync` / `uv run`. To verify artifacts in a fresh virtual
environment:

```sh
uvx twine check dist/*
python scripts/release_native_dependency.py --verify dist
python -m venv /tmp/hrns-check
/tmp/hrns-check/bin/pip install --find-links dist 'hrns>0.0.28'
/tmp/hrns-check/bin/hrns-tui --version
/tmp/hrns-check/bin/hrns --version
```
