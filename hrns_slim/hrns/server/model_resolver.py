"""Built-in model resolver and provider catalog/editor backed by HrnsConfig."""

from __future__ import annotations

import asyncio
import json
import logging
import os
import tomllib
from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import replace
from functools import lru_cache
from pathlib import Path
from typing import TYPE_CHECKING

import acp
from acp import schema
from acp.interfaces import Client
from pydantic import BaseModel, ConfigDict, TypeAdapter, ValidationError
from pydantic_ai.exceptions import ModelAPIError, UserError
from pydantic_ai.models import infer_model, infer_model_profile, known_model_names
from pydantic_ai.profiles import ModelProfile
from pydantic_ai.providers import infer_provider_class
from pydantic_ai.settings import ModelSettings

from hrns.shared.config import (
    EFFORT_DEFAULT,
    EFFORT_OFF,
    HrnsConfig,
    ProviderEntry,
)
from hrns.shared.config.credentials import delete_secret, forget_stored_secret, stored_secret
from hrns.shared.config.settings import (
    check_provider_name,
    write_config_document,
)

from .acp.store import SessionStoreError
from .catalog import (
    _CATALOG_CACHE_VERSION,
    _CODEX_CATALOG_CLIENT_VERSION,
    _COPILOT_DEFAULT_VERSION,
    _COPILOT_EXTENDED_VERSION,
    _COPILOT_URL,
    _COPILOT_VERSION_HEADER,
    _LIVE_CATALOG_PROVIDERS,
    _CodexCatalog,
    _context_size_label,
    _CopilotCatalog,
    _CopilotModel,
)
from .models import (
    ModelChoice,
    ModelSetupError,
    ProviderModelResolver,
    ResolvedModel,
    SettingChoice,
    SettingOption,
)
from .provider_login import (
    authenticate_provider,
    build_auth_method,
    codex_source,
    login_account,
    login_methods,
    parse_auth_method_id,
)
from .providers import (
    ProviderConfig,
    ProviderDescriptor,
    ProviderDisabled,
    ProviderRoute,
)
from .reasoning import native_efforts, openai_efforts

if TYPE_CHECKING:
    from .local_sessions import LocalSessionStore

logger = logging.getLogger(__name__)

_CACHED_COPILOT_MODELS = TypeAdapter(list[_CopilotModel])
_CACHED_CODEX_MODELS = TypeAdapter(tuple[str, ...])

#: The ACP config option id for the reasoning-effort ladder.
_EFFORT_OPTION_ID = "effort"

#: The ACP config option id and values for Copilot tiered context windows.
_CONTEXT_WINDOW_OPTION_ID = "context_window"
_CONTEXT_WINDOW_DEFAULT = "default"
_CONTEXT_WINDOW_EXTENDED = "extended"

#: Display names and one-line explanations, shared by the ACP option and the client.
_EFFORT_COPY: dict[str, tuple[str, str]] = {
    EFFORT_DEFAULT: ("Default", "Let the provider choose its default reasoning effort."),
    EFFORT_OFF: ("Off", "Disable reasoning when the model allows it."),
    "minimal": ("Minimal", "Fastest responses with the least reasoning."),
    "low": ("Low", "Light reasoning for straightforward work."),
    "medium": ("Medium", "Balanced reasoning for everyday work."),
    "high": ("High", "Deeper reasoning for harder work."),
    "xhigh": ("XHigh", "Extra high reasoning for complex work."),
    "max": ("Max", "Maximum reasoning depth."),
}


@lru_cache(maxsize=256)
def _profile_for(pydantic_id: str) -> ModelProfile | None:
    """The registry profile for a ``provider:model`` id, or ``None`` when it is unknown.

    ``None`` means the id is outside the pinned runtime's catalog, so the deployment's own
    policy decides what it accepts; it does not mean "cannot reason".
    """
    if pydantic_id not in known_model_names():
        return None
    try:
        return infer_model_profile(pydantic_id)
    except (ImportError, ValueError, UserError):
        return None


def _thinking_support(pydantic_id: str) -> str | None:
    """``"supported"``, ``"always"``, or ``None`` for a model the catalog knows."""
    profile = _profile_for(pydantic_id)
    if profile is None:
        return None
    if profile.get("thinking_always_enabled"):
        return "always"
    return "supported" if profile.get("supports_thinking") else None


