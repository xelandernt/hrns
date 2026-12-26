"""The one configuration document shared by the client and server.

Both programs read the same file. Sections name their owner: ``[profile.<name>]`` and
``[tui]``, and ``[mcp]`` belong to the client, while ``provider``/``model``, ``[providers.<name>]``,
``[model_settings]`` and ``store`` belong to the runtime.
A single pydantic-settings model parses the whole document, so a typo in any section
fails the same way wherever it is read.

Precedence, highest first: constructor arguments, ``HRNS_*`` environment
variables, the user file ``config.toml`` in the platform config directory, then
defaults. ``--config PATH`` (or ``HRNS_CONFIG_FILE``) selects a different file.

Providers are named entries: ``[providers.<name>]`` holds how to reach one provider, and
``provider``/``model`` at the top level say which entry and model are active. Two entries
may use the same Pydantic AI provider id, so ``openai-work`` and ``openai-home`` can hold
different endpoints and keys.
"""

from __future__ import annotations

import contextlib
import os
import tempfile
import tomllib
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any, Literal, get_args
from urllib.parse import urlsplit

import tomli_w
from platformdirs import user_config_path, user_data_path
from pydantic import BaseModel, ConfigDict, Field, SecretStr, field_validator, model_validator
from pydantic_settings import BaseSettings, SettingsConfigDict, TomlConfigSettingsSource

from .mcp import McpSettings

#: Selectable reasoning efforts, weakest first.
EffortLevel = Literal["minimal", "low", "medium", "high", "xhigh", "max"]

THINKING_LEVELS: tuple[EffortLevel, ...] = get_args(EffortLevel)

#: TUI/ACP spelling for "do not set thinking; use the provider default".
EFFORT_DEFAULT = "default"

#: TUI/ACP spelling for ``thinking=False`` (disable reasoning).
EFFORT_OFF = "off"

#: Provider ids passed to Pydantic AI; ``gateway/`` names carry a slash.
PROVIDER_ID_PATTERN = r"^[A-Za-z0-9][A-Za-z0-9._/-]*$"

#: Entry names prefix a ``name:model`` session id, so no colon and no slash.
PROVIDER_NAME_PATTERN = r"^[A-Za-z0-9][A-Za-z0-9._-]*$"

#: The user document, in the platform config directory.
CONFIG_FILE_NAME = "config.toml"

#: Environment variable that selects the configuration document.
CONFIG_ENV_VAR = "HRNS_CONFIG_FILE"

#: What this terminal offers the agent: filesystem reads, writes, and commands.
ClientIoMode = Literal["off", "read", "all"]

#: How tool approvals are answered without asking.
PermissionMode = Literal["ask", "reads", "all"]

#: Status-bar labels for the permission modes; the stored value is the mode itself.
PERMISSION_MODES: tuple[PermissionMode, ...] = ("ask", "reads", "all")

#: Identity of the built-in runtime; every other identity is a profile name.
BUILTIN_CONNECTION = "builtin"


class ProviderNameError(ValueError):
    """A provider entry name that cannot prefix a session model id."""


def default_config_path() -> Path:
    """The user document: every setting in one file, in the platform config directory."""
    return user_config_path("hrns") / CONFIG_FILE_NAME


def write_config_document(target: Path, payload: Mapping[str, object]) -> None:
    """Replace a TOML document atomically."""
    target.parent.mkdir(parents=True, exist_ok=True)
    text = tomli_w.dumps(payload)
    tomllib.loads(text)
    with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as stream:
        temporary = Path(stream.name)
        try:
            stream.write(text.encode())
            stream.close()
            temporary.replace(target)
        finally:
            temporary.unlink(missing_ok=True)


def check_provider_name(name: str) -> str:
    """Return a usable entry name, or raise with the reason it is not one."""
    import re

    value = name.strip()
    if not value:
        raise ProviderNameError("A provider name is required.")
    if not re.fullmatch(PROVIDER_NAME_PATTERN, value):
        raise ProviderNameError(
            "A provider name may only contain letters, digits, dots, hyphens and "
            "underscores, and must start with a letter or digit."
        )
    return value


