"""Context compaction capability with automatic and manual summarizing compaction."""

from __future__ import annotations

import asyncio
import weakref
from collections.abc import AsyncIterable, Callable, Sequence
from dataclasses import dataclass, field, replace
from decimal import Decimal
from typing import Literal
from uuid import uuid4

import anyio
from pydantic_ai import CapabilityEvent, RunContext
from pydantic_ai.agent import EventStreamHandler
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.messages import (
    AgentStreamEvent,
    CompactionPart,
    ModelMessage,
    ModelResponse,
    PartDeltaEvent,
    PartStartEvent,
    TextPart,
    TextPartDelta,
)
from pydantic_ai.models import Model, ModelRequestContext, ModelRequestParameters
from pydantic_ai.settings import ModelSettings
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.compaction import (
    DEFAULT_CONTEXT_WINDOW,
    SummarizingCompaction,
    compact_now,
    estimate_context_tokens,
    estimate_token_count,
)
from pydantic_ai_harness.compaction._shared import (
    _latest_usage_anchor,
    compact_with_span,
    context_for_request,
    find_safe_cutoff,
    find_token_cutoff,
    record_compaction_reclaim,
    resolve_token_trigger,
)
from pydantic_ai_harness.compaction._summary import is_summary_part

from .commands import CommandContext, CommandHandled, CommandNotice, SlashCommand

__all__ = [
    "Compaction",
    "CompactionCancelled",
    "CompactionCompleted",
    "CompactionFailed",
    "CompactionMode",
    "CompactionStarted",
    "CompactionSummaryChunkEvent",
]

CompactionMode = Literal["auto", "manual"]


@dataclass(kw_only=True)
class CompactionStarted(CapabilityEvent, namespace="hrns.compaction", name="started"):
    """Emitted when automatic or manual compaction begins."""

    compaction_id: str
    mode: CompactionMode
    tokens_before: int
    messages_before: int
    focus: str | None = None


@dataclass(kw_only=True)
class CompactionSummaryChunkEvent(
    CapabilityEvent, namespace="hrns.compaction", name="summary_chunk"
):
    """Emitted as the summarization model streams chunks of a compaction summary."""

    compaction_id: str
    delta: str


@dataclass(kw_only=True)
class CompactionCompleted(CapabilityEvent, namespace="hrns.compaction", name="completed"):
    """Emitted when automatic or manual compaction finishes."""

    compaction_id: str
    mode: CompactionMode
    tokens_before: int
    tokens_after: int
    messages_before: int
    messages_after: int
    summary: str | None = None
    focus: str | None = None
    cost: Decimal | None = None


@dataclass(kw_only=True)
class CompactionFailed(CapabilityEvent, namespace="hrns.compaction", name="failed"):
    """Emitted when automatic or manual compaction fails."""

    compaction_id: str
    mode: CompactionMode
    error: str
    tokens_before: int | None = None
    messages_before: int | None = None
    focus: str | None = None


@dataclass(kw_only=True)
class CompactionCancelled(CapabilityEvent, namespace="hrns.compaction", name="cancelled"):
    """Emitted when compaction is cancelled before completing."""

    compaction_id: str
    mode: CompactionMode
    tokens_before: int | None = None
    messages_before: int | None = None
    focus: str | None = None


def _latest_summary_text(messages: Sequence[ModelMessage]) -> str | None:
    """Return the newest compaction summary content present in ``messages``, if any."""
    for message in reversed(messages):
        for part in reversed(message.parts):
            if is_summary_part(part) and part.content:
                return part.content
            if isinstance(part, CompactionPart) and part.content:
                return part.content
    return None


def _summary_text_delta(event: AgentStreamEvent) -> str | None:
    """Extract a streamed text chunk from a summarizer run event, if present."""
    if isinstance(event, PartStartEvent) and isinstance(event.part, TextPart):
        return event.part.content or None
    if isinstance(event, PartDeltaEvent) and isinstance(event.delta, TextPartDelta):
        return event.delta.content_delta or None
    return None