class _ProviderEdit(BaseModel):
    model_config = ConfigDict(extra="forbid")
    id: str
    create: bool
    api_type: str
    base_url: str
    models: list[str] | None = None
    aws_profile: str | None = None
    aws_region: str | None = None


class _ProviderRemoval(BaseModel):
    model_config = ConfigDict(extra="forbid")
    id: str


class RuntimeModelResolver(ProviderModelResolver):
    """The built-in configuration, exposed as the models and providers ACP can use.

    One provider per configured entry, named after the entry, because ACP model ids read
    ``entry:model``. Each entry supports exactly the Pydantic AI provider it is configured
    for, so a client can move its routing to its own gateway but cannot change which
    protocol the entry speaks. The entry this deployment starts with is ``required``:
    disabling it would leave the default session without a model.
    """

    def __init__(self, settings: HrnsConfig) -> None:
        active = settings.provider if settings.provider in settings.providers else None
        super().__init__(
            [
                ProviderDescriptor(
                    provider_id=name,
                    supported=(entry.provider_id(name),),
                    required=name == active,
                    current=ProviderRoute(
                        api_type=entry.provider_id(name), base_url=entry.base_url
                    ),
                )
                for name, entry in settings.providers.items()
            ]
        )
        self.settings = settings
        self.startup_model: str | None = None
        self.last_provider_models: dict[str, str] = {}
        self._copilot_models: dict[str, dict[str, _CopilotModel]] = {}
        self._codex_models: dict[str, tuple[str, ...]] = {}
        self._catalog_store: LocalSessionStore | None = None
        self._catalog_scope: Path | None = None
        self._catalog_tasks: dict[str, asyncio.Task[str | None]] = {}

    def load_cached_catalogs(self, store: LocalSessionStore, scope: Path) -> None:
        """Restore cached live catalogs from the local store and enable cache persistence."""
        self._catalog_store = store
        self._catalog_scope = scope
        try:
            cached = store.provider_catalogs(scope, version=_CATALOG_CACHE_VERSION)
        except SessionStoreError as exc:
            logger.warning("Could not load cached provider catalogs: %s", exc)
            return
        for name, (provider_type, base_url, payload) in cached.items():
            entry = self.settings.providers.get(name)
            if (
                entry is None
                or entry.provider_id(name) != provider_type
                or entry.base_url != base_url
            ):
                continue
            try:
                if provider_type == "github-copilot":
                    items = _CACHED_COPILOT_MODELS.validate_json(payload)
                    models = {
                        item.id: item
                        for item in items
                        if item.id.strip() and item.endpoint() is not None
                    }
                    if models:
                        self._copilot_models[name] = models
                elif provider_type == "openai-codex":
                    slugs = tuple(
                        slug.strip()
                        for slug in _CACHED_CODEX_MODELS.validate_json(payload)
                        if slug.strip()
                    )
                    if slugs:
                        self._codex_models[name] = slugs
            except (ValidationError, ValueError):
                logger.warning("Ignoring corrupt cached catalog for %r.", name)

    async def _persist_catalog(
        self, name: str, provider_type: str, base_url: str, payload: bytes
    ) -> None:
        if self._catalog_store is None or self._catalog_scope is None:
            return
        try:
            await self._catalog_store.save_provider_catalog(
                self._catalog_scope,
                name,
                provider_type=provider_type,
                base_url=base_url,
                version=_CATALOG_CACHE_VERSION,
                payload=payload,
            )
        except SessionStoreError as exc:
            logger.warning("Could not save cached catalog for %r: %s", name, exc)

    async def _delete_cached_catalog(self, name: str) -> None:
        if self._catalog_store is None or self._catalog_scope is None:
            return
        try:
            await self._catalog_store.delete_provider_catalog(self._catalog_scope, name)
        except SessionStoreError as exc:
            logger.warning("Could not clear cached catalog for %r: %s", name, exc)

    def _has_loaded_catalog(self, name: str) -> bool:
        entry = self.settings.providers.get(name)
        if entry is None:
            return True
        match entry.provider_id(name):
            case "github-copilot":
                return bool(self._copilot_models.get(name))
            case "openai-codex":
                return bool(self._codex_models.get(name))
        return True

    async def ensure_model_ready(self, model_id: str) -> None:
        """Wait for an in-flight catalog refresh when ``model_id`` targets an uncached provider."""
        name, separator, _ = model_id.partition(":")
        if not separator or self._has_loaded_catalog(name):
            return
        task = self._catalog_tasks.get(name)
        if task is not None and not task.done():
            await asyncio.shield(task)

    def _track_refresh(self, name: str) -> asyncio.Task[str | None]:
        existing = self._catalog_tasks.get(name)
        if existing is not None and not existing.done():
            return existing
        task = asyncio.create_task(self.refresh_provider_models(name))
        self._catalog_tasks[name] = task

        def clear(finished: asyncio.Task[str | None]) -> None:
            if self._catalog_tasks.get(name) is finished:
                self._catalog_tasks.pop(name, None)

        task.add_done_callback(clear)
        return task

    async def refresh_provider_models(self, name: str) -> str | None:
        match self.settings.provider_id(name):
            case "github-copilot":
                return await self.refresh_copilot_models(name)
            case "openai-codex":
                return await self.refresh_codex_models(name)
        return None

    async def refresh_copilot_models(self, name: str) -> str | None:
        from openai import OpenAIError
        from pydantic_ai.providers.github_copilot import GitHubCopilotProvider

        entry = self.settings.require_entry(name)
        try:
            key = await asyncio.to_thread(self._api_key, name, entry)
            provider = GitHubCopilotProvider(
                api_key=key,
                base_url=entry.base_url or (_COPILOT_URL if key else None),
            )
        except (ValueError, UserError):
            return None  # An entry can be configured before it has credentials.

        try:
            async with provider.client as client:
                raw = await client.with_options(max_retries=0, timeout=5).get(
                    "/models",
                    cast_to=object,
                    options={
                        "headers": {_COPILOT_VERSION_HEADER: _COPILOT_EXTENDED_VERSION}
                        if provider.base_url.rstrip("/") == _COPILOT_URL
                        else {}
                    },
                )
            catalog = _CopilotCatalog.model_validate(raw)
        except (OpenAIError, ValueError):
            return f"Could not load Copilot models for {name!r}. Check your Copilot access."

        models = {
            item.id: item
            for item in catalog.data
            if item.id.strip() and item.endpoint() is not None
        }
        if not models:
            return f"Copilot returned no compatible models for {name!r}."
        self._copilot_models[name] = models
        payload = _CACHED_COPILOT_MODELS.dump_json(list(models.values()))
        await self._persist_catalog(name, entry.provider_id(name), entry.base_url, payload)
        return None

    async def refresh_codex_models(self, name: str) -> str | None:
        from openai import OpenAIError
        from pydantic_ai.providers.openai_codex import OpenAICodexProvider

        entry = self.settings.require_entry(name)

        def create_provider() -> OpenAICodexProvider:
            options = dict(entry.options)
            if entry.base_url:
                options["base_url"] = entry.base_url
            if (source := codex_source(name, entry)) is not None:
                options["credential_source"] = source
            return OpenAICodexProvider(**options)

        try:
            provider = await asyncio.to_thread(create_provider)
        except UserError:
            return None  # A configured entry may still need sign-in.
        except (TypeError, ValueError):
            return f"Check the Codex provider settings for {name!r}."

        try:
            async with provider.client as client:
                raw = await client.with_options(max_retries=0, timeout=5).get(
                    "/models",
                    cast_to=object,
                    options={"params": {"client_version": _CODEX_CATALOG_CLIENT_VERSION}},
                )
            catalog = _CodexCatalog.model_validate(raw)
        except (ModelAPIError, OpenAIError, ValueError):
            return f"Could not load Codex models for {name!r}. Check your Codex access."

        models = tuple(
            model.slug.strip()
            for model in sorted(catalog.models, key=lambda model: model.priority)
            if model.visibility == "list" and model.slug.strip()
        )
        if not models:
            return f"Codex returned no selectable models for {name!r}."
        self._codex_models[name] = models
        payload = json.dumps(models).encode()
        await self._persist_catalog(name, entry.provider_id(name), entry.base_url, payload)
        return None

    def catalog_state(self) -> tuple[object, object]:
        """Comparable snapshot of the live catalogs currently held in memory."""
        return (
            {name: dict(models) for name, models in self._copilot_models.items()},
            dict(self._codex_models),
        )

    async def load_provider_catalogs(self) -> None:
        tasks = [
            self._track_refresh(name)
            for name, entry in self.settings.providers.items()
            if entry.provider_id(name) in _LIVE_CATALOG_PROVIDERS
        ]
        if not tasks:
            return
        warnings = await asyncio.gather(*tasks)
        for warning in warnings:
            if warning:
                logger.warning("%s", warning)

    def provider_models(self, name: str) -> tuple[str, ...]:
        return tuple(
            dict.fromkeys(
                (
                    *self.settings.models_for(name, _known_models()),
                    *self._copilot_models.get(name, ()),
                    *self._codex_models.get(name, ()),
                )
            )
        )

    def refresh_api_keys_on_connect(self) -> None:
        """Drop API-key lookups that a separate terminal login may have replaced."""
        for name, entry in self.settings.providers.items():
            if "api-key" in login_methods(entry.provider_id(name)):
                forget_stored_secret(login_account(name, entry))

    def auth_methods(
        self, *, terminal_supported: bool = False
    ) -> list[schema.AuthMethodAgent | schema.TerminalAuthMethod]:
        """Return ACP ``AuthMethod`` descriptors for all configured providers."""
        methods: list[schema.AuthMethodAgent | schema.TerminalAuthMethod] = []
        for name, entry in self.settings.providers.items():
            for method in login_methods(entry.provider_id(name)):
                descriptor = build_auth_method(name, method, terminal_supported=terminal_supported)
                if descriptor is not None:
                    methods.append(descriptor)
        return methods

    async def authenticate_method(
        self,
        method_id: str,
        *,
        conn: Client,
        capabilities: schema.ClientCapabilities | None,
        request_id: int | str,
    ) -> None:
        """Run ACP ``authenticate`` for one ``<provider>:<method>`` id."""
        parsed = parse_auth_method_id(method_id)
        if parsed is None:
            raise acp.RequestError.invalid_params(
                {"methodId": method_id, "reason": f"Unknown authentication method {method_id!r}."}
            )
        provider_name, method = parsed
        try:
            entry = self.settings.require_entry(provider_name)
        except ValueError as exc:
            raise acp.RequestError.invalid_params(
                {"methodId": method_id, "reason": str(exc)}
            ) from exc
        await authenticate_provider(
            provider_name,
            entry,
            method,
            conn=conn,
            capabilities=capabilities,
            request_id=request_id,
            refresh_models=self.refresh_provider_models,
        )

    def provider_editor(self) -> Callable[[str, dict[str, object]], Awaitable[dict[str, object]]]:
        return self.manage_provider

    async def manage_provider(self, method: str, params: dict[str, object]) -> dict[str, object]:
        if method == "hrns/providers/list":
            return {
                "providers": [
                    {
                        "id": name,
                        "api_type": entry.provider_id(name),
                        "base_url": entry.base_url,
                        "models": entry.custom_models,
                        "aws_profile": entry.options.get("profile_name", ""),
                        "aws_region": entry.options.get("region_name", ""),
                        "login_methods": login_methods(entry.provider_id(name)),
                        "setup_message": self._setup_message(name, entry),
                    }
                    for name, entry in self.settings.providers.items()
                ],
            }
        removed, invalidated = self.edit_provider_document(method, params)
        if invalidated is not None:
            await self._delete_cached_catalog(invalidated)
        if removed is not None:
            await asyncio.to_thread(delete_secret, removed)
        return {}

    def edit_provider_document(
        self, method: str, params: dict[str, object]
    ) -> tuple[str | None, str | None]:
        """Change a built-in stdio provider and the same entry's runtime catalog.

        Returns ``(removed_credential_account, invalidated_catalog_provider)``.
        """
        edit = _ProviderEdit.model_validate(params) if method == "hrns/providers/save" else None
        name = check_provider_name(
            edit.id if edit is not None else _ProviderRemoval.model_validate(params).id
        )
        existing = self.settings.providers.get(name)
        if edit is not None and edit.create != (existing is None):
            raise ValueError(
                "A provider with this name already exists."
                if edit.create
                else "Provider does not exist."
            )
        if edit is None and existing is None:
            raise ValueError("Provider does not exist.")
        if edit is None and os.getenv("HRNS_PROVIDER") == name:
            raise ValueError("Unset HRNS_PROVIDER before removing this provider.")

        target = self.settings.path
        document = {}
        if target.is_file():
            with target.open("rb") as stream:
                document = tomllib.load(stream)
        entries = document.get("providers", {})
        if not isinstance(entries, dict):
            raise ValueError("The providers section must be a TOML table.")
        if edit is None:
            if name not in entries and document.get("provider") != name:
                raise ValueError("This provider is configured outside the local TOML file.")
            entries.pop(name, None)
            if document.get("provider") == name:
                document.pop("provider", None)
                document.pop("model", None)
            write_config_document(target, document)
            removed = self.settings.providers.pop(name)
            if self.settings.provider == name:
                file = self.settings.config_file
                effective = HrnsConfig(config_file=file) if file is not None else HrnsConfig()
                self.settings.provider = effective.provider
                self.settings.model = effective.model
                if descriptor := self._providers.get(effective.provider):
                    self._providers[effective.provider] = replace(descriptor, required=True)
            self._providers.pop(name, None)
            self._configs.pop(name, None)
            self._copilot_models.pop(name, None)
            self._codex_models.pop(name, None)
            return login_account(name, removed), name

        api_type = edit.api_type.strip()
        fields: dict[str, object] = {"type": api_type, "base_url": edit.base_url}
        if edit.models is not None:
            fields["custom_models"] = edit.models
        previous_type = existing.provider_id(name) if existing is not None else ""
        provider_type = api_type or name
        if previous_type and previous_type != provider_type:
            fields.update(options={}, api_key_env="", copilot_client_id="")
        if provider_type == "bedrock":
            options = (
                dict(existing.options)
                if existing is not None and previous_type == provider_type
                else {}
            )
            for field, value in (
                ("profile_name", edit.aws_profile),
                ("region_name", edit.aws_region),
            ):
                if value is not None:
                    if value.strip():
                        options[field] = value.strip()
                    else:
                        options.pop(field, None)
            fields["options"] = options
        if provider_type == "openai-compatible" and not edit.base_url:
            raise ValueError("An OpenAI-compatible provider needs a base URL.")
        try:
            entry = ProviderEntry.model_validate(
                {**(existing or ProviderEntry()).model_dump(), **fields}
            )
        except ValidationError as exc:
            reason = "; ".join(error["msg"] for error in exc.errors(include_input=False))
            raise ValueError(reason) from exc
        try:
            infer_provider_class(self._inferred_type(entry.provider_id(name)))
        except (ImportError, ValueError, UserError) as exc:
            raise ValueError(
                f"Provider type {entry.provider_id(name)!r} is unavailable in this environment."
            ) from exc
        stored = entries.get(name, {})
        if not isinstance(stored, dict):
            raise ValueError("The provider entry must be a TOML table.")
        stored.update({key: getattr(entry, key) for key in fields})
        entries[name] = stored
        document["providers"] = entries
        write_config_document(target, document)
        self.settings.providers[name] = entry
        invalidated: str | None = None
        if existing is not None and (
            previous_type != entry.provider_id(name) or existing.base_url != entry.base_url
        ):
            self._copilot_models.pop(name, None)
            self._codex_models.pop(name, None)
            invalidated = name
        api_type = entry.provider_id(name)
        self._providers[name] = ProviderDescriptor(
            provider_id=name,
            supported=(api_type,),
            required=name == self.settings.provider,
            current=ProviderRoute(api_type=api_type, base_url=entry.base_url),
        )
        self._configs.pop(name, None)
        return None, invalidated

    @staticmethod
    def _inferred_type(provider: str) -> str:
        return "openai" if provider == "openai-compatible" else provider

    def _api_key(self, name: str, entry: ProviderEntry) -> str | None:
        provider = entry.provider_id(name)
        if provider in {"bedrock", "openai-codex"}:
            return None
        return stored_secret(login_account(name, entry)) or self.settings.resolved_api_key(name)

    def _setup_message(self, name: str, entry: ProviderEntry) -> str | None:
        provider = entry.provider_id(name)
        try:
            key = self._api_key(name, entry)
        except ValueError as exc:
            return str(exc)
        env_vars = {
            "deepseek": ("DEEPSEEK_API_KEY",),
            "openai": ("OPENAI_API_KEY",),
            "github-copilot": (
                "GITHUB_COPILOT_API_KEY",
                "GITHUB_COPILOT_API_TOKEN",
                "COPILOT_GITHUB_TOKEN",
            ),
        }
        if provider in {*env_vars, "openai-compatible"} and not (
            key or any(os.getenv(var) for var in env_vars.get(provider, ()))
        ):
            return f"Select {name!r} in /providers and run /login."
        return None

    def list_models(self) -> Sequence[ModelChoice]:
        """Every ``entry:model`` target, with the active one first as the default."""
        targets = [
            f"{name}:{model}"
            for name in self.settings.providers
            for model in self.provider_models(name)
        ]
        configured = self.settings.active_target()
        if configured not in targets:
            targets.insert(0, configured)
        active = self.startup_model if self.startup_model in targets else configured
        ordered = [active, *(target for target in targets if target != active)]
        preferred: dict[str, str] = {}
        for target in (configured, *targets):
            name, _, model_name = target.partition(":")
            if model_name:
                preferred.setdefault(name, target)
        available = set(targets)
        preferred.update(
            (name, target)
            for name, target in self.last_provider_models.items()
            if target in available
        )
        choices: list[ModelChoice] = []
        setup_messages: dict[str, str | None] = {}
        for target in ordered:
            name, separator, model_name = target.partition(":")
            if not separator or not model_name or name not in self.settings.providers:
                continue
            if name not in setup_messages:
                setup_messages[name] = self._setup_message(name, self.settings.providers[name])
            choices.append(
                ModelChoice(
                    model_id=target,
                    provider_id=name,
                    setup_message=setup_messages[name],
                    preferred_for_provider=target == preferred.get(name),
                )
            )
        return choices

    def _local_copilot_model(self, name: str, model_name: str) -> _CopilotModel | None:
        model = self._copilot_models.get(name, {}).get(model_name)
        if model is None:
            return None
        try:
            return model if self.current_config(name) is None else None
        except ProviderDisabled:
            return None

    def _copilot_context_model(self, model_id: str) -> _CopilotModel | None:
        try:
            name, entry, model_name = self._split(model_id)
            config = self.current_config(name)
        except ValueError:
            return None
        if config is not None or entry.provider_id(name) != "github-copilot":
            return None
        model = self._local_copilot_model(name, model_name)
        return model if model is not None and model.tier_prompt_limits() is not None else None

    def _is_extended_context(
        self, model_id: str, setting_selections: Mapping[str, str] | None
    ) -> bool:
        if not setting_selections or _CONTEXT_WINDOW_OPTION_ID not in setting_selections:
            return False
        if self._copilot_context_model(model_id) is None:
            raise ValueError(f"Context window configuration is unavailable for {model_id!r}.")
        selected = setting_selections[_CONTEXT_WINDOW_OPTION_ID]
        if selected == _CONTEXT_WINDOW_DEFAULT:
            return False
        if selected == _CONTEXT_WINDOW_EXTENDED:
            return True
        raise ValueError(
            f"Context window {selected!r} is unsupported for {model_id!r}. "
            f"Choose {_CONTEXT_WINDOW_DEFAULT}, {_CONTEXT_WINDOW_EXTENDED}."
        )

    def resolve(
        self, model_id: str, setting_selections: Mapping[str, str] | None = None
    ) -> ResolvedModel:
        choice = next(
            (choice for choice in self.list_models() if choice.model_id == model_id), None
        )
        if choice is None:
            raise ValueError(f"Model {model_id!r} is not advertised.")
        extended = self._is_extended_context(model_id, setting_selections)
        return self._build_model(
            model_id, self.current_config(choice.provider_id), extended=extended
        )

    def build_model(self, model_id: str, config: ProviderConfig | None) -> ResolvedModel:
        """Build one ``entry:model`` selection through the entry's provider."""
        return self._build_model(model_id, config, extended=False)

    def _build_model(
        self,
        model_id: str,
        config: ProviderConfig | None,
        *,
        extended: bool,
    ) -> ResolvedModel:
        """Build one ``entry:model`` selection through the entry's provider.

        The client's routing takes precedence over the entry's own ``base_url``: the base
        URL goes to the provider, while the headers ride along as ``extra_headers`` model
        settings because pydantic-ai applies request headers per run.
        """
        name, entry, model_name = self._split(model_id)

        if config is None:
            provider = entry.provider_id(name)
            base_url = entry.base_url
            headers: dict[str, str] = {}
        else:
            provider = config.route.api_type
            base_url = config.route.base_url
            headers = dict(config.headers)

        options = dict(entry.options)
        if base_url:
            options["base_url"] = base_url
        if config is None:
            key = self._api_key(name, entry)
            if key is not None:
                options["api_key"] = key
            if provider == "github-copilot" and not base_url and key:
                options["base_url"] = _COPILOT_URL
            if provider == "openai-codex" and (source := codex_source(name, entry)) is not None:
                options["credential_source"] = source

        if provider == "openai-compatible" and (not base_url or not options.get("api_key")):
            raise ModelSetupError(f"Set a base URL and sign in to {name!r} with /login.")

        pydantic_id = f"{self._inferred_type(provider)}:{model_name}"
        try:
            if provider == "openai-compatible":
                from pydantic_ai.models.openai import OpenAIChatModel
                from pydantic_ai.profiles.openai import OpenAIModelProfile
                from pydantic_ai.providers.openai import OpenAIProvider

                model = OpenAIChatModel(
                    model_name,
                    provider=OpenAIProvider(**options),
                    profile=OpenAIModelProfile(),
                )
            elif config is None and provider == "github-copilot":
                from pydantic_ai.models.github_copilot import GitHubCopilotModel
                from pydantic_ai.models.openai import OpenAIResponsesModel
                from pydantic_ai.profiles.openai import OpenAIModelProfile
                from pydantic_ai.providers.github_copilot import GitHubCopilotProvider

                from .copilot_pricing import CopilotCarbonModel

                copilot = GitHubCopilotProvider(**options)
                profile = OpenAIModelProfile()
                catalog_model = self._copilot_models.get(name, {}).get(model_name)
                tiers = catalog_model.tier_prompt_limits() if catalog_model else None
                if extended and tiers is None:
                    raise ModelSetupError(f"Extended context is unavailable for {model_name!r}.")
                if extended or (
                    catalog_model is not None and copilot.base_url.rstrip("/") == _COPILOT_URL
                ):
                    headers[_COPILOT_VERSION_HEADER] = (
                        _COPILOT_DEFAULT_VERSION
                        if tiers and not extended
                        else _COPILOT_EXTENDED_VERSION
                    )
                if catalog_model is not None and (
                    window := catalog_model.context_window(extended=extended)
                ):
                    profile["context_window"] = window
                if catalog_model is not None and catalog_model.endpoint() == "/responses":
                    profile.update(
                        openai_responses_requires_streaming=True,
                        openai_responses_requires_store_false=True,
                    )
                    model = OpenAIResponsesModel(model_name, provider=copilot, profile=profile)
                else:
                    model_type = (
                        CopilotCarbonModel
                        if model_name == "gemini-4-carbon"
                        and copilot.base_url.rstrip("/") == _COPILOT_URL
                        else GitHubCopilotModel
                    )
                    model = model_type(model_name, provider=copilot, profile=profile)
            else:
                model = (
                    infer_model(pydantic_id)
                    if not options
                    else infer_model(
                        pydantic_id,
                        provider_factory=lambda _name: infer_provider_class(provider)(**options),
                    )
                )
        except ImportError as exc:
            raise ModelSetupError(
                f"Install the Pydantic AI provider extra for {provider!r} in this environment."
            ) from exc
        except UserError as exc:
            raise ModelSetupError(
                f"Check the settings for {name!r} in /providers and sign in with /login."
            ) from exc
        except ModelSetupError:
            raise
        except (ValueError, TypeError) as exc:
            raise ModelSetupError(
                f"Cannot configure {name!r} ({provider}) with model {model_name!r}."
            ) from exc
        return ResolvedModel(
            model=model,
            settings=ModelSettings(extra_headers=headers) if headers else None,
        )

    def _split(self, model_id: str) -> tuple[str, ProviderEntry, str]:
        """Split an advertised ``entry:model`` id into its entry name, entry, and model."""
        name, _, model_name = model_id.partition(":")
        entry = self.settings.providers.get(name)
        if entry is None:
            raise ValueError(f"Provider {name!r} is not configured.")
        if not model_name:
            raise ValueError(f"Model id {model_id!r} must read entry:model.")
        return name, entry, model_name

    def _allowed_efforts(self, model_id: str) -> dict[str, ModelSettings]:
        policy = self.settings.thinking
        if not policy.levels:
            return {}
        try:
            name, entry, model_name = self._split(model_id)
            config = self.current_config(name)
        except ValueError:
            return {}

        provider = config.route.api_type if config else entry.provider_id(name)
        if provider == "github-copilot":
            catalog_model = self._local_copilot_model(name, model_name)
            supported = openai_efforts(catalog_model.reasoning_efforts()) if catalog_model else {}
        else:
            base_url = config.route.base_url if config else entry.base_url
            supported = native_efforts(
                provider, model_name, base_url, entry.options, self.settings.model_settings
            )

        allowed: dict[str, ModelSettings] = {
            level: supported[level] for level in policy.levels if level in supported
        }
        if policy.allow_off and EFFORT_OFF in supported:
            return {EFFORT_OFF: supported[EFFORT_OFF], **allowed}
        return allowed

    def _configured_effort(self) -> object:
        effort = self.settings.model_settings.get("thinking", EFFORT_DEFAULT)
        return EFFORT_OFF if effort is False else effort

    def _context_window_option(self, model_id: str) -> SettingOption | None:
        catalog_model = self._copilot_context_model(model_id)
        if catalog_model is None:
            return None
        tiers = catalog_model.tier_prompt_limits()
        if tiers is None:
            return None
        default_label = _context_size_label(tiers[0])
        extended_label = _context_size_label(
            catalog_model.context_window(extended=True) or tiers[1]
        )
        return SettingOption(
            id=_CONTEXT_WINDOW_OPTION_ID,
            name="Context Window",
            category="model_config",
            description="Context window tier for this model.",
            choices=[
                SettingChoice(
                    value=_CONTEXT_WINDOW_DEFAULT,
                    name=default_label,
                    description=f"Standard {default_label} context window.",
                    is_default=True,
                ),
                SettingChoice(
                    value=_CONTEXT_WINDOW_EXTENDED,
                    name=extended_label,
                    description=f"Extended {extended_label} context window.",
                ),
            ],
        )

    def list_options(self, model_id: str) -> Sequence[SettingOption]:
        """Advertise the effective route's model configuration and verified effort options."""
        options: list[SettingOption] = []
        if context_option := self._context_window_option(model_id):
            options.append(context_option)
        allowed = self._allowed_efforts(model_id)
        if allowed:
            configured = self._configured_effort()
            default = (
                configured
                if isinstance(configured, str) and configured in allowed
                else EFFORT_DEFAULT
            )
            choices = [
                self._effort_choice(value, is_default=value == default)
                for value in (EFFORT_DEFAULT, *allowed)
            ]
            options.append(
                SettingOption(
                    id=_EFFORT_OPTION_ID,
                    name="Reasoning Effort",
                    category="thought_level",
                    description="How much the model reasons before it answers.",
                    choices=choices,
                )
            )
        return options

    def resolve_settings(
        self, model_id: str, setting_selections: Mapping[str, str]
    ) -> ModelSettings:
        """Validate explicit settings and translate them to the provider's request format."""
        settings = ModelSettings()
        if _CONTEXT_WINDOW_OPTION_ID in setting_selections:
            extended = self._is_extended_context(model_id, setting_selections)
            settings = ModelSettings(
                extra_headers={
                    _COPILOT_VERSION_HEADER: (
                        _COPILOT_EXTENDED_VERSION if extended else _COPILOT_DEFAULT_VERSION
                    )
                }
            )
        configured = _EFFORT_OPTION_ID not in setting_selections
        value = self._configured_effort() if configured else setting_selections[_EFFORT_OPTION_ID]
        if value == EFFORT_DEFAULT:
            return settings
        allowed = self._allowed_efforts(model_id)
        if isinstance(value, str) and value in allowed:
            return {**settings, **allowed[value]}
        choices = ", ".join((EFFORT_DEFAULT, *allowed))
        source = " in [model_settings].thinking" if configured else ""
        raise ValueError(
            f"Reasoning effort {value!r}{source} is unsupported for {model_id!r}. Choose {choices}."
        )

    @staticmethod
    def _effort_choice(value: str, *, is_default: bool = False) -> SettingChoice:
        name, description = _EFFORT_COPY.get(value, (value, ""))
        return SettingChoice(
            value=value, name=name, description=description or None, is_default=is_default
        )


@lru_cache(maxsize=1)
def _known_models() -> Mapping[str, Sequence[str]]:
    grouped: dict[str, list[str]] = {}
    for target in known_model_names():
        provider, _, model = target.partition(":")
        if provider and model:
            grouped.setdefault(provider, []).append(model)
    return grouped
