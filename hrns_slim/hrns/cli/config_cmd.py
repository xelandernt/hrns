"""``hrns config`` subcommand handlers."""

from __future__ import annotations

import json
import os
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Annotated

import tomli_w
from cyclopts import Parameter
from pydantic import ValidationError

from ..shared.config import CONFIG_ENV_VAR, KEYRING_SERVICE, HrnsConfig, default_config_path
from ..shared.config.credentials import provider_credential_account, secret_ref, stored_secret
from ..shared.errors import HrnsClientError
from ..shared.exit_codes import EXIT_OK
from .common import ConfigOption, _config, _namespace


@dataclass(frozen=True)
class _ConfigSource:
    path: Path
    kind: str
    exists: bool


@dataclass(frozen=True)
class _LoadedConfig:
    source: _ConfigSource
    settings: HrnsConfig | None
    raw_document: dict[str, object] | None
    raw_text: str | None
    error: str | None


_SECRET_KEY = re.compile(r"(?i)(^|_)(api[_-]?key|token|secret|password|authorization|cookie)$")


def _redact(value: object, key: str = "") -> object:
    """Hide literal secrets while keeping ``env:``/``keyring:`` references visible."""
    if isinstance(value, dict):
        return {item: _redact(child, item) for item, child in value.items()}
    if isinstance(value, list):
        return [_redact(child, key) for child in value]
    if isinstance(value, str) and _SECRET_KEY.search(key.lower().replace("-", "_")):
        if value.startswith(("env:", "keyring:")) or "{env:" in value:
            return value
        return "***"
    return value


def _drop_none(value: object) -> object:
    """TOML has no null; drop absent optional fields before rendering."""
    if isinstance(value, dict):
        return {item: _drop_none(child) for item, child in value.items() if child is not None}
    if isinstance(value, list):
        return [_drop_none(child) for child in value if child is not None]
    return value


def _resolve_config_source(explicit: Path | None) -> _ConfigSource:
    """Resolve the configuration source path without parsing the file."""
    if explicit is not None:
        path = explicit.expanduser().absolute()
        return _ConfigSource(path=path, kind="selected", exists=path.is_file())
    env_value = os.environ.get(CONFIG_ENV_VAR, "").strip()
    if env_value:
        path = Path(env_value).expanduser().absolute()
        return _ConfigSource(path=path, kind="environment", exists=path.is_file())
    path = default_config_path().expanduser().absolute()
    return _ConfigSource(path=path, kind="user", exists=path.is_file())


_RAW_ASSIGNMENT = re.compile(
    r"""(?P<key>(?:"[^"]*"|'[^']*'|[A-Za-z0-9_.-]+))(?P<sep>\s*=\s*)(?P<value>"(?:\\.|[^"\\])*"|'[^']*'|[^,{}\]\n#]+)"""
)


def _redact_raw_text(text: str) -> str:
    """Best-effort redaction for unparseable TOML text, including inline tables and quoted keys."""

    def replace(match: re.Match[str]) -> str:
        raw_key = match.group("key")
        key_name = raw_key.strip("\"'").rsplit(".", 1)[-1]
        if not _SECRET_KEY.search(key_name.lower().replace("-", "_")):
            return match.group(0)
        value_part = match.group("value").strip()
        if (
            value_part.startswith(('"env:', "'env:", '"keyring:', "'keyring:"))
            or "{env:" in value_part
        ):
            return match.group(0)
        return f'{raw_key}{match.group("sep")}"***"'

    return "\n".join(_RAW_ASSIGNMENT.sub(replace, line) for line in text.splitlines())


def _format_config_error(exc: Exception) -> str:
    if isinstance(exc, ValidationError):
        lines: list[str] = []
        for err in exc.errors():
            loc = ".".join(str(part) for part in err.get("loc", ()))
            msg = err.get("msg", "invalid value")
            lines.append(f"{loc}: {msg}" if loc else str(msg))
        return "; ".join(lines) if lines else str(exc)
    return str(exc)


def _load_config_best_effort(args: SimpleNamespace) -> _LoadedConfig:
    """Load validated settings, falling back to raw TOML/text with a warning on errors."""
    explicit = getattr(args, "config", None)
    source = _resolve_config_source(explicit)
    try:
        settings = _config(args)
        return _LoadedConfig(
            source=source,
            settings=settings,
            raw_document=None,
            raw_text=None,
            error=None,
        )
    except (ValidationError, tomllib.TOMLDecodeError, ValueError, OSError) as exc:
        error = _format_config_error(exc)
        raw_text: str | None = None
        raw_document: dict[str, object] | None = None
        if source.exists:
            try:
                raw_text = source.path.read_text(encoding="utf-8")
            except OSError:
                raw_text = None
            if raw_text is not None:
                try:
                    parsed = tomllib.loads(raw_text)
                    if isinstance(parsed, dict):
                        raw_document = dict(parsed)
                except tomllib.TOMLDecodeError:
                    raw_document = None
        return _LoadedConfig(
            source=source,
            settings=None,
            raw_document=raw_document,
            raw_text=raw_text,
            error=error,
        )


