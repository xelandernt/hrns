"""Client attachment, capability gating, replay, and outbox delivery for SessionRuntime."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Sequence
from inspect import isawaitable
from typing import TYPE_CHECKING, Generic

import acp
from acp import schema
from acp.interfaces import Client
from pydantic_ai.output import OutputDataT
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.toolsets import AbstractToolset

from hrns.shared.acp_mcp import AcpChannel, McpOverAcpCaller

from . import updates
from .session import (
    AcpSession,
    AttachmentConfigFunc,
    McpServers,
    SessionUpdate,
)
from .toolsets import AttachmentToolset

if TYPE_CHECKING:
    from .runtime import SessionRuntime


class SessionDelivery(Generic[AgentDepsT, OutputDataT]):
    """Owns the active ACP client connection, replay queue, and attachment toolsets."""

    def __init__(
        self,
        runtime: SessionRuntime[AgentDepsT, OutputDataT],
        *,
        attachment_config: AttachmentConfigFunc[AgentDepsT] | None,
    ) -> None:
        self._runtime = runtime
        self._attachment_config = attachment_config
        self._conn: Client | None = None
        self._client_capabilities: schema.ClientCapabilities | None = None
        self._mcp_caller: McpOverAcpCaller | None = None
        self._mcp_channel: AcpChannel | None = None
        self._delivery: asyncio.Task[None] | None = None
        self._outbox: asyncio.Queue[tuple[str, SessionUpdate] | dict[str, object]] | None = None
        self._post_attach_task: asyncio.Task[None] | None = None
        self._attachment_lock = asyncio.Lock()
        self._attachment_generation = 0
        self.attachment_toolsets: Sequence[AbstractToolset[AgentDepsT]] = ()

    @property
    def conn(self) -> Client | None:
        return self._conn

    @property
    def delivery_task(self) -> asyncio.Task[None] | None:
        return self._delivery

    def supports_compaction_updates(self) -> bool:
        caps = self._client_capabilities
        return caps is not None and caps.session is not None and caps.session.compaction is not None

    def supports_notices(self) -> bool:
        caps = self._client_capabilities
        return caps is not None and caps.session is not None and caps.session.notices is not None

    def supports_cursors(self) -> bool:
        caps = self._client_capabilities
        return caps is not None and caps.session is not None and caps.session.cursors is not None

    def supports_plan_updates(self) -> bool:
        caps = self._client_capabilities
        return caps is not None and caps.plan is not None

    def supports_subagent_sessions(self) -> bool:
        caps = self._client_capabilities
        return caps is not None and caps.subagents is not None

    def supports_form_elicitation(self) -> bool:
        caps = self._client_capabilities
        elicitation = caps.elicitation if caps is not None else None
        return elicitation is not None and elicitation.form is not None

    def replayable_update(self, update: SessionUpdate) -> SessionUpdate | None:
        """Translate or gate persisted updates for the attached client's capabilities."""
        if isinstance(update, schema.SessionUpdateNotice):
            # Per ACP session-notices RFD, notices are live-only and never replayed.
            return None
        if isinstance(update, schema.SessionUpdateCursorUpdate):
            return update if self.supports_cursors() else None
        if isinstance(
            update,
            (
                schema.SessionUpdateSubagentUpdate,
                schema.SessionUpdateSessionMessage,
                schema.SessionUpdateSessionMessageChunk,
            ),
        ):
            return update if self.supports_subagent_sessions() else None
        if isinstance(update, (schema.ToolCallStart, schema.ToolCallProgress)) and (
            not self.supports_subagent_sessions() and update.content is not None
        ):
            filtered = [
                item
                for item in update.content
                if not isinstance(item, schema.ToolCallContentSession)
            ]
            if len(filtered) != len(update.content):
                return update.model_copy(update={"content": filtered or None})
        if not self.supports_plan_updates():
            if isinstance(update, schema.AgentPlanContentUpdate):
                if isinstance(update.plan, schema.PlanUpdateItems):
                    return schema.AgentPlanUpdate(entries=update.plan.entries)
                return None
            if isinstance(update, schema.AgentPlanRemovedUpdate):
                return schema.AgentPlanUpdate(entries=[])
        if self.supports_compaction_updates():
            return update
        if isinstance(update, schema.SessionUpdateCompactionSummaryChunk):
            return None
        if isinstance(update, schema.SessionUpdateCompactionUpdate):
            if update.status == "failed":
                error = update.error or "unknown error"
                return updates.update_agent_message_text(f"[Compaction failed: {error}]")
            if update.status != "completed":
                return None
            meta = (update.field_meta or {}).get(updates.COMPACTION_META_KEY)
            meta_dict = meta if isinstance(meta, dict) else {}
            mode = "auto" if meta_dict.get("mode") == "auto" else "manual"
            tokens_before = meta_dict.get("tokens_before")
            tokens_after = meta_dict.get("tokens_after")
            summary_parts = [
                block.text
                for block in (update.summary or ())
                if isinstance(block, schema.TextContentBlock) and block.text
            ]
            summary = "".join(summary_parts) or None
            if isinstance(tokens_before, int) and isinstance(tokens_after, int):
                text = updates.compaction_fallback_notice(
                    mode=mode,
                    tokens_before=tokens_before,
                    tokens_after=tokens_after,
                    summary=summary,
                )
            elif summary:
                text = f"[Context compacted]\n\n{summary}"
            else:
                text = "[Context compacted]"
            return updates.update_agent_message_text(text)
        return update

    async def attach(
        self,
        conn: Client,
        capabilities: schema.ClientCapabilities | None,
        mcp_servers: McpServers,
        caller: McpOverAcpCaller,
        channel: AcpChannel | None,
        *,
        replay: bool = True,
        on_reconnect: Callable[[], None],
    ) -> None:
        async with self._attachment_lock:
            await self._attach(
                conn,
                capabilities,
                mcp_servers,
                caller,
                channel,
                replay=replay,
                on_reconnect=on_reconnect,
            )

    async def _attach(
        self,
        conn: Client,
        capabilities: schema.ClientCapabilities | None,
        mcp_servers: McpServers,
        caller: McpOverAcpCaller,
        channel: AcpChannel | None,
        *,
        replay: bool,
        on_reconnect: Callable[[], None],
    ) -> None:
        if self._conn is not None and self._conn is not conn:
            raise acp.RequestError.invalid_params({"reason": "session already has an ACP client"})
        reconnect = self._conn is None
        if reconnect:
            self._attachment_generation += 1
            on_reconnect()
        self._conn = conn
        self._mcp_caller = caller
        self._mcp_channel = channel
        self._client_capabilities = capabilities
        try:
            if mcp_servers and self._attachment_config is None:
                raise acp.RequestError.invalid_params({"reason": "client MCP is not enabled"})
            prepared_toolsets: Sequence[AbstractToolset[AgentDepsT]] = ()
            if self._attachment_config is not None:
                setup = AcpSession(
                    cwd=self._runtime.state.cwd,
                    session_id=self._runtime.state.session_id,
                    client=conn,
                    client_capabilities=capabilities,
                    mcp_servers=mcp_servers or [],
                    mcp_caller=self._mcp_caller,
                    mcp_channel=self._mcp_channel,
                )
                result = self._attachment_config(setup)
                config = await result if isawaitable(result) else result
                generation = self._attachment_generation
                prepared_toolsets = tuple(
                    AttachmentToolset(
                        toolset,
                        lambda: self._conn is conn and self._attachment_generation == generation,
                    )
                    for toolset in config.toolsets or ()
                )
            await self._replay_attachment(
                conn, prepared_toolsets, reconnect=reconnect, replay_history=replay
            )
        except BaseException:
            self.detach()
            raise

    async def _replay_attachment(
        self,
        conn: Client,
        prepared_toolsets: Sequence[AbstractToolset[AgentDepsT]],
        *,
        reconnect: bool,
        replay_history: bool = True,
    ) -> None:
        runtime = self._runtime
        delivery = self._delivery
        replay = [*runtime.state.transcript, *runtime.live_updates] if replay_history else []
        subagent_replay: dict[str, list[SessionUpdate]] = {}
        if replay_history and self.supports_subagent_sessions():
            for child_id, items in runtime.state.subagent_updates.items():
                subagent_replay[child_id] = list(items)
            for child_id, items in runtime.live_subagent_updates.items():
                subagent_replay.setdefault(child_id, []).extend(items)
        outbox: asyncio.Queue[tuple[str, SessionUpdate] | dict[str, object]] = asyncio.Queue()
        self._outbox = outbox
        if delivery is not None:
            delivery.cancel()
            await asyncio.gather(delivery, return_exceptions=True)

        ready: asyncio.Future[None] = asyncio.get_running_loop().create_future()

        async def deliver() -> None:
            try:
                for update in replay:
                    translated = self.replayable_update(update)
                    if translated is not None:
                        await conn.session_update(
                            session_id=runtime.state.session_id, update=translated
                        )
                if replay_history and self.supports_cursors():
                    for cursor in (*runtime.state.cursors, *runtime.live_cursors):
                        await conn.session_update(
                            session_id=runtime.state.session_id,
                            update=updates.update_cursor(
                                cursor.cursor_id,
                                anchor=cursor.anchor,
                                forkable=cursor.forkable,
                            ),
                        )
                for child_id, child_items in subagent_replay.items():
                    for child_update in child_items:
                        translated = self.replayable_update(child_update)
                        if translated is not None:
                            await conn.session_update(session_id=child_id, update=translated)
                post_replay: list[SessionUpdate] = []
                commands = runtime.commands.slash_commands()
                if commands:
                    post_replay.append(
                        updates.update_available_commands(
                            [updates.available_command(command) for command in commands]
                        )
                    )
                if runtime.title is not None:
                    post_replay.append(schema.SessionInfoUpdate(title=runtime.title))
                usage_update = runtime.events.current_usage_update(runtime.state)
                if usage_update is not None:
                    post_replay.append(usage_update)
                if not replay_history and self.supports_cursors():
                    for cursor in runtime.state.cursors:
                        post_replay.append(
                            updates.update_cursor(
                                cursor.cursor_id,
                                anchor=cursor.anchor,
                                forkable=cursor.forkable,
                            )
                        )
                if replay_history:
                    for update in post_replay:
                        await conn.session_update(
                            session_id=runtime.state.session_id, update=update
                        )
                        if isinstance(update, schema.UsageUpdate):
                            runtime.events.record_usage_sent(update)
                if self._conn is not conn:
                    raise ConnectionError("attachment ended during replay")
                self.attachment_toolsets = prepared_toolsets
                ready.set_result(None)
                if reconnect:
                    runtime.interactions.attach(conn)
                if not replay_history and post_replay:
                    generation = self._attachment_generation

                    async def deliver_post_attach() -> None:
                        # Yield so the enclosing ``session/new`` or ``session/fork`` response is
                        # written before post-attach notifications for the new session id go out.
                        await asyncio.sleep(0)
                        if self._conn is conn and self._attachment_generation == generation:
                            for update in post_replay:
                                if isinstance(update, schema.UsageUpdate):
                                    runtime.events.record_usage_sent(update)
                                self.enqueue((runtime.state.session_id, update))

                    self._post_attach_task = asyncio.create_task(deliver_post_attach())
                runtime.on_state()
                while True:
                    item = await outbox.get()
                    try:
                        if isinstance(item, dict):
                            await conn.ext_notification("hrns/session/state", item)
                        else:
                            target_session_id, update = item
                            await conn.session_update(session_id=target_session_id, update=update)
                    finally:
                        outbox.task_done()
            except Exception as exc:
                if not ready.done():
                    ready.set_exception(exc)
                self.detach()
            finally:
                if not ready.done():
                    ready.set_exception(ConnectionError("attachment ended during replay"))

        self._delivery = asyncio.create_task(deliver())
        await ready

    def detach(self) -> None:
        self._attachment_generation += 1
        self._runtime.interactions.detach()
        self._conn = None
        self._client_capabilities = None
        self._outbox = None
        self.attachment_toolsets = ()
        post_attach, self._post_attach_task = self._post_attach_task, None
        if post_attach is not None and not post_attach.done():
            post_attach.cancel()
        delivery, self._delivery = self._delivery, None
        if delivery is not None and delivery is not asyncio.current_task():
            delivery.cancel()

    async def flush_post_attach(self) -> None:
        """Wait for any pending post-attach notifications to be enqueued.

        Ensures post-attach updates (such as inherited ``UsageUpdate`` on
        ``session/fork``) are ordered ahead of the first prompt's updates.
        """
        post_attach = self._post_attach_task
        if post_attach is not None and not post_attach.done():
            await asyncio.gather(post_attach, return_exceptions=True)

    async def flush(self) -> None:
        """Wait until updates already queued for the attached client have been sent.

        Ensures end-of-turn notifications (such as ``UsageUpdate``) reach the transport
        before ``session/prompt`` returns, even when the turn exits without persisting.
        """
        outbox = self._outbox
        delivery = self._delivery
        if outbox is None or delivery is None or delivery.done():
            return
        join_task = asyncio.create_task(outbox.join())
        try:
            done, _ = await asyncio.wait((join_task, delivery), return_when=asyncio.FIRST_COMPLETED)
            if join_task not in done:
                join_task.cancel()
                await asyncio.gather(join_task, return_exceptions=True)
        except BaseException:
            join_task.cancel()
            await asyncio.gather(join_task, return_exceptions=True)
            raise

    def enqueue(self, item: tuple[str, SessionUpdate] | dict[str, object]) -> None:
        if self._outbox is not None:
            self._outbox.put_nowait(item)