@dataclass
class Compaction(AbstractCapability[AgentDepsT]):
    """Automatic and manual ``/compact [focus]`` summarizing compaction.

    Wraps ``pydantic_ai_harness.compaction.SummarizingCompaction`` so automatic
    in-run compaction (triggered when context exceeds ``target_fraction`` or
    ``target_tokens``) and manual ``/compact [focus]`` run the exact same
    summarization behavior and retain the same recent message tail.

    Not enabled automatically on arbitrary agents — attach ``Compaction()`` to opt in.
    """

    target_fraction: float | None = None
    target_tokens: int | None = None
    context_window: int | None = None
    fallback_context_window: int = DEFAULT_CONTEXT_WINDOW
    keep_messages: int = 10
    keep_tokens: int | None = None
    summarizer_model: Model | str | None = None
    summarizer_model_settings: ModelSettings | None = None
    tokenizer: Callable[[str], int] | None = None
    command_name: str = "compact"
    id: str | None = "hrns.compaction"
    _anchor_reclaimed: dict[int, tuple[weakref.ref[ModelResponse], int]] = field(
        default_factory=dict, init=False, repr=False
    )

    def __post_init__(self) -> None:
        if self.target_tokens is not None and self.target_fraction is not None:
            raise ValueError("Set at most one of target_tokens or target_fraction.")
        if self.target_tokens is None and self.target_fraction is None:
            self.target_fraction = 0.8

    def _prior_reclaim(self, anchor: ModelResponse) -> int:
        entry = self._anchor_reclaimed.get(id(anchor))
        if entry is None:
            return 0
        ref, reclaimed = entry
        if ref() is not anchor:
            return 0
        return reclaimed

    def _record_anchor_reclaim(self, anchor: ModelResponse, reclaimed: int) -> None:
        key = id(anchor)
        total = self._prior_reclaim(anchor) + reclaimed

        def _evict(dead_ref: weakref.ref[ModelResponse]) -> None:
            current = self._anchor_reclaimed.get(key)
            if current is not None and current[0] is dead_ref:
                self._anchor_reclaimed.pop(key, None)

        self._anchor_reclaimed[key] = (weakref.ref(anchor, _evict), total)

    def _clear_anchor_reclaim(self, anchor: ModelResponse) -> None:
        key = id(anchor)
        entry = self._anchor_reclaimed.get(key)
        if entry is not None and entry[0]() is anchor:
            self._anchor_reclaimed.pop(key, None)

    def _estimate_before(
        self,
        messages: Sequence[ModelMessage],
        *,
        model_request_parameters: ModelRequestParameters | None = None,
    ) -> tuple[int, int, ModelResponse | None]:
        """Measure context tokens before compaction, anchored on provider usage when present.

        Returns ``(context_estimate, heuristic_estimate, anchor)``. When a prior
        compaction already rewrote history while leaving the same usage anchor in the
        retained tail, its reclaimed token delta is subtracted so back-to-back checks do
        not re-count removed messages.
        """
        heuristic = estimate_token_count(messages, self.tokenizer)
        anchored = estimate_context_tokens(
            messages,
            self.tokenizer,
            model_request_parameters=model_request_parameters,
        )
        found = _latest_usage_anchor(messages)
        if found is None:
            return anchored, heuristic, None
        _, anchor = found
        prior_reclaim = self._prior_reclaim(anchor)
        if prior_reclaim:
            anchored = max(anchored - prior_reclaim, heuristic)
        return anchored, heuristic, anchor

    def _estimate_after(
        self,
        messages: Sequence[ModelMessage],
        compacted: Sequence[ModelMessage],
        *,
        tokens_before: int,
        heuristic_before: int,
        anchor: ModelResponse | None,
    ) -> tuple[int, int]:
        """Measure post-compaction context tokens, preserving fixed provider overhead.

        Returns ``(tokens_after, heuristic_after)``.
        """
        if compacted == messages:
            return tokens_before, heuristic_before
        heuristic_after = estimate_token_count(compacted, self.tokenizer)
        if anchor is None:
            return heuristic_after, heuristic_after
        reclaimed = max(heuristic_before - heuristic_after, 0)
        tokens_after = max(tokens_before - reclaimed, heuristic_after)
        new_found = _latest_usage_anchor(compacted)
        if new_found is not None and new_found[1] is anchor:
            self._record_anchor_reclaim(anchor, reclaimed)
        else:
            self._clear_anchor_reclaim(anchor)
        return tokens_after, heuristic_after

    def _cutoff(self, messages: list[ModelMessage]) -> int:
        if self.keep_tokens is not None:
            return find_token_cutoff(messages, self.keep_tokens, self.tokenizer)
        return find_safe_cutoff(messages, self.keep_messages)

    def _build_summarizer(
        self,
        *,
        model: Model | str | None = None,
        model_settings: ModelSettings | None = None,
        event_stream_handler: EventStreamHandler[object] | None = None,
    ) -> SummarizingCompaction[AgentDepsT]:
        return SummarizingCompaction[AgentDepsT](
            model=model if model is not None else self.summarizer_model,
            model_settings=(
                model_settings if model_settings is not None else self.summarizer_model_settings
            ),
            keep_messages=self.keep_messages,
            keep_tokens=self.keep_tokens,
            tokenizer=self.tokenizer,
            preserve_first_user_message=True,
            incremental=True,
            event_stream_handler=event_stream_handler,
        )

    def get_slash_commands(self) -> Sequence[SlashCommand[AgentDepsT]]:
        return (
            SlashCommand[AgentDepsT](
                name=self.command_name,
                description="Summarize and compact conversation context",
                input_hint="optional focus instructions",
                handler=self._handle_compact_command,
                requires_model=self.summarizer_model is None,
            ),
        )

    async def before_model_request(
        self,
        ctx: RunContext[AgentDepsT],
        request_context: ModelRequestContext,
    ) -> ModelRequestContext:
        messages: list[ModelMessage] = list(ctx.messages)
        request_ctx = context_for_request(ctx, request_context)

        target = resolve_token_trigger(
            self.target_tokens,
            self.target_fraction,
            request_ctx.model,
            self.fallback_context_window,
            self.context_window,
        )
        if target is None:
            return request_context

        tokens_before, heuristic_before, anchor = self._estimate_before(
            messages,
            model_request_parameters=request_context.model_request_parameters,
        )
        if tokens_before <= target or self._cutoff(messages) <= 0:
            return request_context

        compaction_id = f"cmp_{uuid4().hex[:12]}"

        async def _stream_summary(
            _summary_ctx: RunContext[object],
            stream: AsyncIterable[AgentStreamEvent],
        ) -> None:
            async for event in stream:
                delta = _summary_text_delta(event)
                if delta:
                    await ctx.emit(
                        CompactionSummaryChunkEvent(compaction_id=compaction_id, delta=delta)
                    )

        summarizer = self._build_summarizer(
            model_settings=(
                self.summarizer_model_settings
                if self.summarizer_model_settings is not None
                else request_context.model_settings
            ),
            event_stream_handler=_stream_summary,
        )
        await ctx.emit(
            CompactionStarted(
                compaction_id=compaction_id,
                mode="auto",
                tokens_before=tokens_before,
                messages_before=len(messages),
            )
        )
        try:
            compacted = await compact_with_span(
                request_ctx,
                strategy="SummarizingCompaction",
                messages=messages,
                compact=lambda: summarizer.compact(messages, request_ctx),
                tokenizer=self.tokenizer,
            )
        except asyncio.CancelledError:
            with anyio.CancelScope(shield=True):
                await ctx.emit(
                    CompactionCancelled(
                        compaction_id=compaction_id,
                        mode="auto",
                        tokens_before=tokens_before,
                        messages_before=len(messages),
                    )
                )
            raise
        except Exception as exc:
            await ctx.emit(
                CompactionFailed(
                    compaction_id=compaction_id,
                    mode="auto",
                    error=str(exc) or type(exc).__name__,
                    tokens_before=tokens_before,
                    messages_before=len(messages),
                )
            )
            raise

        tokens_after, heuristic_after = self._estimate_after(
            messages,
            compacted,
            tokens_before=tokens_before,
            heuristic_before=heuristic_before,
            anchor=anchor,
        )
        ctx.messages[:] = compacted
        record_compaction_reclaim(ctx, heuristic_before, heuristic_after)

        summary = _latest_summary_text(compacted) if compacted != messages else None
        await ctx.emit(
            CompactionCompleted(
                compaction_id=compaction_id,
                mode="auto",
                tokens_before=tokens_before,
                tokens_after=tokens_after,
                messages_before=len(messages),
                messages_after=len(compacted),
                summary=summary,
            )
        )

        return replace(request_context, messages=compacted)

    async def _handle_compact_command(self, ctx: CommandContext[AgentDepsT]) -> CommandHandled:
        focus = ctx.arguments.strip() or None
        messages = list(ctx.history)
        if not messages:
            return CommandHandled(
                notice=CommandNotice(
                    severity="info",
                    title="Nothing to compact yet",
                    description="Conversation history is empty.",
                )
            )

        model = self.summarizer_model if self.summarizer_model is not None else ctx.model
        if model is None:
            return CommandHandled(
                notice=CommandNotice(
                    severity="warning",
                    title="Cannot compact",
                    description="No model is configured for this session.",
                )
            )

        compaction_id = f"cmp_{uuid4().hex[:12]}"
        tokens_before, heuristic_before, anchor = self._estimate_before(messages)
        messages_before = len(messages)

        async def _stream_summary(
            _summary_ctx: RunContext[object],
            stream: AsyncIterable[AgentStreamEvent],
        ) -> None:
            async for event in stream:
                delta = _summary_text_delta(event)
                if delta:
                    await ctx.emit(
                        CompactionSummaryChunkEvent(compaction_id=compaction_id, delta=delta)
                    )

        summarizer = self._build_summarizer(
            model=model,
            model_settings=(
                self.summarizer_model_settings
                if self.summarizer_model_settings is not None
                else ctx.model_settings
            ),
            event_stream_handler=_stream_summary,
        )

        # Check whether there is anything older than the retained tail before emitting a card.
        if self._cutoff(messages) <= 0:
            return CommandHandled(
                notice=CommandNotice(
                    severity="info",
                    title="Nothing to compact yet",
                    description="Conversation is still within the retained recent window.",
                )
            )

        await ctx.emit(
            CompactionStarted(
                compaction_id=compaction_id,
                mode="manual",
                tokens_before=tokens_before,
                messages_before=messages_before,
                focus=focus,
            )
        )

        usage = RunUsage()
        try:
            compacted = await compact_now(
                summarizer,
                messages,
                model=model,
                focus=focus,
                deps=ctx.deps,
                usage=usage,
                conversation_id=ctx.session_id,
                tokenizer=self.tokenizer,
            )
        except asyncio.CancelledError:
            with anyio.CancelScope(shield=True):
                await ctx.emit(
                    CompactionCancelled(
                        compaction_id=compaction_id,
                        mode="manual",
                        tokens_before=tokens_before,
                        messages_before=messages_before,
                        focus=focus,
                    )
                )
            raise
        except Exception as exc:
            error_text = str(exc) or type(exc).__name__
            await ctx.emit(
                CompactionFailed(
                    compaction_id=compaction_id,
                    mode="manual",
                    error=error_text,
                    tokens_before=tokens_before,
                    messages_before=messages_before,
                    focus=focus,
                )
            )
            return CommandHandled(usage=usage, cost=usage.cost)

        tokens_after, _ = self._estimate_after(
            messages,
            compacted,
            tokens_before=tokens_before,
            heuristic_before=heuristic_before,
            anchor=anchor,
        )
        summary = _latest_summary_text(compacted) if compacted != messages else None
        ctx.replace_history(compacted)

        cost: Decimal | None = usage.cost
        await ctx.emit(
            CompactionCompleted(
                compaction_id=compaction_id,
                mode="manual",
                tokens_before=tokens_before,
                tokens_after=tokens_after,
                messages_before=messages_before,
                messages_after=len(compacted),
                summary=summary,
                focus=focus,
                cost=cost,
            )
        )

        return CommandHandled(usage=usage, cost=cost)
