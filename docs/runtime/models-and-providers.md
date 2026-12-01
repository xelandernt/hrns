---
description: "Configure model switching, reasoning effort session options, and client-managed provider routing with ModelResolver and ProviderModelResolver."
---

# Models, settings & providers

ACP exposes model switching and per-request knobs (such as reasoning effort) as **session config
options**, and optional gateway rerouting via `providers/list`, `providers/set`, and
`providers/disable`. In `hrns.server`, a single [`ModelResolver`][hrns.server.models.ModelResolver]
owns all of that for an [`AcpServer`][hrns.server.acp.host.AcpServer] registration.

```mermaid
flowchart LR
    client["ACP Client"] -->|"session/set_config_option<br/>providers/set"| adapter["ACP Adapter"]
    adapter -->|"resolve() per turn"| resolver["ModelResolver"]
    adapter -->|"resolve_settings() per LLM call"| resolver
    resolver -->|"ResolvedModel + ModelSettings delta"| run["Pydantic AI Agent Run"]
```

## Choosing a resolver base

| Type | Kind | You implement | It provides |
| --- | --- | --- | --- |
| [`ProviderModelResolver`][hrns.server.models.ProviderModelResolver] | `ABC` | `list_models`, `build_model` (plus optional `list_options`, `resolve_settings`) | `resolve`, default empty options, and `providers/*` backed by [`InMemoryProviderRegistry`][hrns.server.providers.InMemoryProviderRegistry] |
| [`ModelResolver`][hrns.server.models.ModelResolver] | `Protocol` | All seven methods | Full custom routing control |
| [`InMemoryProviderRegistry`][hrns.server.providers.InMemoryProviderRegistry] | Class | — | In-memory provider routing state, validation, `current_config` |
| [`ProviderRegistry`][hrns.server.providers.ProviderRegistry] | `Protocol` | — | Storage contract for custom provider registries |

!!! note "One resolver per registered agent"
    Each `server.add_agent(...)` call requires its own distinct `ModelResolver` instance; reusing
    the same instance across two registrations raises `ValueError`.

## Complete example: custom `ProviderModelResolver` with reasoning effort

```python {title="gateway_resolver.py"}
import os
from collections.abc import Mapping, Sequence

from pydantic_ai.models.openai import OpenAIChatModel
from pydantic_ai.providers.openai import OpenAIProvider
from pydantic_ai.settings import ModelSettings

from hrns.server import AcpServer, build_agent
from hrns.server.models import (
    ModelChoice,
    ModelSetupError,
    ProviderModelResolver,
    ResolvedModel,
    SettingChoice,
    SettingOption,
)
from hrns.server.providers import (
    ProviderConfig,
    ProviderDescriptor,
    ProviderRoute,
)
from hrns.server.reasoning import native_efforts

_DEFAULT_URL = "https://api.openai.com/v1"


class GatewayResolver(ProviderModelResolver):
    """Advertise two models with effort controls and optional client gateway rerouting."""

    def __init__(self) -> None:
        super().__init__(
            [
                ProviderDescriptor(
                    provider_id="openai",
                    supported=("openai",),
                    required=True,  # (1)!
                    current=ProviderRoute(api_type="openai", base_url=_DEFAULT_URL),
                )
            ]
        )

    def list_models(self) -> Sequence[ModelChoice]:
        return [  # (2)!
            ModelChoice(model_id="openai:gpt-5.4-mini", provider_id="openai", name="GPT-5.4 Mini"),
            ModelChoice(model_id="openai:gpt-5.4", provider_id="openai", name="GPT-5.4"),
        ]

    def _effort_map(self, model_id: str) -> dict[str, ModelSettings]:
        bare_name = model_id.split(":", 1)[-1]
        return native_efforts("openai", bare_name, _DEFAULT_URL, {}, {})

    def list_options(self, model_id: str) -> Sequence[SettingOption]:
        efforts = self._effort_map(model_id)
        if not efforts:
            return ()
        choices = [SettingChoice(value="default", name="Default", is_default=True)]  # (3)!
        for level in efforts:
            choices.append(SettingChoice(value=level, name=level.title()))
        return [
            SettingOption(
                id="effort",
                name="Reasoning Effort",
                category="thought_level",
                choices=choices,
            )
        ]

    def resolve_settings(
        self, model_id: str, setting_selections: Mapping[str, str]
    ) -> ModelSettings:
        choice = setting_selections.get("effort")
        if choice in (None, "default"):
            return ModelSettings()
        efforts = self._effort_map(model_id)
        if choice not in efforts:
            raise ValueError(f"Unsupported effort {choice!r} for {model_id}")
        return efforts[choice]  # (4)!

    def build_model(self, model_id: str, config: ProviderConfig | None) -> ResolvedModel:
        bare_name = model_id.split(":", 1)[-1]
        if config is not None:  # (5)!
            provider = OpenAIProvider(base_url=config.route.base_url, api_key="gateway")
            settings = (
                ModelSettings(extra_headers=dict(config.headers)) if config.headers else None
            )
            return ResolvedModel(
                model=OpenAIChatModel(bare_name, provider=provider), settings=settings
            )

        api_key = os.environ.get("OPENAI_API_KEY")
        if not api_key:
            raise ModelSetupError("Set OPENAI_API_KEY on the server or configure a gateway route.")
        provider = OpenAIProvider(base_url=_DEFAULT_URL, api_key=api_key)
        return ResolvedModel(model=OpenAIChatModel(bare_name, provider=provider))


server = AcpServer[None]()
server.add_agent(
    "coder",
    factory=lambda session: build_agent("openai:gpt-5.4-mini", cwd=session.cwd),
    model_resolver=GatewayResolver(),
)
```

