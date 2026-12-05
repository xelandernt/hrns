import tomllib
from pathlib import Path
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field, HttpUrl, ValidationError

DIRECTORY = Path(__file__).resolve().parent
Version = Annotated[str, Field(pattern=r"^[0-9]+\.[0-9]+\.[0-9]+$")]
SampleId = Annotated[str, Field(pattern=r"^[a-zA-Z0-9_.-]+__[a-zA-Z0-9_.-]+-[0-9]+$")]
EnvName = Annotated[str, Field(pattern=r"^[A-Za-z_][A-Za-z0-9_]*$")]
EnvValue = Annotated[str, Field(pattern=r"^[^\x00]*$")]


class ConfigSection(BaseModel):
    model_config = ConfigDict(extra="forbid", hide_input_in_errors=True)


class ModelConfig(ConfigSection):
    name: str = Field(pattern=r"^openai/[a-zA-Z0-9_.:-]+$")
    endpoint: HttpUrl = Field(default="https://api.openai.com/v1", validate_default=True)
    reasoning_effort: Literal["none", "minimal", "low", "medium", "high", "xhigh", "max"]


class RunConfig(ConfigSection):
    sample_ids: list[SampleId] = Field(min_length=1)
    epochs: int = Field(default=1, ge=1)
    time_limit: int = Field(gt=0)
    token_limit: int = Field(gt=0)
    max_samples: int = Field(default=1, ge=1)


class Versions(ConfigSection):
    codex: Version
    opencode: Version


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
    if config.model.endpoint.username or config.model.endpoint.password:
        raise SystemExit("Put the endpoint credentials in [env] in benchmark/config.toml.")
    if len(set(config.run.sample_ids)) != len(config.run.sample_ids):
        raise SystemExit("List each SWE-bench sample ID only once. Use epochs for repeats.")

    if not config.env.get("OPENAI_API_KEY", "").strip():
        raise SystemExit("Set OPENAI_API_KEY under [env] in benchmark/config.toml.")
    return config
