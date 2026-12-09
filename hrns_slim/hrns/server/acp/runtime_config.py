"""Model/setting configuration, skills resolution, and subagent catalog for SessionRuntime."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Sequence
from inspect import isawaitable
from typing import TYPE_CHECKING, Generic

import acp
from acp import schema
from pydantic_ai.messages import UserContent
from pydantic_ai.output import OutputDataT
from pydantic_ai.settings import ModelSettings
from pydantic_ai.tools import AgentDepsT, RunContext

from hrns.server.capabilities import SkillInfo, Skills, SubAgentInfo, SubAgents
from hrns.shared.config import PermissionMode

from ..models import (
    ModelChoice,
    ModelResolver,
    ModelSetupError,
    ResolvedModel,
    SettingOption,
    merge_settings,
)
from ..providers import ProviderDisabled
from . import updates
from .content import PromptContentBlock
from .runtime_types import (
    _CODE_MODE_CONFIG_ID,
    _MODEL_CONFIG_ID,
    _PERMISSIONS_CONFIG_ID,
    _SKILL_TOOL_PREFIX,
    SKILLS_META_KEY,
    SUBAGENTS_META_KEY,
    ConfigOptions,
    _skill_references,
    _subagent_references,
    _TurnState,
)
from .session import SessionState, SessionUpdate

if TYPE_CHECKING:
    from .runtime import SessionRuntime

_PERMISSION_MODE_COPY: dict[PermissionMode, tuple[str, str]] = {
    "ask": ("Ask", "Ask before approving tools."),
    "reads": ("Reads", "Approve read-only tools automatically."),
    "all": ("All", "Approve all tools automatically."),
}


class SessionConfigController(Generic[AgentDepsT, OutputDataT]):
    """Owns model/setting config options, permissions mode, and skill/subagent metadata."""

    def __init__(
        self,
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
        *,
        model_resolver: ModelResolver | None,
        permission_modes: tuple[PermissionMode, ...],
        skills: Skills[AgentDepsT] | None,
    ) -> None:
        self._runtime = runtime
        self._model_resolver = model_resolver
        self._permission_modes = permission_modes
        self._skills = skills

    @property
    def resolver(self) -> ModelResolver | None:
        return self._model_resolver

    def model_choices(self) -> Sequence[ModelChoice]:
        """The models advertised in the ``model`` config option, in priority order."""
        resolver = self._model_resolver
        return resolver.list_models() if resolver is not None else ()

    async def session_meta(self) -> dict[str, object]:
        """The ``session/new``/``session/load`` ``_meta`` carrying skill and subagent catalogs."""
        meta: dict[str, object] = {}
        skills_meta = await self._skills_meta()
        if skills_meta:
            meta.update(skills_meta)
        subagents_meta = self._subagents_meta()
        if subagents_meta:
            meta.update(subagents_meta)
        return meta

    def _subagents_meta(self) -> dict[str, object] | None:
        """The ``session/new``/``session/load`` ``_meta`` carrying the subagent catalog."""
        subagents = self._runtime.active_subagents_capability()
        if subagents is None:
            return None
        entries = [info.to_meta() for info in subagents.metadata()]
        return {SUBAGENTS_META_KEY: entries} if entries else None

    def resolve_subagents(self, prompt: Sequence[PromptContentBlock]) -> tuple[SubAgentInfo, ...]:
        """Validate ``#agent`` references a prompt carries, or reject unknown ids."""
        ids = _subagent_references(prompt)
        if not ids:
            return ()
        subagents = self._runtime.active_subagents_capability()
        if subagents is None:
            raise acp.RequestError.invalid_params(
                {"reason": "this deployment exposes no subagents"}
            )
        by_id = {info.id: info for info in subagents.metadata()}
        resolved: list[SubAgentInfo] = []
        for agent_id in ids:
            info = by_id.get(agent_id)
            if info is None:
                available = ", ".join(by_id) or "none"
                raise acp.RequestError.invalid_params(
                    {
                        "subagent": agent_id,
                        "reason": f"unknown subagent; available: {available}",
                    }
                )
            resolved.append(info)
        return tuple(resolved)

    def with_subagent_requests(
        self,
        content: list[UserContent],
        subagents: Sequence[SubAgentInfo],
    ) -> list[UserContent]:
        """Translate user ``#agent`` mentions into an explicit delegation request."""
        capability: SubAgents[AgentDepsT] | None = self._runtime.active_subagents_capability()
        if not subagents or capability is None:
            return content
        tool_name = capability.tool_name
        names = ", ".join(f"`{info.id}`" for info in subagents)
        cue = (
            f"The user explicitly requested delegating this request to sub-agent(s) {names} "
            f"using `{tool_name}`."
        )
        return [cue, *content]

    async def _skills_meta(self) -> dict[str, object] | None:
        """The ``session/new``/``session/load`` ``_meta`` carrying the skill catalog."""
        skills = self._skills
        if skills is None:
            return None
        entries = [info.to_meta() for info in await skills.metadata()]
        return {SKILLS_META_KEY: entries} if entries else None

    async def resolve_skills(self, prompt: Sequence[PromptContentBlock]) -> tuple[SkillInfo, ...]:
        """Validate the skill references a prompt carries, or reject the prompt."""
        ids = _skill_references(prompt)
        if not ids:
            return ()
        skills = self._skills
        if skills is None:
            raise acp.RequestError.invalid_params({"reason": "this deployment exposes no skills"})
        catalog = await skills.metadata()
        by_id = {info.id: info for info in catalog}
        resolved: list[SkillInfo] = []
        for skill_id in ids:
            info = by_id.get(skill_id)
            if info is None:
                available = ", ".join(by_id) or "none"
                raise acp.RequestError.invalid_params(
                    {
                        "skill": skill_id,
                        "reason": f"unknown skill; available: {available}",
                    }
                )
            if not info.user_invocable:
                raise acp.RequestError.invalid_params(
                    {"skill": skill_id, "reason": "this skill is not user-invocable"}
                )
            resolved.append(info)
        return tuple(resolved)

    async def with_skill_instructions(
        self,
        state: SessionState[AgentDepsT],
        content: list[UserContent],
        skills: Sequence[SkillInfo],
    ) -> list[UserContent]:
        capability = self._skills
        if not skills or capability is None:
            return content
        state.invoked_skills.update(info.id for info in skills)
        injected = [
            f'<skill_content name="{info.id}">\n'
            f"{await capability.instructions(info.id)}\n"
            "</skill_content>"
            for info in skills
        ]
        return [*injected, *content]

    async def announce_skills(self, turn: _TurnState, skills: Sequence[SkillInfo]) -> None:
        """Show one completed tool call per skill the person invoked, as a transcript marker."""
        for info in skills:
            await self._runtime.send_update(
                turn,
                updates.start_tool_call(
                    tool_call_id=f"{_SKILL_TOOL_PREFIX}{info.id}",
                    title=f"Loaded skill: {info.name}",
                    kind="other",
                    status="completed",
                    raw_input={"id": info.id},
                ),
            )

    def _model_option(
        self, current_model_id: str | None
    ) -> schema.SessionConfigOptionSelect | None:
        choices = self.model_choices()
        if current_model_id is None or not choices:
            return None
        setup_message = self._model_setup_message(current_model_id, choices)
        meta: dict[str, object] = {}
        if setup_message:
            meta["hrns/prompt/setup"] = setup_message
        grouped: dict[str, list[schema.SessionConfigSelectOption]] = {}
        if self._model_resolver is not None:
            for entry in self._model_resolver.list_providers():
                grouped.setdefault(entry.provider_id, [])
        for choice in choices:
            option_meta: dict[str, object] = {}
            if choice.preferred_for_provider:
                option_meta["hrns/model/preferred"] = True
            grouped.setdefault(choice.provider_id, []).append(
                schema.SessionConfigSelectOption(
                    value=choice.model_id,
                    name=choice.name or choice.model_id,
                    field_meta=option_meta or None,
                )
            )
        return schema.SessionConfigOptionSelect(
            id=_MODEL_CONFIG_ID,
            name="Model",
            category="model",
            type="select",
            current_value=current_model_id,
            field_meta=meta or None,
            options=[
                schema.SessionConfigSelectGroup(
                    group=provider_id,
                    name=provider_id,
                    options=provider_options,
                )
                for provider_id, provider_options in grouped.items()
            ],
        )

    @staticmethod
    def _model_setup_message(model_id: str | None, choices: Sequence[ModelChoice]) -> str | None:
        return next(
            (choice.setup_message for choice in choices if choice.model_id == model_id), None
        )

    def check_prompt_setup(self) -> None:
        state = self._runtime.state
        model_id = state.model
        if model_id is None:
            if self._runtime.agent.model is None:
                raise acp.RequestError(-32600, "Set up a provider and model to send messages.")
        elif message := self._model_setup_message(model_id, self.model_choices()):
            raise acp.RequestError(-32000, message)
        try:
            self.resolver_settings(state)
        except ValueError as exc:
            raise acp.RequestError(-32602, str(exc)) from exc

    def _permissions_option(
        self, state: SessionState[AgentDepsT]
    ) -> schema.SessionConfigOptionSelect | None:
        if not self._permission_modes:
            return None
        current: PermissionMode = (
            state.permission_mode if state.permission_mode in self._permission_modes else "ask"
        )
        return schema.SessionConfigOptionSelect(
            id=_PERMISSIONS_CONFIG_ID,
            name="Permissions",
            description="Which tools run without asking for approval.",
            category="mode",
            current_value=current,
            options=[
                schema.SessionConfigSelectOption(
                    value=mode,
                    name=_PERMISSION_MODE_COPY[mode][0],
                    description=_PERMISSION_MODE_COPY[mode][1],
                )
                for mode in self._permission_modes
            ],
        )

    def reconcile_permission_mode(self, state: SessionState[AgentDepsT]) -> bool:
        """Reset a stored permission mode if this server does not allow it."""
        if state.permission_mode in self._permission_modes:
            return False
        if state.permission_mode == "ask":
            return False
        state.permission_mode = "ask"
        return True

    def config_options(self, state: SessionState[AgentDepsT]) -> ConfigOptions | None:
        """The complete config-option state ACP returns after every change.

        The model option comes first, then the resolver's setting options, then the
        server-owned permissions mode option when enabled, so clients that prioritize
        by array order surface the model selection most prominently.
        """
        options: ConfigOptions = []
        model = self._model_option(state.model)
        if model is not None:
            options.append(model)
        options.extend(self._setting_options(state))
        permissions = self._permissions_option(state)
        if permissions is not None:
            options.append(permissions)
        if state.config.code_mode_default is not None:
            options.append(
                schema.SessionConfigOptionSelect(
                    id=_CODE_MODE_CONFIG_ID,
                    name="Code Mode",
                    description="Call eligible tools from Python. Changes apply to the next turn.",
                    category="mode",
                    current_value="on" if state.code_mode else "off",
                    options=[
                        schema.SessionConfigSelectOption(value="off", name="Off"),
                        schema.SessionConfigSelectOption(value="on", name="On"),
                    ],
                )
            )
        return options or None

    def _setting_options(
        self, state: SessionState[AgentDepsT]
    ) -> list[schema.SessionConfigOptionSelect]:
        """The resolver's options for this session's model, with setting selections applied."""
        resolver = self._model_resolver
        if resolver is None or state.model is None:
            return []
        rendered: list[schema.SessionConfigOptionSelect] = []
        for option in resolver.list_options(state.model):
            values = {choice.value for choice in option.choices}
            current = state.setting_selections.get(option.id, option.default)
            if current not in values:
                current = option.default
            rendered.append(
                schema.SessionConfigOptionSelect(
                    id=option.id,
                    name=option.name,
                    description=option.description,
                    category=option.category,
                    current_value=current,
                    options=[
                        schema.SessionConfigSelectOption(
                            value=choice.value,
                            name=choice.name,
                            description=choice.description,
                            field_meta=dict(choice.meta) or None,
                        )
                        for choice in option.choices
                    ],
                    field_meta=dict(option.meta) or None,
                )
            )
        return rendered

    def _setting_option(
        self, state: SessionState[AgentDepsT], config_id: str
    ) -> SettingOption | None:
        """The resolver option with this id, if the current model advertises it."""
        resolver = self._model_resolver
        if resolver is None or state.model is None:
            return None
        return next(
            (option for option in resolver.list_options(state.model) if option.id == config_id),
            None,
        )

    def reconcile_setting_selections(self, state: SessionState[AgentDepsT]) -> bool:
        """Drop setting selections the session's current model no longer offers.

        A model switch or a provider reroute can remove a value. Dropping it makes the
        option fall back to its default instead of sending a setting the resolver refuses.
        """
        resolver = self._model_resolver
        if resolver is None or state.model is None:
            return False
        advertised = {
            option.id: {choice.value for choice in option.choices}
            for option in resolver.list_options(state.model)
        }
        changed = False
        for config_id in list(state.setting_selections):
            if state.setting_selections[config_id] not in advertised.get(config_id, set[str]()):
                del state.setting_selections[config_id]
                changed = True
        return changed

    def resolver_settings(self, state: SessionState[AgentDepsT]) -> ModelSettings:
        """The settings delta the session's setting selections currently imply."""
        resolver = self._model_resolver
        if resolver is None or state.model is None:
            return ModelSettings()
        return resolver.resolve_settings(state.model, dict(state.setting_selections))

    def run_settings(
        self, state: SessionState[AgentDepsT], resolved: ResolvedModel | None
    ) -> Callable[[RunContext[AgentDepsT]], ModelSettings]:
        """Model settings resolved before every request, so a change lands mid-turn.

        Pydantic AI resolves a callable ``model_settings`` layer once per model request.
        Reading the session's live setting selections here is what makes ``session/set_config_option``
        apply to the next request of a running turn instead of only the next turn; the
        model's routing settings stay the base, so the client cannot drop them.
        """
        base = resolved.settings if resolved is not None else None
        resolver = self._model_resolver
        model_id = state.model
        if resolver is None or model_id is None:
            return lambda _run_context: base or ModelSettings()
        initial_options = tuple(resolver.list_options(model_id))
        selected = self.resolver_settings(state)

        def settings(_run_context: RunContext[AgentDepsT]) -> ModelSettings:
            nonlocal selected
            # The run still holds its original model if the session changes routes.
            if (
                state.model == model_id
                and tuple(resolver.list_options(model_id)) == initial_options
            ):
                selected = self.resolver_settings(state)
            return merge_settings(base, selected) or ModelSettings()

        return settings

    def reconcile_model(self, state: SessionState[AgentDepsT]) -> bool:
        if self._model_resolver is None:
            return False
        choices = self.model_choices()
        if any(choice.model_id == state.model for choice in choices):
            return False
        next_model = choices[0].model_id if choices else None
        if state.model == next_model:
            return False
        state.setting_selections.clear()
        state.model = next_model
        return True

    async def push_option_changes(self, before: ConfigOptions | None) -> None:
        state = self._runtime.state
        model_changed = self.reconcile_model(state)
        settings_changed = self.reconcile_setting_selections(state)
        if model_changed or settings_changed:
            await self._runtime.persist(state)
        after = self.config_options(state)
        if after != before:
            update: SessionUpdate = schema.ConfigOptionUpdate(config_options=after or [])
            await self._runtime.deliver_update(update)

    def resolve_run_model(self, state: SessionState[AgentDepsT]) -> ResolvedModel | None:
        model_id = state.model
        if model_id is None:
            return None
        resolver = self._model_resolver
        if resolver is None:
            return ResolvedModel(model=model_id)
        try:
            return resolver.resolve(model_id, dict(state.setting_selections))
        except ProviderDisabled as exc:
            raise acp.RequestError.invalid_params(
                {"model_id": model_id, "reason": str(exc)}
            ) from exc
        except ModelSetupError as exc:
            raise acp.RequestError(-32602, str(exc)) from exc

    async def ensure_model_ready(self, model_id: str | None) -> None:
        """Let an in-flight catalog refresh finish before resolving an uncached model."""
        if model_id is None or self._model_resolver is None:
            return
        ensure_ready = getattr(self._model_resolver, "ensure_model_ready", None)
        if callable(ensure_ready):
            result = ensure_ready(model_id)
            if isawaitable(result):
                await result

    async def set_config_option(
        self,
        config_id: str,
        session_id: str,
        value: str | bool,
        *,
        remember_model: Callable[[str], Awaitable[None]] | None = None,
    ) -> schema.SetSessionConfigOptionResponse:
        """Change the session's model or one of the resolver's settings.

        The advertised options are the contract: a value outside them is rejected rather
        than clamped. The response carries the complete option state because a model switch
        can change which settings exist and which values they offer.
        """
        state = self._runtime.state if session_id == self._runtime.state.session_id else None
        if state is None:
            raise acp.RequestError.invalid_params({"session_id": session_id})
        if not isinstance(value, str):
            raise acp.RequestError.invalid_params(
                {"config_id": config_id, "reason": "only select options are supported"}
            )
        if config_id == _MODEL_CONFIG_ID:
            if value not in {choice.model_id for choice in self.model_choices()}:
                raise acp.RequestError.invalid_params(
                    {"model_id": value, "reason": "not an advertised model"}
                )
            if remember_model is not None:
                await remember_model(value)
            if state.model != value:
                state.setting_selections.clear()
            state.model = value
            self.reconcile_setting_selections(state)
        elif config_id == _PERMISSIONS_CONFIG_ID:
            if not self._permission_modes:
                raise acp.RequestError(
                    -32602,
                    "Config option 'permissions' is not available on this server.",
                )
            matched = next((mode for mode in self._permission_modes if mode == value), None)
            if matched is None:
                choices = ", ".join(self._permission_modes)
                raise acp.RequestError(
                    -32602,
                    f"Permissions {value!r} is unsupported. Choose {choices}.",
                )
            state.permission_mode = matched
        elif config_id == _CODE_MODE_CONFIG_ID:
            if state.config.code_mode_default is None or value not in {"on", "off"}:
                raise acp.RequestError.invalid_params({"config_id": config_id, "value": value})
            state.code_mode = value == "on"
        else:
            option = self._setting_option(state, config_id)
            model = state.model
            if option is None or model is None:
                raise acp.RequestError(
                    -32602,
                    f"Config option {config_id!r} cannot be set to {value!r} for {model!r}.",
                )
            if value not in {choice.value for choice in option.choices}:
                choices = ", ".join(choice.value for choice in option.choices)
                raise acp.RequestError(
                    -32602,
                    f"{option.name} {value!r} is unsupported for {model!r}. Choose {choices}.",
                )
            candidate = {**state.setting_selections, config_id: value}
            resolver = self._model_resolver
            assert resolver is not None  # _setting_option only returns options from it
            try:
                # Validate combinations of otherwise advertised values.
                resolver.resolve_settings(model, candidate)
            except ValueError as exc:
                raise acp.RequestError(-32602, str(exc), {"config_id": config_id}) from exc
            state.setting_selections = candidate
        self._runtime.events.clear_usage_estimate()
        await self._runtime.persist(state)
        options = self.config_options(state)
        return schema.SetSessionConfigOptionResponse(config_options=options or [])