1. Marking a provider `required=True` prevents `providers/disable` from turning it off.
2. The first [`ModelChoice`][hrns.server.models.ModelChoice] is each new session's default model; `provider_id` groups choices in ACP clients.
3. Exactly one [`SettingChoice`][hrns.server.models.SettingChoice] per [`SettingOption`][hrns.server.models.SettingOption] must set `is_default=True`.
4. `resolve_settings` runs synchronously before every model request in the tool loop, returning a delta merged via [`merge_settings`][hrns.server.models.merge_settings].
5. `config` is populated when a client rerouted this provider with `providers/set`; `config.headers` is never echoed back by `providers/list`.

## Using the built-in config-backed `RuntimeModelResolver`

Reuse the exact same `config.toml` providers, Copilot context windows, and verified reasoning
efforts as `hrns agent` inside your own FastAPI server:

```python {title="config_backed_resolver.py"}
from contextlib import asynccontextmanager

from fastapi import FastAPI

from hrns.server import HrnsServer, build_agent
from hrns.server.model_resolver import RuntimeModelResolver
from hrns.shared.config import HrnsConfig

config = HrnsConfig()
resolver = RuntimeModelResolver(config)

server = HrnsServer[None]()
server.add_agent(
    "coder",
    factory=lambda session: build_agent(cwd=session.cwd, _allow_unconfigured=True),
    model_resolver=resolver,
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    await resolver.load_copilot_catalogs()  # (1)!
    async with server:
        yield


app = FastAPI(lifespan=lifespan)
server.mount_acp(app)
```

1. Optional startup step when using GitHub Copilot entries so authenticated model catalogs are available immediately.

## Contract rules

- **`list_options` is the contract.** Clients may only pick advertised values; anything else
  returns `invalid_params`. When `providers/set` or `providers/disable` changes available options,
  live sessions automatically receive `config_option_update`.
- **Never expose secrets in options.** Keep credentials in `ProviderConfig.headers` or server-side
  environment variables — option payloads are public to every connected client.
- **Client-safe errors.** Raise `ValueError`, [`ProviderDisabled`][hrns.server.providers.ProviderDisabled],
  or [`ModelSetupError`][hrns.server.models.ModelSetupError] for client-correctable problems so
  the ACP adapter surfaces clean errors instead of `internal_error`.

## Reasoning effort helpers

- [`native_efforts`][hrns.server.reasoning.native_efforts] — returns verified effort level →
  `ModelSettings` mappings for first-party OpenAI, Anthropic, Bedrock Claude, Google, DeepSeek,
  and Codex routes.
- [`openai_efforts`][hrns.server.reasoning.openai_efforts] — translates OpenAI effort strings
  (`minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `none`) directly into
  `OpenAIChatModelSettings`.

See the [Models & providers API reference](../reference/models.md) for full signatures.
