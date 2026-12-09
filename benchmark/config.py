import tomllib
from pathlib import Path
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field, HttpUrl, ValidationError

DIRECTORY = Path(__file__).resolve().parent
CodexVersion = Annotated[str, Field(pattern=r"^(auto|latest|[0-9]+\.[0-9]+\.[0-9]+)$")]
OpencodeVersion = Annotated[str, Field(pattern=r"^(auto|stable|latest|[0-9]+\.[0-9]+\.[0-9]+)$")]
HrnsTarget = Annotated[
    str,
    Field(
        pattern=r"^(latest|local|[0-9]+\.[0-9]+\.[0-9]+([a-zA-Z0-9.+_-]*)?|[0-9a-fA-F]{7,40})$",
    ),
]
SampleId = Annotated[str, Field(pattern=r"^[a-zA-Z0-9_.-]+__[a-zA-Z0-9_.-]+-[0-9]+$")]
RunName = Annotated[str, Field(pattern=r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$")]
EnvName = Annotated[str, Field(pattern=r"^[A-Za-z_][A-Za-z0-9_]*$")]
EnvValue = Annotated[str, Field(pattern=r"^[^\x00]*$")]

PROVIDER_DEFAULTS: dict[str, tuple[str, str]] = {
    "openai": ("https://api.openai.com/v1", "OPENAI_API_KEY"),
    "deepseek": ("https://api.deepseek.com", "DEEPSEEK_API_KEY"),
}


class ConfigSection(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)


class ModelConfig(ConfigSection):
    name: str = Field(pattern=r"^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.:/-]+$")
    endpoint: HttpUrl | None = None
    reasoning_effort: Literal["none", "minimal", "low", "medium", "high", "xhigh", "max"] | None = (
        None
    )
    opencode_model: str | None = Field(
        default=None,
        pattern=r"^[a-zA-Z0-9_-]+/[a-zA-Z0-9_.:/-]+$",
    )

    @property
    def provider(self) -> str:
        return self.name.split("/", 1)[0]

    @property
    def slug(self) -> str:
        return self.name.split("/", 1)[1]

    @property
    def resolved_endpoint(self) -> str | None:
        if self.endpoint is not None:
            return str(self.endpoint).rstrip("/")
        default = PROVIDER_DEFAULTS.get(self.provider)
        return default[0] if default is not None else None

    @property
    def resolved_opencode_model(self) -> str:
        if self.opencode_model is not None:
            return self.opencode_model
        if self.provider == "openai":
            return self.name
        # OpenCode validates model IDs against its built-in models.dev catalog before
        # sending requests to Inspect's local bridge, which intercepts all traffic and
        # forwards it to the configured Inspect model.
        return "openai/gpt-5.2"


class RunConfig(ConfigSection):
    run_name: RunName | None = None
    sample_ids: list[SampleId] | None = Field(default=None, min_length=1)
    batch_size: int | None = Field(default=None, ge=1)
    cleanup_docker_after_batch: bool = True
    epochs: int = Field(default=1, ge=1)
    time_limit: int = Field(gt=0)
    token_limit: int = Field(gt=0)
    message_limit: int | None = Field(default=None, gt=0)
    max_samples: int = Field(default=2, ge=1)
    max_tasks: int = Field(default=4, ge=1)
    max_sandboxes: int | None = Field(default=6, ge=1)


class Versions(ConfigSection):
    hrns: HrnsTarget = "latest"
    hrns_repo: HttpUrl = Field(
        default="https://github.com/xelandernt/hrns.git",
        validate_default=True,
    )
    codex: CodexVersion = "latest"
    opencode: OpencodeVersion = "latest"


class BenchmarkConfig(ConfigSection):
    model: ModelConfig
    run: RunConfig
    versions: Versions
    env: dict[EnvName, EnvValue] = Field(exclude=True, repr=False)


def load_config() -> BenchmarkConfig:
    path = DIRECTORY / "config.toml"
    if not path.is_file():
        raise SystemExit(
            "Copy benchmark/config.example.toml to benchmark/config.toml and configure it."
        )
    try:
        with path.open("rb") as file:
            config = BenchmarkConfig.model_validate(tomllib.load(file))
    except (OSError, tomllib.TOMLDecodeError, ValidationError) as error:
        raise SystemExit(f"Invalid benchmark/config.toml: {error}") from None
    if config.model.endpoint and (config.model.endpoint.username or config.model.endpoint.password):
        raise SystemExit("Put the endpoint credentials in [env] in benchmark/config.toml.")
    if config.versions.hrns_repo.username or config.versions.hrns_repo.password:
        raise SystemExit("Do not put credentials in versions.hrns_repo.")
    if config.run.sample_ids is not None and len(set(config.run.sample_ids)) != len(
        config.run.sample_ids
    ):
        raise SystemExit("List each SWE-bench sample ID only once. Use epochs for repeats.")

    default_provider = PROVIDER_DEFAULTS.get(config.model.provider)
    if default_provider is not None:
        required_key = default_provider[1]
        if not config.env.get(required_key, "").strip():
            raise SystemExit(f"Set {required_key} under [env] in benchmark/config.toml.")
    return config