class Profile(BaseModel):
    """One saved connection: how to start or reach an ACP agent.

    ``stdio`` profiles launch ``command``/``args`` as a subprocess; ``server`` profiles
    connect to ``url``. Fields the transport does not use are ignored, so switching a
    profile between the two keeps its text intact.
    """

    model_config = ConfigDict(extra="allow", str_strip_whitespace=True)

    #: The ``[profile.<name>]`` key; TOML owns it, so it is never written as a field.
    name: str = Field(default="", exclude=True)

    transport: Literal["stdio", "server"] = "stdio"
    command: str = ""
    args: list[str] = Field(default_factory=list)
    cwd: str = ""
    env: dict[str, str] = Field(default_factory=dict)
    url: str = ""
    agent: str = ""
    token: str = ""
    remote_cwd: str = ""
    auth_method: str = ""
    client_io: ClientIoMode | None = None
    default: bool = False
    notes: str = ""
    model_options: dict[str, dict[str, str]] = Field(default_factory=dict)

    @property
    def is_remote(self) -> bool:
        return self.transport == "server"

    def describe_location(self) -> str:
        if self.is_remote:
            return f"{self.url or 'no url'}" + (f" · {self.agent}" if self.agent else "")
        command = " ".join([self.command, *self.args]) if self.command else "(command unspecified)"
        where = f" in {self.cwd}" if self.cwd else ""
        return f"{command}{where}"


ThemeName = Literal["dark", "light"]


class LastSession(BaseModel):
    """The session a remote connection had open last, and the workspace it lives in."""

    model_config = ConfigDict(extra="allow")

    session: str
    cwd: str


class TuiSettings(BaseModel):
    """Terminal preferences; the client owns this section and saves it as it changes."""

    model_config = ConfigDict(extra="allow")

    theme: ThemeName = "dark"
    client_io: ClientIoMode = "all"
    last_connection: str = ""
    #: Keyed by saved remote profile name; the terminal writes it.
    last_sessions: dict[str, LastSession] = Field(default_factory=dict)
    sidebar: bool = False
    sidebar_width: int = Field(default=0, ge=0, le=65535)
    show_thoughts: bool = True
    details: Literal["on", "less", "off"] = "off"
    terminal_title: bool = True
    respond_to_shell_commands: bool = True


class ThinkingSettings(BaseModel):
    """The reasoning efforts this deployment offers, and whether ``off`` is one.

    This is a policy, not a capability probe: the built-in agent intersects it with the
    model's provider capabilities, so a level the model cannot use is not advertised even when listed
    here. An empty ``levels`` removes the reasoning-effort option entirely.
    """

    model_config = ConfigDict(extra="allow")

    levels: tuple[EffortLevel, ...] = THINKING_LEVELS
    allow_off: bool = Field(
        default=True,
        description="Offer 'off' for models that allow reasoning to be disabled.",
    )

    @field_validator("levels")
    @classmethod
    def validate_levels(cls, value: tuple[EffortLevel, ...]) -> tuple[EffortLevel, ...]:
        """Keep the declared order and drop duplicates; clients show the list as given."""
        return tuple(dict.fromkeys(value))


class WorkspaceSettings(BaseModel):
    """Environment inheritance for commands on the hrns host."""

    model_config = ConfigDict(extra="allow", hide_input_in_errors=True)

    inherit_env: tuple[str, ...] | None = Field(
        default=None,
        description=(
            "Exact environment variable names to inherit in addition to the platform's startup "
            "variables. Omit to inherit the full hrns process environment; use [] for startup "
            "variables only."
        ),
    )

    @field_validator("inherit_env")
    @classmethod
    def validate_inherit_env(cls, value: tuple[str, ...] | None) -> tuple[str, ...] | None:
        if value is not None and any(
            not name.strip() or "=" in name or "\0" in name for name in value
        ):
            raise ValueError(
                "inherit_env must contain variable names, not assignments or empty strings."
            )
        return value