def _warn_invalid_config(loaded: _LoadedConfig) -> None:
    if loaded.error is not None:
        print(
            f"hrns: warning: configuration at {loaded.source.path} is invalid: {loaded.error}",
            file=sys.stderr,
        )


def _config_show_command(
    *,
    config: ConfigOption = None,
    all: Annotated[bool, Parameter(help="Include values equal to their defaults.")] = False,
    json: Annotated[bool, Parameter(help="Print JSON instead of TOML.")] = False,
    reveal: Annotated[bool, Parameter(help="Print literal secrets instead of ***.")] = False,
) -> int:
    return _config_show(_namespace(config=config, all=all, json=json, reveal=reveal))


def _config_show(args: SimpleNamespace) -> int:
    loaded = _load_config_best_effort(args)
    _warn_invalid_config(loaded)
    source = loaded.source
    write_target = loaded.settings.path if loaded.settings is not None else source.path

    payload: dict[str, object] | None = None
    if loaded.settings is not None:
        payload = loaded.settings.model_dump(
            mode="json",
            exclude={"config_file", "api_key"},
            exclude_defaults=not args.all,
        )
    elif loaded.raw_document is not None:
        payload = {
            key: value
            for key, value in loaded.raw_document.items()
            if key not in {"config_file", "api_key"}
        }

    if payload is not None and not args.reveal:
        redacted = _redact(payload)
        if isinstance(redacted, dict):
            payload = redacted

    if args.json:
        output: dict[str, object] = {
            "sources": [
                {
                    "path": str(source.path),
                    "kind": source.kind,
                    "exists": source.exists,
                }
            ],
            "writeTarget": str(write_target),
            "config": payload if payload is not None else {},
        }
        if loaded.error is not None:
            output["error"] = loaded.error
            if payload is None and loaded.raw_text is not None:
                output["raw"] = (
                    loaded.raw_text if args.reveal else _redact_raw_text(loaded.raw_text)
                )
        print(json.dumps(output, indent=2, default=str))
        return EXIT_OK

    print("Configuration")
    status = "exists" if source.exists else "missing"
    if loaded.error is not None:
        status = f"{status}, invalid"
    print(f"  source: {source.path} ({source.kind}, {status})")
    print(f"  write:  {write_target}")
    print("  keys:   run `hrns config keys` for credential locations (values are never printed)")
    if loaded.error is not None:
        print(f"  error:  {loaded.error}")
    print()

    if payload is not None:
        rendered = _drop_none(payload)
        if isinstance(rendered, dict):
            payload = rendered
        try:
            text = tomli_w.dumps(payload).rstrip()
        except (TypeError, ValueError):
            text = json.dumps(payload, indent=2, default=str)
        print(text or "# no non-default values")
    elif loaded.raw_text is not None:
        raw_display = loaded.raw_text if args.reveal else _redact_raw_text(loaded.raw_text)
        print(raw_display.rstrip() or "# empty file")
    else:
        print("# unable to read configuration file")
    return EXIT_OK


def _config_path_command(*, config: ConfigOption = None) -> int:
    return _config_path(_namespace(config=config))


def _config_path(args: SimpleNamespace) -> int:
    source = _resolve_config_source(getattr(args, "config", None))
    print(source.path)
    return EXIT_OK


def _config_get_command(
    key: Annotated[str, Parameter(help="Dotted key, e.g. mcp.servers.playwright.url.")],
    *,
    config: ConfigOption = None,
    json: Annotated[bool, Parameter(help="Print the value as JSON.")] = False,
    reveal: Annotated[bool, Parameter(help="Print a literal secret instead of ***.")] = False,
) -> int:
    return _config_get(_namespace(config=config, key=key, json=json, reveal=reveal))


def _config_get(args: SimpleNamespace) -> int:
    if args.key == "api_key" or args.key.startswith("api_key."):
        raise HrnsClientError("api_key is a secret and is not printed")
    loaded = _load_config_best_effort(args)
    _warn_invalid_config(loaded)
    if loaded.settings is not None:
        value: object = loaded.settings.model_dump(
            mode="json",
            exclude={"config_file", "api_key"},
        )
    elif loaded.raw_document is not None:
        value = {
            key: item
            for key, item in loaded.raw_document.items()
            if key not in {"config_file", "api_key"}
        }
    else:
        raise HrnsClientError(
            f"Cannot read key {args.key!r}: configuration at {loaded.source.path} could not be parsed"
        )
    if not args.reveal:
        value = _redact(value)
    for part in args.key.split("."):
        if isinstance(value, dict) and part in value:
            value = value[part]
        elif isinstance(value, list) and part.isdigit() and int(part) < len(value):
            value = value[int(part)]
        else:
            raise HrnsClientError(f"Unknown configuration key: {args.key}")
    if args.json or isinstance(value, (dict, list)):
        print(json.dumps(value, indent=2, default=str))
    elif value is None:
        print("null")
    elif isinstance(value, bool):
        print("true" if value else "false")
    else:
        print(value)
    return EXIT_OK


