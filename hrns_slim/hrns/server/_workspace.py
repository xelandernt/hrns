"""Platform-appropriate host workspace helpers and temporary Windows workarounds."""

from __future__ import annotations

import base64
import math
import ntpath
import os
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from io import BufferedReader
from pathlib import Path

import anyio.to_thread
from pydantic_ai import RunContext
from pydantic_ai.capabilities import LocalWorkspace, WindowsWorkspace
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.workspaces import (
    CommandResult,
    LocalWorkspaceBackend,
    WindowsWorkspaceBackend,
    WorkspaceBackend,
    WorkspaceCommand,
)
from pydantic_ai_harness.report_tool_errors import ReportToolErrors, ToolErrorInfo
from pydantic_ai_harness.tool_output_limits import (
    LocalFileOverflowStore,
    OverflowStore,
    WorkspaceOverflowStore,
)

__all__ = [
    "host_overflow_store",
    "host_workspace",
    "host_workspace_backend",
    "report_tool_errors",
]

# Matches `pydantic_ai_harness.shell._powershell.read_script(path, offset, length)` verbatim so
# foreground shell polling reads the local log file in-process instead of dropping a fresh
# `%TEMP%\pydantic-ai-*\script.ps1` and spawning `pwsh.exe` every second (see MAINTENANCE.md).
_READ_SCRIPT_RE = re.compile(
    r"^\$path = '((?:[^']|'')*)'\n"
    r"if \(-not \(Test-Path -LiteralPath \$path -PathType Leaf\)\) \{ exit 66 \}\n"
    r"try \{ \$file = \[IO\.File\]::Open\(\$path, 'Open', 'Read', 'ReadWrite, Delete'\) \}\n"
    r"catch \{ if \(Test-Path -LiteralPath \$path\) \{ exit 67 \}; exit 66 \}\n"
    r"try \{\n"
    r"  \$null = \$file\.Seek\((\d+), 'Begin'\)\n"
    r"  \$buffer = \[byte\[\]\]::new\(\[Math\]::Min\((\d+), \[Math\]::Max\(0, \$file\.Length - (\d+)\)\)\)\n"
    r"  \$read = 0\n"
    r"  while \(\$read -lt \$buffer\.Length\) \{\n"
    r"    \$count = \$file\.Read\(\$buffer, \$read, \$buffer\.Length - \$read\)\n"
    r"    if \(\$count -eq 0\) \{ break \}\n"
    r"    \$read \+= \$count\n"
    r"  \}\n"
    r"\} finally \{ \$file\.Dispose\(\) \}\n"
    r"\[Console\]::Out\.Write\(\[Convert\]::ToBase64String\(\$buffer, 0, \$read\)\)$"
)

_GENERIC_READ = 0x80000000
_FILE_SHARE_ALL = 0x00000001 | 0x00000002 | 0x00000004  # READ | WRITE | DELETE
_OPEN_EXISTING = 3
_FILE_ATTRIBUTE_NORMAL = 0x00000080


def _validate_timeout(timeout: float | None) -> None:
    if timeout is not None and (
        not isinstance(timeout, (int, float)) or not math.isfinite(timeout) or timeout <= 0
    ):
        raise ValueError("timeout must be a positive finite number or None")


def _parse_read_script(command: WorkspaceCommand) -> tuple[str, int, int] | None:
    if not isinstance(command, str):
        return None
    match = _READ_SCRIPT_RE.match(command)
    if match is None:
        return None
    raw_path, offset_str, length_str, offset_repeat = match.groups()
    if offset_str != offset_repeat:
        return None
    path_str = raw_path.replace("''", "'")
    if not ntpath.isabs(path_str) and not Path(path_str).is_absolute():
        return None
    return path_str, int(offset_str), int(length_str)


