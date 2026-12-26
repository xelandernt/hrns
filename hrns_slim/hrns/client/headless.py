"""Headless (`hrns run`) execution.

The runner streams assistant text to stdout, reports tool activity on
stderr, and prints either a JSON summary (``--json``) or a final status
line. Interactions never default to yes: without an explicit policy the run
fails with ``interaction-required`` while retaining the session.
"""

from __future__ import annotations

import asyncio
import json
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import TextIO

from ..shared.errors import ConnectionLost, HrnsClientError, InteractionRequired
from ..shared.exit_codes import (
    EXIT_FAILURE,
    EXIT_INTERACTION_REQUIRED,
    EXIT_OK,
)
from .attachments import attachment_summary, build_prompt_blocks
from .client import HrnsAcpClient
from .constants import CLIENT_VERSION
from .events import (
    AgentTextChunk,
    CommandsUpdated,
    CompactionEvent,
    CompactionSummaryChunk,
    ConfigOptionsUpdated,
    NoticeReceived,
    PlanChanged,
    SessionExecutionState,
    SessionMessageChunkReceived,
    SessionMessageReceived,
    SubagentUpdated,
    ToolEvent,
    TurnCompleted,
)
from .session import SessionProxy
from .skills import find_mentions

__all__ = ["RunOutcome", "HeadlessRun", "run_headless"]


@dataclass
class RunOutcome:
    """Structured result returned by ``run_headless`` for one non-interactive turn."""

    ok: bool
    session_id: str | None
    text: str = ""
    thoughts: str = ""
    stop_reason: str = ""
    tools: list[dict[str, object]] = field(default_factory=list)
    usage: dict[str, object] | None = None
    error: dict[str, str] | None = None
    exit_code: int = EXIT_OK
    cwd: str = ""
    agent: dict[str, str] = field(default_factory=dict)
    duration_ms: int = 0
    interactions: list[dict[str, object]] = field(default_factory=list)
    attachments: list[dict[str, object]] = field(default_factory=list)
    compactions: list[dict[str, object]] = field(default_factory=list)
    subagents: list[dict[str, object]] = field(default_factory=list)
    notices: list[dict[str, object]] = field(default_factory=list)

    def to_json(self) -> dict[str, object]:
        payload: dict[str, object] = {
            "ok": self.ok,
            "sessionId": self.session_id,
            "cwd": self.cwd,
            "agent": self.agent,
            "stopReason": self.stop_reason or None,
            "text": self.text,
            "tools": self.tools,
            "usage": self.usage,
            "durationMs": self.duration_ms,
            "client": {"name": "hrns-client", "version": CLIENT_VERSION},
        }
        if self.thoughts:
            payload["thoughts"] = self.thoughts
        if self.error:
            payload["error"] = self.error
        if self.interactions:
            payload["interactions"] = self.interactions
        if self.attachments:
            payload["attachments"] = self.attachments
        if self.compactions:
            payload["compactions"] = self.compactions
        if self.subagents:
            payload["subagents"] = self.subagents
        if self.notices:
            payload["notices"] = self.notices
        return payload