class SkillsSettings(BaseModel):
    """Agent Skills: where they come from and which ones this deployment exposes.

    The defaults need no configuration: ``<cwd>/.agents/skills`` and
    ``~/.agents/skills`` are read when they exist. ``paths`` adds libraries that win
    over both, so a deployment can point at a shared directory; a path that does not
    exist is a configuration error rather than a silent omission.
    """

    model_config = ConfigDict(extra="allow")

    enabled: bool = Field(
        default=True,
        description="Expose Agent Skills to the agent and to host-side invocation.",
    )
    paths: list[str] = Field(
        default_factory=list,
        description=(
            "Skill libraries to read before the default ones. Relative paths resolve "
            "against the working directory; `~` is expanded."
        ),
    )
    include: list[str] = Field(
        default_factory=list,
        description="Exact skill names to expose. Empty exposes every discovered skill.",
    )
    exclude: list[str] = Field(
        default_factory=list,
        description="Exact skill names to hide. Cannot be used together with include.",
    )

    @field_validator("paths")
    @classmethod
    def validate_paths(cls, value: list[str]) -> list[str]:
        cleaned: list[str] = []
        for item in value:
            path = item.strip()
            if not path:
                raise ValueError("A skill library path cannot be empty.")
            cleaned.append(path)
        return list(dict.fromkeys(cleaned))

    @model_validator(mode="after")
    def validate_selection(self) -> SkillsSettings:
        """`include` and `exclude` are alternatives, not layers; pick one."""
        if self.include and self.exclude:
            raise ValueError("skills: use include or exclude, not both.")
        return self


class SubAgentsSettings(BaseModel):
    """Subagent delegation and disk-defined role discovery.

    The defaults need no configuration: ``delegate_task`` is enabled with the running
    agent (``self``) plus definitions discovered from ``.agents/agents``,
    ``.claude/agents``, and ``.codex/agents`` under the session workspace and ``~``.
    ``paths`` adds directories that win over the defaults; a configured path that does
    not exist is an error rather than a silent omission.
    """

    model_config = ConfigDict(extra="allow")

    enabled: bool = Field(
        default=True,
        description="Enable subagent delegation (`delegate_task`) and disk role discovery.",
    )
    paths: list[str] = Field(
        default_factory=list,
        description=(
            "Subagent definition directories to read before the default ones. Relative paths "
            "resolve against the session working directory; `~` is expanded."
        ),
    )

    @field_validator("paths")
    @classmethod
    def validate_paths(cls, value: list[str]) -> list[str]:
        cleaned: list[str] = []
        for item in value:
            path = item.strip()
            if not path:
                raise ValueError("A subagent directory path cannot be empty.")
            cleaned.append(path)
        return list(dict.fromkeys(cleaned))


