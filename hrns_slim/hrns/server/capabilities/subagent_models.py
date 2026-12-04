"""Dynamic model and reasoning-effort routing for delegated subagents."""

from __future__ import annotations

import json
from collections.abc import Callable, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING

from pydantic_ai import ModelRetry
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.models import Model, ModelRequestContext, infer_model
from pydantic_ai.settings import ModelSettings
from pydantic_ai.tools import AgentDepsT, RunContext

from hrns.server.models import ModelResolver, ModelSetupError, SettingOption, merge_settings
from hrns.server.providers import ProviderDisabled

if TYPE_CHECKING:
    from collections.abc import Generator

    from .subagent_roles import _LoadedRole

LIST_MODELS_TOOL_NAME = "list_models"
_EFFORT_OPTION_ID = "effort"
_EFFORT_DEFAULT = "default"


@dataclass(frozen=True, kw_only=True)
class SubAgentModelContext:
    """Session-scoped model resolver and active parent model/settings for child delegations."""

    resolver: ModelResolver
    current_model_id: str | None
    current_setting_selections: Mapping[str, str]
    base_model_settings: ModelSettings | None = None
    current_model_settings: ModelSettings | None = None
    resolved_model_settings: Callable[[], ModelSettings | None] | None = None


@dataclass(frozen=True, kw_only=True)
class _ChildModelOverride:
    model: Model | None
    model_id: str | None
    settings: ModelSettings | None
    effort_option_id: str = _EFFORT_OPTION_ID
    effective_effort: str | None = None


_model_context: ContextVar[SubAgentModelContext | None] = ContextVar(
    "hrns_subagent_model_context", default=None
)
_child_model_override: ContextVar[_ChildModelOverride | None] = ContextVar(
    "hrns_subagent_model_override", default=None
)


@contextmanager
def bind_subagent_model_context(
    context: SubAgentModelContext | None,
) -> Generator[None, None, None]:
    """Expose the session's :class:`ModelResolver` and parent selection to ``delegate_task``."""
    token = _model_context.set(context)
    try:
        yield
    finally:
        _model_context.reset(token)


def _effort_option(resolver: ModelResolver, model_id: str) -> SettingOption | None:
    return next(
        (
            option
            for option in resolver.list_options(model_id)
            if option.id == _EFFORT_OPTION_ID or option.category == "thought_level"
        ),
        None,
    )


def _effort_choices(resolver: ModelResolver, model_id: str) -> tuple[str, ...]:
    option = _effort_option(resolver, model_id)
    if option is None:
        return ()
    return tuple(choice.value for choice in option.choices)


def _inherited_parent_settings(context: SubAgentModelContext) -> ModelSettings | None:
    if context.resolved_model_settings is not None:
        return context.resolved_model_settings()
    return context.current_model_settings


def _current_effort(context: SubAgentModelContext) -> str:
    if context.current_model_id is not None:
        option = _effort_option(context.resolver, context.current_model_id)
        if option is not None:
            return context.current_setting_selections.get(option.id, option.default)
    return context.current_setting_selections.get(_EFFORT_OPTION_ID, _EFFORT_DEFAULT)


def _format_available_models(
    context: SubAgentModelContext,
    *,
    provider: str | None = None,
    query: str | None = None,
) -> str:
    """Format configured models and their supported reasoning efforts for ``list_models``."""
    provider_filter = (
        provider.strip().lower() if isinstance(provider, str) and provider.strip() else None
    )
    query_filter = query.strip().lower() if isinstance(query, str) and query.strip() else None
    rows: list[dict[str, object]] = []
    for choice in context.resolver.list_models():
        if choice.setup_message is not None:
            continue
        if provider_filter and choice.provider_id.lower() != provider_filter:
            continue
        haystack = f"{choice.model_id} {choice.name or ''} {choice.provider_id}".lower()
        if query_filter and query_filter not in haystack:
            continue
        efforts = list(_effort_choices(context.resolver, choice.model_id))
        entry: dict[str, object] = {
            "id": choice.model_id,
            "provider": choice.provider_id,
            "efforts": efforts,
        }
        if choice.name and choice.name != choice.model_id:
            entry["name"] = choice.name
        if choice.model_id == context.current_model_id:
            entry["current"] = True
        rows.append(entry)

    payload: dict[str, object] = {
        "current_model": context.current_model_id,
        "current_effort": _current_effort(context),
        "models": rows,
    }
    return json.dumps(payload, indent=2)