class HeadlessRun:
    """Observes one turn and renders it for a non-interactive caller."""

    def __init__(
        self,
        client: HrnsAcpClient,
        *,
        json_output: bool = False,
        stdout: TextIO | None = None,
        stderr: TextIO | None = None,
        stream: bool = True,
    ) -> None:
        self.client = client
        self.json_output = json_output
        self.stdout = stdout or sys.stdout
        self.stderr = stderr or sys.stderr
        self.stream = stream and not json_output
        self.outcome = RunOutcome(ok=False, session_id=None)
        self._text_parts: list[str] = []
        self._thought_parts: list[str] = []
        self._tools: dict[str, dict[str, object]] = {}
        self._compactions: dict[str, dict[str, object]] = {}
        self._subagents: dict[str, dict[str, object]] = {}
        self._subagent_tools: dict[str, dict[str, dict[str, object]]] = {}
        self._notices: list[dict[str, object]] = []
        self._started = time.monotonic()
        self._subscribers: list[Callable[[], None]] = []
        self._running_subagents: set[str] = set()
        self._session_busy = False
        self._last_outcome: str | None = None
        self._new_answer = False
        self._progress = asyncio.Event()
        self._interaction_detected = False
        self._interaction_details: dict[str, object] = {}

    def attach(self) -> None:
        self._subscribers.append(self.client.bus.subscribe(self._on_event))

    def detach(self) -> None:
        for unsubscribe in self._subscribers:
            unsubscribe()
        self._subscribers.clear()

    def _emit(self, text: str) -> None:
        if text:
            self.stdout.write(text)
            self.stdout.flush()

    def _status(self, text: str) -> None:
        self.stderr.write(f"{text}\n")
        self.stderr.flush()

    def _is_child_session(self, session_id: str) -> bool:
        return self.outcome.session_id is not None and session_id != self.outcome.session_id

    def _subagent_entry(self, child_session_id: str) -> dict[str, object]:
        return self._subagents.setdefault(
            child_session_id,
            {
                "sessionId": child_session_id,
                "title": child_session_id,
                "state": "running",
                "text": "",
                "tools": [],
            },
        )

    async def wait_for_background(self) -> None:
        """Wait until background subagents finished and the agent has used their results."""
        while self._subagents and (self._running_subagents or self._session_busy):
            self._progress.clear()
            try:
                await asyncio.wait_for(self._progress.wait(), timeout=1.0)
            except TimeoutError:
                if not self.client.connected:
                    raise ConnectionLost(
                        "The connection was lost while subagents were running."
                    ) from None
                continue
            await self.client.drain_events()
            if (interaction := self.client.take_interaction_error()) is not None:
                raise interaction
        # The server's own report, because a turn for a result can overlap the prompt's response.
        if self._last_outcome == "error":
            self.outcome.stop_reason = "error"
            raise HrnsClientError(
                "The agent could not continue with the result of a background subagent."
            )

    async def stop(self, session: SessionProxy) -> None:
        """Cancel the turn and the subagents that run beyond it."""
        for session_id in (session.session_id, *self._running_subagents):
            try:
                await asyncio.shield(self.client.cancel(session_id))
            except Exception:
                pass

    def _on_event(self, event: object) -> None:
        self._progress.set()
        if isinstance(event, SessionExecutionState):
            if not self._is_child_session(event.session_id):
                self._session_busy = event.status != "idle"
                self._last_outcome = event.last_outcome
            return
        if isinstance(event, SubagentUpdated):
            is_new = event.child_session_id not in self._subagents
            entry = self._subagent_entry(event.child_session_id)
            if event.title is not None:
                entry["title"] = event.title
            if event.description is not None:
                entry["description"] = event.description
            if event.state is not None:
                entry["state"] = event.state
                if event.state == "idle":
                    self._running_subagents.discard(event.child_session_id)
                else:
                    self._running_subagents.add(event.child_session_id)
            if event.stop_reason is not None:
                entry["stopReason"] = event.stop_reason
            if event.error is not None:
                entry["error"] = event.error
            if event.usage is not None:
                entry["usage"] = event.usage
            if self.stream:
                if is_new:
                    self._status(f"subagent: {entry['title']} (started)")
                elif event.state == "requires_action":
                    self._status(f"subagent: {entry['title']} (waiting)")
                elif event.state == "idle":
                    suffix = event.stop_reason or "completed"
                    self._status(f"subagent: {entry['title']} ({suffix})")
            return
        if isinstance(event, SessionMessageReceived):
            if (
                self._is_child_session(event.session_id)
                and event.text
                and event.sender_session_id == event.session_id
            ):
                entry = self._subagent_entry(event.session_id)
                if not str(entry.get("text") or "").strip():
                    entry["text"] = event.text
            return
        if isinstance(event, SessionMessageChunkReceived):
            if self._is_child_session(event.session_id) and event.text:
                entry = self._subagent_entry(event.session_id)
                entry["text"] = str(entry.get("text") or "") + event.text
            return
        if isinstance(event, AgentTextChunk):
            if self._is_child_session(event.session_id):
                if not event.thought:
                    entry = self._subagent_entry(event.session_id)
                    entry["text"] = str(entry.get("text") or "") + event.text
                return
            if event.thought:
                self._thought_parts.append(event.text)
                return
            text = event.text
            if self._new_answer:
                self._new_answer = False
                text = f"\n\n{text}"
            self._text_parts.append(text)
            if self.stream:
                self._emit(text)
            return
        if isinstance(event, ToolEvent):
            if self._is_child_session(event.session_id):
                child = self._subagent_entry(event.session_id)
                child_tools = self._subagent_tools.setdefault(event.session_id, {})
                entry = child_tools.setdefault(
                    event.tool_call_id,
                    {
                        "toolCallId": event.tool_call_id,
                        "title": event.title,
                        "kind": event.kind,
                        "status": event.status,
                        "detail": "",
                    },
                )
                if event.name:
                    entry["name"] = event.name
                if event.title:
                    entry["title"] = event.title
                if event.kind:
                    entry["kind"] = event.kind
                if event.status:
                    entry["status"] = event.status
                detail = _tool_detail(event)
                if detail:
                    entry["detail"] = detail
                if event.is_new and self.stream:
                    self._status(
                        f"subagent [{child['title']}]: {entry['title']} ({entry['status'] or 'pending'})"
                    )
                return
            entry = self._tools.setdefault(
                event.tool_call_id,
                {
                    "toolCallId": event.tool_call_id,
                    "title": event.title,
                    "kind": event.kind,
                    "status": event.status,
                    "detail": "",
                },
            )
            if event.name:
                entry["name"] = event.name
            if event.title:
                entry["title"] = event.title
            if event.kind:
                entry["kind"] = event.kind
            if event.status:
                entry["status"] = event.status
            detail = _tool_detail(event)
            if detail:
                entry["detail"] = detail
            if event.is_new and self.stream:
                self._status(f"tool: {entry['title']} ({entry['status'] or 'pending'})")
            return
        if isinstance(event, TurnCompleted):
            self.outcome.stop_reason = event.stop_reason
            self.outcome.usage = event.usage or self.outcome.usage
            self._new_answer = bool(self._text_parts)
            return
        if isinstance(event, PlanChanged):
            if self.stream:
                if event.entries:
                    self._status("plan: " + " · ".join(entry[0] for entry in event.entries))
                elif event.markdown:
                    first_line = next(
                        (line.strip() for line in event.markdown.splitlines() if line.strip()),
                        None,
                    )
                    if first_line:
                        self._status(f"plan: {first_line}")
            return
        if isinstance(event, CompactionEvent):
            entry = self._compactions.setdefault(
                event.compaction_id,
                {"compactionId": event.compaction_id, "status": event.status},
            )
            entry["status"] = event.status
            if event.summary is not None:
                entry["summary"] = event.summary
            if event.error is not None:
                entry["error"] = event.error
            if event.meta:
                entry["meta"] = event.meta
            if self.stream:
                if event.status == "in_progress":
                    self._status("compaction: compacting context…")
                elif event.status == "completed":
                    self._status("compaction: completed")
                elif event.status == "failed":
                    self._status(f"compaction: failed ({event.error or 'unknown error'})")
                elif event.status == "cancelled":
                    self._status("compaction: cancelled")
            return
        if isinstance(event, CompactionSummaryChunk):
            entry = self._compactions.setdefault(
                event.compaction_id,
                {"compactionId": event.compaction_id, "status": "in_progress"},
            )
            entry["summary"] = str(entry.get("summary") or "") + event.text
            return
        if isinstance(event, NoticeReceived):
            record: dict[str, object] = {
                "severity": event.severity,
                "title": event.title,
            }
            if event.description:
                record["description"] = event.description
            if event.meta:
                record["meta"] = event.meta
            if self._is_child_session(event.session_id):
                record["sessionId"] = event.session_id
            self._notices.append(record)
            if self.stream:
                detail = f" — {event.description}" if event.description else ""
                if self._is_child_session(event.session_id):
                    child = self._subagent_entry(event.session_id)
                    self._status(
                        f"subagent [{child['title']}] notice ({event.severity}): {event.title}{detail}"
                    )
                else:
                    self._status(f"notice ({event.severity}): {event.title}{detail}")
            return
        if isinstance(event, (ConfigOptionsUpdated, CommandsUpdated)):
            return

    def note_interaction(self, exc: InteractionRequired) -> None:
        self._interaction_detected = True
        self._interaction_details = {"kind": exc.kind, "summary": exc.message}
        self.outcome.interactions.append(self._interaction_details)

    def finish(
        self, *, session: SessionProxy | None, error: HrnsClientError | None = None
    ) -> RunOutcome:
        self.outcome.duration_ms = int((time.monotonic() - self._started) * 1000)
        self.outcome.session_id = session.session_id if session else self.outcome.session_id
        if session is not None:
            self.outcome.cwd = session.cwd
        self.outcome.agent = {
            "name": self.client.agent_title,
            "version": self.client.agent_version,
        }
        self.outcome.text = "".join(self._text_parts)
        self.outcome.thoughts = "".join(self._thought_parts)
        self.outcome.tools = list(self._tools.values())
        self.outcome.compactions = list(self._compactions.values())
        self.outcome.notices = list(self._notices)
        subagents: list[dict[str, object]] = []
        for child_id, entry in self._subagents.items():
            record = dict(entry)
            record["tools"] = list(self._subagent_tools.get(child_id, {}).values())
            subagents.append(record)
        self.outcome.subagents = subagents
        if error is not None:
            self.outcome.ok = False
            self.outcome.error = {
                "code": "interaction-required"
                if isinstance(error, InteractionRequired)
                else "run-failed",
                "message": error.message,
            }
            self.outcome.exit_code = (
                EXIT_INTERACTION_REQUIRED
                if isinstance(error, InteractionRequired)
                else EXIT_FAILURE
            )
        elif self._interaction_detected:
            self.outcome.ok = False
            self.outcome.error = {
                "code": "interaction-required",
                "message": "The agent requested an interaction but no explicit handler is configured.",
            }
            self.outcome.exit_code = EXIT_INTERACTION_REQUIRED
        else:
            self.outcome.ok = True
            self.outcome.exit_code = EXIT_OK
        return self.outcome

    def print_outcome(self) -> None:
        if self.json_output:
            self.stdout.write(
                json.dumps(self.outcome.to_json(), ensure_ascii=False, indent=2) + "\n"
            )
            self.stdout.flush()
            return
        if self.stream and not self.outcome.text.endswith("\n"):
            self._emit("\n")
        if self.outcome.error:
            self._status(f"hrns: {self.outcome.error['code']}: {self.outcome.error['message']}")
        elif self.stream:
            stop = self.outcome.stop_reason or "end_turn"
            session = self.outcome.session_id or "?"
            self._status(f"hrns: {stop} · session {session}")