class ProviderEntry(BaseModel):
    """One configured provider: how to reach it and which models it offers."""

    model_config = ConfigDict(extra="allow")

    type: str = Field(
        default="",
        description=(
            "Pydantic AI provider id. Empty reuses the entry name, so an entry called "
            "deepseek reaches the deepseek provider."
        ),
    )
    base_url: str = ""
    api_key_env: str = Field(default="", pattern=r"^([A-Za-z_][A-Za-z0-9_]*)?$")
    copilot_client_id: str = Field(
        default="",
        pattern=r"^([A-Za-z0-9._-]+)?$",
        description=(
            "GitHub OAuth app used for the Copilot device login. Empty means GitHub "
            "Copilot's public client, which is the only kind GitHub grants the current "
            "model catalog to."
        ),
    )
    custom_models: list[str] = Field(
        default_factory=list,
        description="Model ids to offer besides the catalog's, for this entry only.",
    )
    options: dict[str, Any] = Field(
        default_factory=dict,
        description="Extra keyword arguments passed to the provider's constructor.",
    )

    @field_validator("type")
    @classmethod
    def validate_type(cls, value: str) -> str:
        import re

        value = value.strip()
        if value and not re.fullmatch(PROVIDER_ID_PATTERN, value):
            raise ValueError("A provider id may only contain letters, digits and . _ / -")
        return value

    @field_validator("base_url")
    @classmethod
    def validate_base_url(cls, value: str) -> str:
        if value:
            url = urlsplit(value)
            if url.scheme not in {"http", "https"} or not url.hostname:
                raise ValueError("base_url must be an http(s) URL")
            if url.username or url.password or url.query or url.fragment:
                raise ValueError("base_url must not contain credentials, query, or fragment")
        return value

    @field_validator("custom_models")
    @classmethod
    def validate_custom_models(cls, value: list[str]) -> list[str]:
        cleaned: list[str] = []
        for item in value:
            model = item.strip()
            if not model:
                continue
            cleaned.append(model)
        return list(dict.fromkeys(cleaned))

    def provider_id(self, name: str) -> str:
        """The Pydantic AI provider id this entry instantiates."""
        return self.type or name