def _resolve_delegation_override(
    context: SubAgentModelContext,
    *,
    role: _LoadedRole | None,
    requested_model: str | None,
    requested_effort: str | None,
) -> _ChildModelOverride | None:
    """Resolve and validate ``model`` and ``effort`` for one ``delegate_task`` call.

    Precedence:
    1. Explicit ``delegate_task(model=..., effort=...)`` arguments.
    2. Role file ``model`` / ``effort`` (``model_reasoning_effort``).
    3. Parent session model and effort.

    When the effective model differs from the parent session's model and no explicit or
    role-level effort was specified, the target model uses ``default`` effort rather than
    inheriting the parent's effort. When neither model nor effort changes, returns ``None``
    so the child inherits the parent run's model and settings unchanged.
    """
    model_source = "argument" if requested_model is not None else "role"
    effective_model_id = (
        requested_model if requested_model is not None else (role.model if role else None)
    )
    effort_source = "argument" if requested_effort is not None else "role"
    effective_effort = (
        requested_effort if requested_effort is not None else (role.effort if role else None)
    )

    model_changed = (
        effective_model_id is not None and effective_model_id != context.current_model_id
    )
    if effective_model_id is None and effective_effort is None:
        return None

    target_model_id = effective_model_id or context.current_model_id
    if target_model_id is None:
        raise ModelRetry(
            f"Cannot apply `effort={effective_effort!r}` without a configured session model. "
            f"Call `{LIST_MODELS_TOOL_NAME}` to inspect available models and pass `model` explicitly."
        )

    by_id = {choice.model_id: choice for choice in context.resolver.list_models()}
    choice = by_id.get(target_model_id)
    if choice is None:
        origin = (
            f"role {role.name!r} ({role.path})"
            if model_source == "role" and role is not None
            else "`model` argument"
        )
        raise ModelRetry(
            f"Model {target_model_id!r} (from {origin}) is not configured. "
            f"Call `{LIST_MODELS_TOOL_NAME}` to see available `provider:model` ids, "
            "or pass a configured `model` to override it."
        )
    if choice.setup_message is not None:
        raise ModelRetry(
            f"Model {target_model_id!r} is not ready: {choice.setup_message} "
            f"Call `{LIST_MODELS_TOOL_NAME}` to pick a configured model."
        )

    effort_option = _effort_option(context.resolver, target_model_id)
    effort_option_id = effort_option.id if effort_option is not None else _EFFORT_OPTION_ID
    child_selections: dict[str, str] = (
        {} if model_changed else dict(context.current_setting_selections)
    )

    if effective_effort is not None:
        if effort_option is None:
            if effective_effort != _EFFORT_DEFAULT:
                origin = (
                    f"role {role.name!r}"
                    if effort_source == "role" and role is not None
                    else "`effort` argument"
                )
                raise ModelRetry(
                    f"Model {target_model_id!r} does not support configurable reasoning effort "
                    f"(requested {effective_effort!r} from {origin}). "
                    f"Omit `effort` or pass `effort='default'`, or call `{LIST_MODELS_TOOL_NAME}`."
                )
            effort_settings = (
                context.resolver.resolve_settings(target_model_id, child_selections)
                if child_selections
                else ModelSettings()
            )
        else:
            allowed_values = [item.value for item in effort_option.choices]
            if effective_effort not in allowed_values:
                origin = (
                    f"role {role.name!r}"
                    if effort_source == "role" and role is not None
                    else "`effort` argument"
                )
                choices_text = ", ".join(allowed_values)
                raise ModelRetry(
                    f"Reasoning effort {effective_effort!r} (from {origin}) is unsupported for "
                    f"{target_model_id!r}. Valid choices: {choices_text}."
                )
            child_selections[effort_option.id] = effective_effort
            try:
                effort_settings = context.resolver.resolve_settings(
                    target_model_id, child_selections
                )
            except ValueError as exc:
                raise ModelRetry(str(exc)) from exc
    elif model_changed:
        # Target model changed without an explicit effort -> use target model's default effort.
        if effort_option is not None:
            child_selections[effort_option.id] = _EFFORT_DEFAULT
        effort_settings = (
            context.resolver.resolve_settings(target_model_id, child_selections)
            if effort_option is not None
            else ModelSettings()
        )
    else:
        return None

    try:
        resolved = context.resolver.resolve(target_model_id, child_selections)
    except (ModelSetupError, ProviderDisabled, ValueError) as exc:
        raise ModelRetry(
            f"Cannot use model {target_model_id!r}: {exc} "
            f"Call `{LIST_MODELS_TOOL_NAME}` to choose another model."
        ) from exc

    resolved_model = (
        resolved.model if isinstance(resolved.model, Model) else infer_model(resolved.model)
    )
    combined_settings = merge_settings(
        merge_settings(context.base_model_settings, resolved.settings),
        effort_settings,
    )
    return _ChildModelOverride(
        model=resolved_model,
        model_id=target_model_id,
        settings=combined_settings,
        effort_option_id=effort_option_id,
        effective_effort=effective_effort if effective_effort is not None else _EFFORT_DEFAULT,
    )


class _ChildModelRoutingCapability(AbstractCapability[AgentDepsT]):
    """Apply the active delegation's resolved model and settings to child model requests.

    Attached via ``shared_capabilities`` on the harness ``SubAgents`` capability so both
    disk roles and ``self`` delegations pick up the override for their own requests without
    affecting the parent run.
    """

    async def before_model_request(
        self,
        ctx: RunContext[AgentDepsT],
        request_context: ModelRequestContext,
    ) -> ModelRequestContext:
        override = _child_model_override.get()
        if override is None:
            return request_context
        next_model = override.model if override.model is not None else request_context.model
        next_model_id = (
            override.model_id if override.model_id is not None else request_context.model_id
        )
        return replace(
            request_context,
            model=next_model,
            model_id=next_model_id,
            model_settings=override.settings,
        )