def _tool_detail(event: ToolEvent) -> str:
    parts: list[str] = []
    for block in event.content:
        kind = block.get("type")
        if kind == "content":
            content = block.get("content")
            if isinstance(content, dict) and content.get("type") == "text":
                parts.append(str(content.get("text", "")))
        elif kind == "diff":
            parts.append(f"diff {block.get('path', '')}")
        elif kind == "terminal":
            parts.append(f"terminal {block.get('terminalId', '')}")
        elif kind == "session":
            parts.append(f"session {block.get('sessionId', '')}")
    if not parts and event.raw_output is not None:
        try:
            rendered = json.dumps(event.raw_output, ensure_ascii=False, default=str)
        except Exception:
            rendered = str(event.raw_output)
        if len(rendered) > 800:
            rendered = rendered[:800] + "…"
        parts.append(rendered)
    detail = "\n".join(part for part in parts if part)
    return detail[:8000]


async def run_headless(
    client: HrnsAcpClient,
    *,
    prompt: str,
    cwd: str,
    session_id: str | None = None,
    json_output: bool = False,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    connect: bool = True,
    timeout: float | None = None,
    attachments: list[str] | None = None,
) -> RunOutcome:
    """Connect, open/load a session, run one prompt, and return the outcome."""
    runner = HeadlessRun(client, json_output=json_output, stdout=stdout, stderr=stderr)
    session: SessionProxy | None = None
    attached = False
    error: HrnsClientError | None = None
    session_command = ""
    try:
        # Validate local attachments before opening a process or creating a
        # session, so a bad path cannot leave an empty remote session behind.
        blocks = build_prompt_blocks(prompt, attachments or ())
        runner.outcome.attachments = attachment_summary(attachments or ())
        if connect and not client.connected:
            await client.connect()
        if session_id:
            # Authoritative replay is the only safe recovery path for a client
            # with no verified local cache. Never fall back to resume.
            session = await client.load_session(session_id, cwd)
            session_command = "session/load"
            # Drain the authoritative replay before observing the new turn, so
            # headless output contains only the prompt being run now.
            await client.drain_events()
        else:
            session = await client.new_session(cwd)
        runner.outcome.session_id = session.session_id
        runner.outcome.cwd = cwd
        runner.attach()
        attached = True
        skills = find_mentions(prompt, session.skills)
        async with asyncio.timeout(timeout or None):
            await session.prompt_blocks(blocks, display_text=prompt, skills=skills)
            await runner.wait_for_background()
    except InteractionRequired as exc:
        runner.note_interaction(exc)
        error = exc
    except asyncio.TimeoutError:
        if session is not None:
            await runner.stop(session)
        error = HrnsClientError(
            f"The turn did not finish within {timeout}s; cancellation was requested. "
            "Inspect the session before retrying."
        )
    except HrnsClientError as exc:
        error = exc
    except (KeyboardInterrupt, asyncio.CancelledError):
        if session is not None:
            await runner.stop(session)
        error = HrnsClientError("Cancelled by the user.")
    finally:
        if attached:
            runner.detach()
    outcome = runner.finish(session=session, error=error)
    if session_command:
        outcome.interactions.append({"sessionCommand": session_command})
    runner.print_outcome()
    return outcome