class HrnsConfig(BaseSettings):
    """The whole document: client sections and runtime sections, one schema.

    Environment overrides use the ``HRNS_`` prefix (``HRNS_PROVIDER``,
    ``HRNS_MODEL``, ``HRNS_CONFIG_FILE``). ``HRNS_STORE`` is shared by every entry point.
    """

    model_config = SettingsConfigDict(
        env_prefix="HRNS_",
        env_nested_delimiter="__",
        extra="allow",
        hide_input_in_errors=True,
        str_strip_whitespace=True,
    )

    #: The document to read and write; ``None`` on an instance means "env only".
    config_file: Path | None = Field(default=None, exclude=True)

    # ------------------------------------------------------------- client

    profile: dict[str, Profile] = Field(
        default_factory=dict,
        description="Saved connections, each named by its table key.",
    )
    tui: TuiSettings = Field(
        default_factory=TuiSettings,
        description="Terminal preferences.",
    )
    local_model_options: dict[str, dict[str, str]] = Field(default_factory=dict)

    # ------------------------------------------------------------ runtime

    provider: str = Field(
        default="",
        pattern=r"^([A-Za-z0-9][A-Za-z0-9._-]*)?$",
        description="Name of the active provider entry.",
    )
    model: str = ""
    code_mode: bool = Field(default=False, description="Start new sessions in Code Mode.")
    providers: dict[str, ProviderEntry] = Field(
        default_factory=dict,
        description="Named provider entries; names are unique and colon-free.",
    )
    api_key: SecretStr | None = Field(default=None, exclude=True, repr=False)
    model_settings: dict[str, Any] = Field(default_factory=dict)
    thinking: ThinkingSettings = Field(
        default_factory=ThinkingSettings,
        description="Reasoning-effort policy for ACP sessions.",
    )
    mcp: McpSettings = Field(default_factory=McpSettings)
    workspace: WorkspaceSettings = Field(default_factory=WorkspaceSettings)
    skills: SkillsSettings = Field(
        default_factory=SkillsSettings,
        description="Agent Skills: discovery libraries and selection.",
    )
    subagents: SubAgentsSettings = Field(
        default_factory=SubAgentsSettings,
        description="Subagent delegation and disk-defined custom roles.",
    )
    store: Path = Field(default_factory=lambda: user_data_path("hrns") / "local-sessions.db")

    @field_validator("providers")
    @classmethod
    def validate_provider_names(cls, value: dict[str, ProviderEntry]) -> dict[str, ProviderEntry]:
        for name in value:
            check_provider_name(name)
        return value

    @field_validator("profile")
    @classmethod
    def validate_profile_names(cls, value: dict[str, Profile]) -> dict[str, Profile]:
        """The table key is the profile's name; the field mirrors it for callers."""
        for name, profile in value.items():
            if not name.strip():
                raise ValueError("A profile name cannot be empty")
            profile.name = name
        return value

    @model_validator(mode="after")
    def adopt_env_provider(self) -> HrnsConfig:
        """An env-selected provider id becomes an implicit entry.

        ``HRNS_PROVIDER=deepseek`` with ``DEEPSEEK_API_KEY`` in the environment is
        the headless setup and carries no ``[providers]`` table, so the selection is
        promoted to an entry with no endpoint or key of its own; the provider reads its
        own variables.
        """
        if self.provider and self.provider not in self.providers:
            self.providers = {**self.providers, self.provider: ProviderEntry()}
        return self

    # ------------------------------------------------------------- loading

    @classmethod
    def settings_customise_sources(
        cls,
        settings_cls,
        init_settings,
        env_settings,
        dotenv_settings,
        file_secret_settings,
    ):
        init_kwargs = init_settings.init_kwargs
        if "config_file" in init_kwargs and init_kwargs["config_file"] is None:
            # ``hrns agent --env-only``: no document at all.
            return init_settings, env_settings
        explicit = init_kwargs.get("config_file") or env_settings().get("config_file")
        if explicit:
            # A selected file is a contract: typos must not silently use defaults.
            path = Path(explicit).expanduser()
            if not path.is_file():
                raise ValueError(f"Configuration file does not exist: {path}")
        else:
            path = default_config_path()
            if not path.is_file():
                return init_settings, env_settings
        source = TomlConfigSettingsSource(settings_cls, path)
        payload = source()
        if "config_file" in payload:
            raise ValueError(
                f"{path}: select the document with --config or {CONFIG_ENV_VAR}, "
                "not with a config_file key."
            )
        if "api_key" in payload:
            raise ValueError(
                f"{path}: use api_key_env in the document, or HRNS_API_KEY in the environment."
            )
        return init_settings, env_settings, source

    # ------------------------------------------------------------- saving

    @property
    def path(self) -> Path:
        """The file ``save()`` writes: the selected one, else the user document."""
        return (self.config_file or default_config_path()).expanduser().absolute()

    def save(self, path: Path | None = None) -> Path:
        """Write the document atomically, leaving defaults and secrets out.

        ``path`` defaults to the file this instance was read from, then to the user
        document. Values equal to their defaults are omitted, so the file reads like one
        written by hand and a future default change reaches existing files.
        """
        target = path.expanduser().absolute() if path is not None else self.path
        payload = self.model_dump(
            mode="json",
            exclude={"config_file", "api_key"},
            exclude_defaults=True,
        )
        write_config_document(target, payload)
        return target

    # ---------------------------------------------------------- providers

    def entry(self, name: str | None = None) -> ProviderEntry | None:
        """The named entry, defaulting to the active one; ``None`` when unknown."""
        return self.providers.get(name if name is not None else self.provider)

    def require_entry(self, name: str | None = None) -> ProviderEntry:
        selected = name if name is not None else self.provider
        entry = self.providers.get(selected)
        if entry is None:
            raise ValueError(
                f"Provider {selected!r} is not configured. Add it with /providers in the "
                f"terminal or under [providers.<name>] in {CONFIG_FILE_NAME}."
            )
        return entry

    def provider_id(self, name: str | None = None) -> str:
        """The Pydantic AI provider id for an entry, or the name when it is unknown."""
        selected = name if name is not None else self.provider
        entry = self.providers.get(selected)
        return entry.provider_id(selected) if entry is not None else selected

    def provider_ids(self) -> dict[str, str]:
        """Entry name -> Pydantic AI provider id."""
        return {name: entry.provider_id(name) for name, entry in self.providers.items()}

    def models_for(
        self, name: str, catalog: Mapping[str, Sequence[str]] | None = None
    ) -> tuple[str, ...]:
        """Catalog model ids for an entry followed by the ids it adds itself."""
        entry = self.providers.get(name)
        known = tuple(catalog.get(self.provider_id(name), ())) if catalog else ()
        custom = tuple(entry.custom_models) if entry is not None else ()
        return tuple(dict.fromkeys([*known, *custom]))

    def model_targets(self, catalog: Mapping[str, Sequence[str]] | None = None) -> tuple[str, ...]:
        """Every ``name:model`` id the configured entries can serve."""
        targets = [
            f"{name}:{model}" for name in self.providers for model in self.models_for(name, catalog)
        ]
        return tuple(dict.fromkeys(targets))

    def active_target(self) -> str:
        """The ``name:model`` id of the current selection."""
        return f"{self.provider}:{self.model}"

    def require_model(self) -> None:
        if not self.provider or self.provider not in self.providers:
            raise ValueError(
                "No provider is configured. Add one with /providers in the terminal "
                f"or under [providers.<name>] in {CONFIG_FILE_NAME}."
            )
        if not self.model:
            raise ValueError(
                "Configure a model with /models in the terminal or set model in "
                f"{CONFIG_FILE_NAME}."
            )

    # ------------------------------------------------------------ profiles

    def get_profile(self, name: str) -> Profile:
        try:
            return self.profile[name]
        except KeyError as exc:
            available = ", ".join(sorted(self.profile)) or "(none saved)"
            raise KeyError(f"No profile named '{name}'. Saved profiles: {available}") from exc

    def default_profile(self) -> Profile | None:
        """The profile marked default, or the only one; ``None`` when ambiguous."""
        for profile in self.profile.values():
            if profile.default:
                return profile
        if len(self.profile) == 1:
            return next(iter(self.profile.values()))
        return None

    @property
    def last_connection(self) -> str:
        """Identity of the connection the terminal reopened last, if any."""
        return self.tui.last_connection

    def connection_identity(self, profile: Profile) -> str | None:
        """How the terminal remembers a connection: a profile name or ``builtin``.

        An ad-hoc profile assembled on the command line belongs to no file, so it is
        not remembered at all; there would be nothing to reopen.
        """
        if profile.name in self.profile:
            return profile.name
        return BUILTIN_CONNECTION if is_builtin_hrns(profile) else None

    def remember_connection(self, identity: str | None) -> None:
        """Persist the connection to reopen next time; a preference never costs a session."""
        if not identity or identity == self.last_connection:
            return
        self.tui.last_connection = identity
        with contextlib.suppress(Exception):
            self.save()

    def forget_connection(self) -> None:
        """Drop the remembered connection, so a stale identity stops failing at launch."""
        if not self.tui.last_connection:
            return
        self.tui.last_connection = ""
        with contextlib.suppress(Exception):
            self.save()

    # --------------------------------------------------------- credentials

    def resolved_api_key(self, name: str | None = None) -> str | None:
        """The key for an entry, from the environment or ``HRNS_API_KEY``."""
        selected = name if name is not None else self.provider
        if self.api_key is not None and selected == self.provider:
            return self.api_key.get_secret_value()
        entry = self.providers.get(selected)
        if entry is not None and entry.api_key_env:
            value = os.environ.get(entry.api_key_env)
            if not value:
                raise ValueError(f"API key environment variable {entry.api_key_env} is not set.")
            return value
        return None


def is_builtin_hrns(profile: Profile | None) -> bool:
    """Whether a profile launches this installation's built-in agent.

    The client launches ``sys.executable -m hrns.server.runtime``; a saved profile may
    instead name the ``hrns agent`` subcommand. Compare argv rather than the command
    path, which is the resolved interpreter for the built-in target.
    """
    if profile is None:
        return False
    args = profile.args
    if Path(profile.command).name in {"hrns", "hrns.exe"} and args[:1] == ["agent"]:
        return True
    return args[:2] == ["-m", "hrns.server.runtime"]
