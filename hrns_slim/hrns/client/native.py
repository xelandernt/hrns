"""Launch the native TUI for an existing resolved connection."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import sysconfig

from ..shared.config import HrnsConfig
from ..shared.config.credentials import secret_value
from ..shared.config.settings import BUILTIN_CONNECTION, is_builtin_hrns
from ..shared.errors import HrnsClientError
from .launch import ConnectionTarget

#: Variables under this prefix are set for the TUI's startup agent only.
STARTUP_ENV_PREFIX = "HRNS_TUI_STARTUP_ENV_"


def native_executable() -> str | None:
    """The native client installed in this environment, if any."""
    scripts = sysconfig.get_path("scripts")
    return shutil.which("hrns-tui", path=scripts) or shutil.which("hrns-tui")


def run_native_tui(
    target: ConnectionTarget,
    *,
    session: str | None,
    explicit_cwd: str | None,
    client_io: str = "all",
    theme: str | None = None,
    config: HrnsConfig,
) -> int:
    executable = native_executable()
    if executable is None:
        raise HrnsClientError("Install the hrns-tui wheel in this Python environment.")

    profile = target.profile
    builtin = is_builtin_hrns(profile)
    env = dict(os.environ)
    env.pop("HRNS_TUI_TOKEN", None)
    for name in [name for name in env if name.startswith(STARTUP_ENV_PREFIX)]:
        del env[name]
    argv = [executable, "--client-io", client_io]
    model_options = _model_options_profile(config, target)
    if model_options is not None:
        argv.extend(("--model-options-profile", json.dumps(model_options)))
    if theme:
        argv.extend(("--theme", theme))
    if config.config_file:
        argv.extend(("--mcp-config", str(config.path)))
    if session:
        argv.extend(("--session", session))
    # Names the startup connection's profile tab in the Agents view.
    identity = target.profile_name or (BUILTIN_CONNECTION if builtin else None)
    if identity:
        argv.extend(("--connection", identity))
    # Profile tabs open the built-in agent of this installation from where the user ran hrns.
    argv.extend(("--builtin", json.dumps(_builtin_command(config)), "--launch-cwd", os.getcwd()))
    if session is None or explicit_cwd is not None or (target.kind != "remote" and not builtin):
        argv.extend(("--cwd", target.cwd))
    cwd = None
    if target.kind == "remote":
        argv.extend(("--server", profile.url))
        token = secret_value(profile.token)
        if token:
            env["HRNS_TUI_TOKEN"] = token
    else:
        cwd = target.cwd
        # The startup agent's variables travel under a prefix: the TUI hands them to that
        # agent only, so the agents it starts for other profiles inherit neither the startup
        # profile's secrets nor its overrides of the user's own variables.
        for name, reference in profile.env.items():
            value = secret_value(reference) or ""
            if os.environ.get(name) != value:
                env[f"{STARTUP_ENV_PREFIX}{name}"] = value
        # The target and its arguments come last: the TUI reads every remaining word.
        if not builtin:
            argv.extend(("--stdio", profile.command, *profile.args))
        elif profile.args[:2] == ["-m", "hrns.server.runtime"]:
            argv.extend(("--local", profile.command, "-m", "hrns.local_server", *profile.args[2:]))
        else:
            argv.extend(("--local", profile.command, *profile.args, "--local-endpoint"))

    if os.name == "posix":
        try:
            if cwd is None:
                os.execve(os.path.abspath(executable), argv, env)
            else:
                _exec_at(executable, argv, env, cwd)
        except OSError as exc:
            raise HrnsClientError(f"Could not launch the native TUI: {exc.strerror}") from exc
    try:
        return subprocess.run(argv, cwd=cwd, env=env, check=False).returncode
    except KeyboardInterrupt:
        return 130
    except OSError as exc:
        raise HrnsClientError(f"Could not launch the native TUI: {exc.strerror}") from exc


def _builtin_command(config: HrnsConfig) -> list[str]:
    """How the TUI starts this installation's local Harness server."""
    command = [sys.executable, "-m", "hrns.local_server"]
    if config.config_file:
        command.extend(("--config", str(config.path)))
    return command


def _model_options_profile(
    config: HrnsConfig, target: ConnectionTarget
) -> dict[str, object] | None:
    """Resolve the named connection and its TOML source in the launcher's workspace."""
    name = target.profile_name
    builtin = is_builtin_hrns(target.profile)
    if name is None and not builtin:
        return None
    return {
        "path": str(config.path.resolve()),
        "profile": name,
        "values": config.local_model_options if name is None else target.profile.model_options,
    }


def _exec_at(executable: str, argv: list[str], env: dict[str, str], cwd: str) -> None:
    """Set the child cwd for the SDK's stdio process launcher."""
    executable = os.path.abspath(executable)
    original_cwd = os.getcwd()
    os.chdir(cwd)
    try:
        os.execve(executable, argv, env)
    finally:
        os.chdir(original_cwd)