def _open_shared_read(target: Path) -> BufferedReader:
    """Open ``target`` for binary reading with ``FILE_SHARE_READ | WRITE | DELETE`` on Windows.

    Matches ``[IO.File]::Open($path, 'Open', 'Read', 'ReadWrite, Delete')`` in
    ``pydantic_ai_harness.shell._powershell.read_script`` so polling does not collide with
    the supervisor's log stream or concurrent cleanup deletion.
    """
    if sys.platform != "win32":
        return target.open("rb")

    import ctypes
    import msvcrt
    from ctypes import wintypes

    win_dll = getattr(ctypes, "WinDLL")
    win_error = getattr(ctypes, "WinError")
    get_last_error = getattr(ctypes, "get_last_error")
    open_osfhandle = getattr(msvcrt, "open_osfhandle")

    kernel32 = win_dll("kernel32", use_last_error=True)
    create_file = kernel32.CreateFileW
    create_file.argtypes = (
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.c_void_p,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    )
    create_file.restype = wintypes.HANDLE
    close_handle = kernel32.CloseHandle
    close_handle.argtypes = (wintypes.HANDLE,)
    close_handle.restype = wintypes.BOOL

    invalid_handle = wintypes.HANDLE(-1).value
    handle = create_file(
        str(target),
        _GENERIC_READ,
        _FILE_SHARE_ALL,
        None,
        _OPEN_EXISTING,
        _FILE_ATTRIBUTE_NORMAL,
        None,
    )
    if handle == invalid_handle:
        raise win_error(get_last_error())
    try:
        fd = int(open_osfhandle(handle, os.O_RDONLY | getattr(os, "O_BINARY", 0)))
    except BaseException:
        close_handle(handle)
        raise
    else:
        try:
            return open(fd, "rb")
        except BaseException:
            os.close(fd)
            raise


def _read_slice_sync(path_str: str, offset: int, length: int) -> CommandResult:
    target = Path(path_str)
    if not target.is_file():
        return CommandResult(exit_code=66, stdout="", stderr="")
    try:
        with _open_shared_read(target) as file:
            file.seek(offset)
            data = file.read(length)
    except FileNotFoundError:
        return CommandResult(exit_code=66, stdout="", stderr="")
    except OSError as exc:
        if not target.exists():
            return CommandResult(exit_code=66, stdout="", stderr="")
        return CommandResult(exit_code=67, stdout="", stderr=str(exc))
    return CommandResult(exit_code=0, stdout=base64.b64encode(data).decode("ascii"), stderr="")


class _HrnsWindowsWorkspaceBackend(WindowsWorkspaceBackend):
    """``WindowsWorkspaceBackend`` that serves ``shell`` log-read polls in-process.

    Avoids spawning a new ``pwsh.exe`` + temporary ``script.ps1`` every ~1s while waiting on a
    foreground shell command, which triggers EDR ``CreateFileW`` stalls on Windows hosts.
    Remove once upstream ``pydantic-ai`` fixes this (see ``MAINTENANCE.md``).
    """

    async def _run(
        self,
        command: WorkspaceCommand,
        *,
        shell: bool,
        env: Mapping[str, str] | None,
        timeout: float | None,
        cwd: str | None,
    ) -> CommandResult:
        if shell and env is None and cwd is None:
            parsed = _parse_read_script(command)
            if parsed is not None:
                _validate_timeout(timeout)
                path_str, offset, length = parsed
                # Preserve liveness check without spawning PowerShell.
                await self._get_working_dir()
                return await anyio.to_thread.run_sync(_read_slice_sync, path_str, offset, length)
        return await super()._run(command, shell=shell, env=env, timeout=timeout, cwd=cwd)


@dataclass
class _HrnsWindowsWorkspace(WindowsWorkspace[None]):
    """``WindowsWorkspace`` wired to :class:`_HrnsWindowsWorkspaceBackend`."""

    def _backend(self) -> WindowsWorkspaceBackend:
        return _HrnsWindowsWorkspaceBackend(self.working_dir, env=self.env)


def host_workspace_backend(cwd: str | Path) -> WorkspaceBackend:
    """Return the host workspace backend for the current platform."""
    if sys.platform == "win32":
        return _HrnsWindowsWorkspaceBackend(cwd)
    return LocalWorkspaceBackend(cwd)


class _CommandEnvironment(dict[str, str]):
    """Keep inherited values out of the workspace capability's dataclass repr."""

    def __repr__(self) -> str:
        return "<redacted command environment>"


