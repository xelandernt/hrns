"""Context compaction capability with automatic and manual summarizing compaction."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterable, Callable, Sequence
from dataclasses import dataclass, replace
from decimal import Decimal
from typing import Literal
from uuid import uuid4

import anyio
from pydantic_ai import CapabilityEvent, RunContext
from pydantic_ai.agent import Agent
from pydantic_ai.capabilities import AbstractCapability, CompactionRequest, CompactionResult
from pydantic_ai.messages import (
    AgentStreamEvent,
    CompactionPart,
    ModelRequest,
    PartDeltaEvent,
    PartStartEvent,
    TextPart,
    TextPartDelta,
)
from pydantic_ai.models import Model, ModelRequestContext
from pydantic_ai.settings import ModelSettings
from pydantic_ai.tools import AgentDepsT
from pydantic_ai.usage import RunUsage
from pydantic_ai_harness.compaction import (
    DEFAULT_CONTEXT_WINDOW,
    SummarizingCompaction,
    estimate_context_tokens,
    estimate_token_count,
    resolve_context_window,
)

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

    def __post_init__(self) -> None:
        if self.target_tokens is not None and self.target_fraction is not None:
            raise ValueError("Set at most one of target_tokens or target_fraction.")
        if self.target_tokens is None and self.target_fraction is None:
            self.target_fraction = 0.8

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
        target = self.target_tokens
        if target is None and self.target_fraction is not None:
            window = (
                self.context_window
                or resolve_context_window(request_context.model)
                or self.fallback_context_window
            )
            target = max(1, int(window * self.target_fraction))
        if (
            target is not None
            and estimate_context_tokens(
                request_context.messages,
                self.tokenizer,
                model_request_parameters=request_context.model_request_parameters,
            )
            > target
        ):
            ctx.request_compaction(reason="threshold")
        return request_context

    async def compact_history(
        self,
        ctx: RunContext[AgentDepsT],
        request: CompactionRequest,
    ) -> CompactionResult | None:
        messages = request.messages
        mode: CompactionMode = "manual" if request.reason == "manual" else "auto"
        # A compaction-only run can add an empty request after a finished turn.
        # Keep it for core to remove after the hook without using up the retained tail.
        pending = messages[-1] if messages else None
        if mode == "manual" and isinstance(pending, ModelRequest) and not pending.parts:
            messages = messages[:-1]
        else:
            pending = None
        compaction_id = f"cmp_{uuid4().hex[:12]}"
        tokens_before = estimate_context_tokens(
            messages,
            self.tokenizer,
            model_request_parameters=request.conversation_request.parameters,
        )
        started = CompactionStarted(
            compaction_id=compaction_id,
            mode=mode,
            tokens_before=tokens_before,
            messages_before=len(messages),
            focus=request.focus,
        )
        announced = False

        async def announce() -> None:
            nonlocal announced
            if not announced:
                await ctx.emit(started)
                announced = True

        async def stream_summary(
            _summary_ctx: RunContext[object],
            stream: AsyncIterable[AgentStreamEvent],
        ) -> None:
            await announce()
            async for event in stream:
                delta = _summary_text_delta(event)
                if delta:
                    await ctx.emit(
                        CompactionSummaryChunkEvent(compaction_id=compaction_id, delta=delta)
                    )

        conversation = request.conversation_request
        summarizer = SummarizingCompaction[AgentDepsT](
            model=self.summarizer_model,
            model_settings=(
                self.summarizer_model_settings
                if self.summarizer_model_settings is not None
                else conversation.settings
            ),
            keep_messages=self.keep_messages,
            keep_tokens=self.keep_tokens,
            tokenizer=self.tokenizer,
            preserve_first_user_message=True,
            incremental=True,
            event_stream_handler=stream_summary,
        )
        if request.focus:
            summarizer = summarizer.with_focus(request.focus)

        # The summarizer charges its requests to the shared run usage directly.
        cost_before = ctx.usage.cost
        try:
            compacted = await summarizer.compact(
                messages,
                replace(ctx, model=conversation.model, model_settings=conversation.settings),
            )
        except asyncio.CancelledError:
            with anyio.CancelScope(shield=True):
                await announce()
                await ctx.emit(
                    CompactionCancelled(
                        compaction_id=compaction_id,
                        mode=mode,
                        tokens_before=tokens_before,
                        messages_before=len(messages),
                        focus=request.focus,
                    )
                )
            raise
        except Exception as exc:
            await announce()
            await ctx.emit(
                CompactionFailed(
                    compaction_id=compaction_id,
                    mode=mode,
                    error=str(exc) or type(exc).__name__,
                    tokens_before=tokens_before,
                    messages_before=len(messages),
                    focus=request.focus,
                )
            )
            raise

        if compacted == messages:
            return None

        part = next(
            part
            for message in reversed(compacted)
            for part in reversed(message.parts)
            if isinstance(part, CompactionPart)
        )
        heuristic_before = estimate_token_count(messages, self.tokenizer)
        heuristic_after = estimate_token_count(compacted, self.tokenizer)
        # Scale proportionally from the provider-anchored `tokens_before` rather than
        # subtracting `(heuristic_before - heuristic_after)`: any per-token heuristic
        # underestimate across removed messages would otherwise remain stuck in `tokens_after`.
        if heuristic_before > 0 and tokens_before > 0:
            tokens_after = max(
                round(tokens_before * (heuristic_after / heuristic_before)), heuristic_after
            )
            tokens_after = min(tokens_after, tokens_before)
        else:
            tokens_after = heuristic_after
        cost_after = ctx.usage.cost
        cost = (
            cost_after - (cost_before or Decimal(0))
            if mode == "manual" and cost_after is not None
            else None
        )
        await announce()
        await ctx.emit(
            CompactionCompleted(
                compaction_id=compaction_id,
                mode=mode,
                tokens_before=tokens_before,
                tokens_after=tokens_after,
                messages_before=len(messages),
                messages_after=len(compacted),
                focus=request.focus,
                summary=part.content,
                cost=cost,
            )
        )
        if pending is not None:
            compacted = [*compacted, pending]
        return CompactionResult(messages=compacted, part=part, handler="hrns.summarizing")

    async def _handle_compact_command(self, ctx: CommandContext[AgentDepsT]) -> CommandHandled:
        if not ctx.history:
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

        reported_failure = False

        async def forward_events(
            _run_ctx: RunContext[AgentDepsT],
            stream: AsyncIterable[AgentStreamEvent],
        ) -> None:
            nonlocal reported_failure
            async for event in stream:
                if isinstance(event, CompactionFailed):
                    reported_failure = True
                if isinstance(event, CapabilityEvent):
                    await ctx.emit(event)

        usage = RunUsage()
        agent: Agent[AgentDepsT, str] = Agent(model, deps_type=type(ctx.deps), capabilities=[self])
        try:
            result = await agent.compact_history(
                ctx.history,
                focus=ctx.arguments.strip() or None,
                conversation_id=ctx.session_id,
                deps=ctx.deps,
                model_settings=(
                    self.summarizer_model_settings
                    if self.summarizer_model_settings is not None
                    else ctx.model_settings
                ),
                usage=usage,
                event_stream_handler=forward_events,
            )
        except Exception:
            if not reported_failure:
                raise
            return CommandHandled(usage=usage, cost=usage.cost)

        if not result.compactions:
            return CommandHandled(
                notice=CommandNotice(
                    severity="info",
                    title="Nothing to compact yet",
                    description="Conversation is still within the retained recent window.",
                )
            )
        ctx.replace_history(result.all_messages())
        return CommandHandled(usage=usage, cost=usage.cost)
