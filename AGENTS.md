# AGENTS.md

## Guidelines

!Very important!
Whenever doing any work and there is a decision to be made, ASK THE USER! In particular when you are deciding
on user experience, changes in the runtime, acp extensions.

Do not make a new branch unless explicitly requested.

## Rust

Always load and apply the `$rust-best-practices` skill when writing or editing Rust code.

## Typing

To the best of the ability:

- typing.Any should be avoided
- typing.cast() should be avoided
- $ type:ignore or similar comments should be avoided

## Backwards Compatibility

!Important! No Backwards Compatibility needs to be supported unless explicitly requested.

## Test

Do not write any tests unless explicitly asked to do so.

## Documentation

These documentations should be consulted if relevant:

- https://pydantic.dev/docs/llms.txt
- https://textual.textualize.io/
- https://pydantic.dev/docs/ai/hrns/acp/
- https://github.com/pydantic/pydantic-ai/blob/main/docs/hrns/acp.md
- https://github.com/vstorm-co/pydantic-deepagents
- https://github.com/anomalyco/opencode
- https://github.com/openai/codex

## Architecture

Store architecture and decision in `ARCHITECTURE.md`.

## Release maintenance

Follow the checklist in [MAINTENANCE.md](MAINTENANCE.md)
before each release and when upgrading Pydantic AI or its provider SDKs.
