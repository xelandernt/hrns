"""Platform-appropriate host workspace helpers."""

from __future__ import annotations

import sys
from pathlib import Path

from pydantic_ai.capabilities import LocalWorkspace, WindowsWorkspace
from pydantic_ai.workspaces import LocalWorkspaceBackend, WindowsWorkspaceBackend, WorkspaceBackend

__all__ = ["host_workspace", "host_workspace_backend"]


def host_workspace_backend(cwd: str | Path) -> WorkspaceBackend:
    """Return the host workspace backend for the current platform."""
    if sys.platform == "win32":
        return WindowsWorkspaceBackend(cwd)
    return LocalWorkspaceBackend(cwd)


def host_workspace(cwd: str | Path) -> LocalWorkspace[None]:
    """Return the host workspace capability for the current platform."""
    if sys.platform == "win32":
        return WindowsWorkspace[None](cwd)
    return LocalWorkspace[None](cwd)