def _config_keys_command(
    *,
    config: ConfigOption = None,
    json: Annotated[bool, Parameter(help="Print JSON instead of a table.")] = False,
) -> int:
    return _config_keys(_namespace(config=config, json=json))


def _build_provider_key_item(
    *,
    name: str,
    provider_type: str,
    base_url: str,
    api_key_env: str,
    active: bool,
    agent_secret: str | None,
) -> dict[str, object]:
    account = provider_credential_account(name, provider_type, base_url)
    agent_kind = ""
    if agent_secret is not None:
        agent_kind = "reference" if agent_secret.startswith(("env:", "keyring:")) else "literal"
    return {
        "provider": name,
        "active": active,
        "apiKeyEnv": api_key_env,
        "envSet": bool(api_key_env and os.environ.get(api_key_env)),
        "keyringService": KEYRING_SERVICE,
        "keyringAccount": account,
        "keyringRef": secret_ref(account),
        "keyringStored": stored_secret(account) is not None,
        "hrnsApiKey": agent_secret is not None,
        "hrnsApiKeyKind": agent_kind,
    }


def _provider_key_items_from_raw(
    raw_document: dict[str, object],
) -> list[dict[str, object]]:
    raw_providers = raw_document.get("providers")
    active_provider = raw_document.get("provider")
    active_name = active_provider if isinstance(active_provider, str) else ""
    env_api_key = os.environ.get("HRNS_API_KEY")
    entries: dict[str, dict[str, object]] = {}
    if isinstance(raw_providers, dict):
        for name, entry in raw_providers.items():
            if isinstance(name, str) and isinstance(entry, dict):
                entries[name] = entry
    if active_name and active_name not in entries:
        entries[active_name] = {}

    providers: list[dict[str, object]] = []
    for name, entry in sorted(entries.items()):
        raw_type = entry.get("type")
        provider_type = raw_type.strip() if isinstance(raw_type, str) and raw_type.strip() else name
        raw_base_url = entry.get("base_url")
        base_url = raw_base_url.strip() if isinstance(raw_base_url, str) else ""
        raw_api_key_env = entry.get("api_key_env")
        api_key_env = raw_api_key_env.strip() if isinstance(raw_api_key_env, str) else ""
        active = name == active_name
        providers.append(
            _build_provider_key_item(
                name=name,
                provider_type=provider_type,
                base_url=base_url,
                api_key_env=api_key_env,
                active=active,
                agent_secret=env_api_key if active and env_api_key else None,
            )
        )
    return providers


def _config_keys(args: SimpleNamespace) -> int:
    loaded = _load_config_best_effort(args)
    _warn_invalid_config(loaded)
    providers: list[dict[str, object]] = []
    if loaded.settings is not None:
        settings = loaded.settings
        for name, entry in sorted(settings.providers.items()):
            active = name == settings.provider
            agent_secret = (
                settings.api_key.get_secret_value() if active and settings.api_key else None
            )
            providers.append(
                _build_provider_key_item(
                    name=name,
                    provider_type=entry.provider_id(name),
                    base_url=entry.base_url,
                    api_key_env=entry.api_key_env,
                    active=active,
                    agent_secret=agent_secret,
                )
            )
    elif loaded.raw_document is not None:
        providers = _provider_key_items_from_raw(loaded.raw_document)

    if args.json:
        output: dict[str, object] = {
            "keyringService": KEYRING_SERVICE,
            "providers": providers,
        }
        if loaded.error is not None:
            output["error"] = loaded.error
        print(json.dumps(output, indent=2))
        return EXIT_OK
    if not providers:
        print("No providers configured.")
        return EXIT_OK
    print(f"Stored API keys · keyring service: {KEYRING_SERVICE}")
    for item in providers:
        active = " (active)" if item["active"] else ""
        print(f"\n{item['provider']}{active}")
        stored = "stored" if item["keyringStored"] else "not stored"
        print(f"  keyring: {item['keyringRef']} ({stored})")
        env_name = str(item["apiKeyEnv"] or "")
        if env_name:
            env_state = "set" if item["envSet"] else "not set"
            print(f"  env:     {env_name} ({env_state})")
        else:
            print("  env:     (no api_key_env configured)")
        if item["active"]:
            local = "set" if item["hrnsApiKey"] else "not set"
            kind = str(item["hrnsApiKeyKind"] or "")
            suffix = f", {kind}" if kind else ""
            print(f"  HRNS_API_KEY: {local}{suffix}")
    print("\nValues are never printed by this command.")
    return EXIT_OK