def _ensure_bundled_bin_on_path(env: _CommandEnvironment) -> None:
    """Append the current Python environment's scripts directory to ``PATH`` when needed.

    Dependencies such as ``ripgrep`` (pulled in by ``pydantic-ai-harness[coder]``) install
    their binaries alongside ``sys.executable``. When ``hrns`` is invoked by full path from an
    unactivated virtualenv (e.g. ``/opt/hrns-benchmark/venv/bin/hrns`` or an ACP client config),
    that directory is not on ``PATH`` and ``grep``/``list_files`` fall back to a slow POSIX
    shell search. Appending preserves any user-installed tools earlier on ``PATH``.
    """
    bin_dir = Path(sys.executable).parent
    if not bin_dir.is_dir():
        return
    bin_str = str(bin_dir)
    path_key = "PATH"
    if sys.platform == "win32":
        existing_key = next((key for key in env if key.upper() == "PATH"), None)
        path_key = existing_key or "PATH"
    current = env.get(path_key) or os.environ.get("PATH", "")
    entries = current.split(os.pathsep) if current else []
    normalized = os.path.normcase(os.path.normpath(bin_str))
    if any(os.path.normcase(os.path.normpath(entry)) == normalized for entry in entries if entry):
        return
    env[path_key] = f"{current}{os.pathsep}{bin_str}" if current else bin_str


def host_workspace(
    cwd: str | Path, *, inherit_env: tuple[str, ...] | None = None
) -> LocalWorkspace[None]:
    """Return the host workspace capability with the configured command environment."""
    # The backend adds its own startup variables. os.environ handles case-insensitive
    # name lookup on Windows; use canonical keys there to avoid duplicate spellings.
    if inherit_env is None:
        env = _CommandEnvironment(os.environ)
    else:
        names = (name.upper() for name in inherit_env) if sys.platform == "win32" else inherit_env
        env = _CommandEnvironment((name, os.environ[name]) for name in names if name in os.environ)
    _ensure_bundled_bin_on_path(env)
    if sys.platform == "win32":
        return _HrnsWindowsWorkspace(cwd, env=env)
    return LocalWorkspace[None](cwd, env=env)


def host_overflow_store(working_dir: str | Path) -> OverflowStore | WorkspaceOverflowStore:
    """Return the tool-output overflow store for the current platform.

    On Windows, ``WorkspaceOverflowStore`` fails ``_confine`` because upstream mixes
    ``posixpath.join`` (``/``) with ``WindowsWorkspaceBackend.realpath`` (``\\``).
    ``LocalFileOverflowStore`` uses ``pathlib.Path.is_relative_to`` and stores spills under
    the same ``<working_dir>/.pydantic-ai-harness/tool-output`` directory.
    Remove once upstream ``pydantic-ai-harness`` fixes ``_confine`` (see ``MAINTENANCE.md``).
    """
    if sys.platform == "win32":
        base_dir = Path(working_dir).resolve() / ".pydantic-ai-harness" / "tool-output"
        # Ensure `.gitignore` exists alongside spills, matching `metadata_dir` on POSIX.
        meta_dir = base_dir.parent
        meta_dir.mkdir(parents=True, exist_ok=True)
        gitignore = meta_dir / ".gitignore"
        if not gitignore.exists():
            try:
                gitignore.write_text("*\n", encoding="utf-8")
            except OSError:
                pass
        return LocalFileOverflowStore(base_dir=base_dir)
    return WorkspaceOverflowStore(workspace=host_workspace_backend(working_dir))


def _format_tool_error(_ctx: RunContext[AgentDepsT], info: ToolErrorInfo) -> str:
    detail = str(info.error).strip()
    kind = type(info.error).__name__
    if detail:
        return f"`{info.name}` raised {kind}: {detail}"
    return f"`{info.name}` raised {kind}"


def report_tool_errors() -> ReportToolErrors[AgentDepsT]:
    """Return the shared ``ReportToolErrors`` capability with detailed error formatting."""
    return ReportToolErrors[AgentDepsT](format_error=_format_tool_error)
