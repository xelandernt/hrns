"""Built-in and capability slash-command dispatch for SessionRuntime."""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import replace
from decimal import Decimal
from functools import partial
from typing import TYPE_CHECKING, Generic
from uuid import uuid4

import acp
import anyio
from acp import schema
from pydantic_ai import CapabilityEvent, UsageLimitExceeded, capture_run_messages
from pydantic_ai.capabilities import CapabilityOrdering, Hooks
from pydantic_ai.messages import (
    ModelMessage,
    PartDeltaEvent,
    PartStartEvent,
    TextPart,
    TextPartDelta,
    ToolCallPart,
)
from pydantic_ai.models import Model, ModelRequestContext
from pydantic_ai.output import OutputDataT
from pydantic_ai.run import AgentRunResultEvent
from pydantic_ai.settings import ModelSettings, merge_model_settings
from pydantic_ai.tools import AgentDepsT, RunContext, ToolDefinition
from pydantic_ai.usage import RunUsage, UsageLimits

from hrns.server.capabilities import (
    CommandContext,
    CommandHandled,
    CommandNotice,
    CommandPrompt,
    NoticeSeverity,
    PlanStore,
    SlashCommand,
    bind_invoked_skills,
    bind_plan_store,
    bind_session_title,
    find_slash_commands,
    parse_slash_command,
)
from hrns.server.capabilities.commands import run_command_handler

from ..models import merge_settings
from . import updates
from .content import PromptContentBlock
from .runtime_messages import SubagentMessageError
from .runtime_shells import ShellStopError
from .runtime_types import (
    _accumulate_captured_usage,
    _finish_reason_to_stop_reason,
    _to_acp_usage,
    _TurnState,
)
from .serialize import chunk_text
from .session import SessionState

if TYPE_CHECKING:
    from pydantic_ai.capabilities.hooks import WrapToolExecuteHandler

    from .runtime import SessionRuntime

_BTW_PROMPT_PREFIX = (
    "The user is asking a quick, one-shot side question grounded in the conversation so far. "
    "Answer directly and concisely from the existing context without calling tools or taking "
    "actions. Do not continue or execute work from the main conversation.\n\n"
    "Side question:\n"
)


#: The built-in command that messages a subagent.
TELL_COMMAND = "tell"
#: The built-in command that stops a background command of the agent.
STOP_SHELL_COMMAND = "stop-shell"


class SessionCommandsController(Generic[AgentDepsT, OutputDataT]):
    """Matches and executes built-in (``/btw``, ``/tell``, ``/stop-shell``) and capability slash commands."""

    def __init__(self, runtime: SessionRuntime[AgentDepsT, OutputDataT]) -> None:
        self._runtime = runtime

    def _builtin_slash_commands(self) -> tuple[SlashCommand[AgentDepsT], ...]:
        btw = SlashCommand[AgentDepsT](
            name="btw",
            description="Ask a quick, tool-free side question using session context",
            input_hint="question",
        )
        commands = [btw]
        has_subagents = self._runtime.active_subagents_capability() is not None
        if has_subagents:
            commands.append(
                SlashCommand[AgentDepsT](
                    name=TELL_COMMAND,
                    description="Send a message to a background subagent, running or finished",
                    input_hint="subagent message",
                )
            )
        # A subagent can have a shell when the main agent has none.
        if has_subagents or self._runtime.has_shell():
            commands.append(
                SlashCommand[AgentDepsT](
                    name=STOP_SHELL_COMMAND,
                    description="Stop a command the agent runs in the background",
                    input_hint="tool call ID",
                )
            )
        return tuple(commands)

    def slash_commands(self) -> tuple[SlashCommand[AgentDepsT], ...]:
        state = self._runtime.maybe_state
        extra = state.config.capabilities if state is not None and state.config.capabilities else ()
        commands = find_slash_commands(self._runtime.agent, extra)
        seen = {command.name.lower() for command in commands}
        builtins = tuple(
            command
            for command in self._builtin_slash_commands()
            if command.name.lower() not in seen
        )
        return (*commands, *builtins)

    def _find_slash_command(
        self, prompt: Sequence[PromptContentBlock]
    ) -> tuple[SlashCommand[AgentDepsT], str] | None:
        if len(prompt) != 1 or not isinstance(prompt[0], schema.TextContentBlock):
            return None
        parsed = parse_slash_command(prompt[0].text)
        if parsed is None:
            return None
        name, arguments = parsed
        key = name.lower()
        for command in self.slash_commands():
            if command.name.lower() == key:
                return command, arguments
        return None

    def match_builtin_command(self, prompt: Sequence[PromptContentBlock]) -> tuple[str, str] | None:
        """Return ``(name, arguments)`` if ``prompt`` invokes a built-in slash command."""
        matched = self._find_slash_command(prompt)
        if matched is None or matched[0].handler is not None:
            return None
        name = matched[0].name.lower()
        if any(command.name.lower() == name for command in self._builtin_slash_commands()):
            return name, matched[1]
        return None

    def match_handled_command(
        self, prompt: Sequence[PromptContentBlock]
    ) -> tuple[SlashCommand[AgentDepsT], str] | None:
        """Return ``(command, arguments)`` if ``prompt`` invokes a capability-handled command."""
        matched = self._find_slash_command(prompt)
        if matched is None or matched[0].handler is None:
            return None
        return matched

    def is_slash_command(self, prompt: Sequence[PromptContentBlock]) -> bool:
        """Return whether ``prompt`` matches a built-in or capability-handled slash command."""
        return (
            self.match_builtin_command(prompt) is not None
            or self.match_handled_command(prompt) is not None
        )

    def requires_model_for_prompt(self, prompt: Sequence[PromptContentBlock]) -> bool:
        """Return whether admitting ``prompt`` requires a ready, configured model upfront.

        Regular prompts, built-in model commands (``/btw``), and capability commands that
        declare ``requires_model=True`` check model readiness at prompt admission. Model-free
        capability commands (such as ``/status``) defer the check so they can succeed even
        before a provider/model is configured; if a handler falls through into the agent loop
        (by returning ``CommandPrompt`` or ``None``), the turn validates setup before calling
        the model.
        """
        handled = self.match_handled_command(prompt)
        if handled is not None:
            return handled[0].requires_model
        # A running subagent reads a message on its own model.
        return self.match_immediate(prompt) is None

    def match_immediate(
        self, prompt: Sequence[PromptContentBlock]
    ) -> Callable[[], Awaitable[schema.PromptResponse]] | None:
        """Return the work of a command that runs at once, whatever the main agent is doing."""
        matched = self.match_builtin_command(prompt)
        if matched is None:
            return None
        name, arguments = matched
        if name == TELL_COMMAND:
            return partial(self._tell_subagent, arguments)
        if name == STOP_SHELL_COMMAND:
            return partial(self._stop_shell, arguments)
        return None

    async def _stop_shell(self, arguments: str) -> schema.PromptResponse:
        """Stop a background command, or tell the user why it cannot be stopped."""
        try:
            await self._runtime.shells.stop(arguments.strip())
        except ShellStopError as exc:
            await self._deliver_notice(
                "No command was stopped", severity="warning", description=str(exc)
            )
        await self._runtime.delivery.flush()
        return schema.PromptResponse(stop_reason="end_turn")

    async def _tell_subagent(self, arguments: str) -> schema.PromptResponse:
        """Send the user's message to a subagent, or tell the user why it cannot be sent."""
        words = arguments.split(maxsplit=1)
        try:
            if len(words) < 2:
                raise SubagentMessageError("Use /tell <subagent> <message>.")
            await self._runtime.subagents.messages.send_from_user(words[0], words[1])
        except SubagentMessageError as exc:
            await self._deliver_notice(
                "The message was not sent", severity="warning", description=str(exc)
            )
        await self._runtime.delivery.flush()
        return schema.PromptResponse(stop_reason="end_turn")

    async def _deliver_text(self, text: str) -> None:
        """Deliver a live-only agent message without recording it in the transcript."""
        for chunk in chunk_text(text):
            await self._runtime.deliver_update(updates.update_agent_message_text(chunk))

    async def report_failed_wake(self, error: Exception) -> None:
        """Tell the user that the agent could not continue with a background result."""
        await self._deliver_notice(
            "Could not continue with a background result",
            severity="error",
            description=f"{str(error).rstrip('.')}. Send a message to try again.",
        )

    async def report_held_results(self, source: str) -> None:
        """Tell the user that background results wait because the usage limits are reached."""
        await self._deliver_notice(
            f"{source} finished after the usage limit was reached",
            severity="warning",
            description="Send a message to continue with its result.",
        )

    async def _deliver_notice(
        self,
        title: str,
        *,
        severity: NoticeSeverity | str = "info",
        description: str | None = None,
        meta: dict[str, object] | None = None,
    ) -> None:
        """Deliver a live-only notice, falling back to an agent message when unsupported."""
        if self._runtime.delivery.supports_notices():
            await self._runtime.deliver_update(
                updates.update_notice(title, severity=severity, description=description, meta=meta)
            )
            return
        await self._deliver_text(updates.notice_fallback_text(title, description))

    async def handle_btw_command(
        self,
        state: SessionState[AgentDepsT],
        prompt: Sequence[PromptContentBlock],
        arguments: str,
        *,
        message_id: str | None = None,
    ) -> schema.PromptResponse:
        message_id = message_id or f"msg_{uuid4().hex}"
        for block in prompt:
            await self._runtime.deliver_update(
                updates.update_user_message(block, message_id=message_id)
            )
        question = arguments.strip()
        if not question:
            await self._deliver_notice(
                "Use /btw <question> to ask a side question.",
                severity="warning",
            )
            return schema.PromptResponse(stop_reason="end_turn")

        await self._runtime.config.ensure_model_ready(state.model)
        resolved_model = self._runtime.config.resolve_run_model(state)
        config = state.config
        # Snapshot committed history without mutating session state or transcript.
        history = list(state.history)
        run_input = f"{_BTW_PROMPT_PREFIX}{question}"

        async def enforce_tool_choice_none(
            _ctx: RunContext[AgentDepsT], request_context: ModelRequestContext
        ) -> ModelRequestContext:
            # Keep declared function tools intact so Bedrock Converse accepts historical
            # toolUse/toolResult blocks and Anthropic/OpenAI preserve the prompt cache prefix;
            # enforce tool-free replies via tool_choice='none' plus a hard execution block below.
            params = replace(
                request_context.model_request_parameters,
                output_tools=[],
                allow_text_output=True,
            )
            settings = merge_model_settings(
                request_context.model_settings, ModelSettings(tool_choice="none")
            )
            return replace(
                request_context,
                model_settings=settings,
                model_request_parameters=params,
            )

        async def block_tool_execute(
            _ctx: RunContext[AgentDepsT],
            *,
            call: ToolCallPart,
            tool_def: ToolDefinition,
            args: dict[str, object],
            handler: WrapToolExecuteHandler,
        ) -> str:
            return "Tool execution is disabled for /btw side questions."

        tool_free = Hooks[AgentDepsT](
            prepare_model_request=enforce_tool_choice_none,
            tool_execute=block_tool_execute,
            ordering=CapabilityOrdering(position="innermost"),
        )
        result = None
        streamed_any = False
        native_run_id = uuid4().hex
        captured: list[ModelMessage] = []
        try:
            with (
                bind_plan_store(PlanStore(items=state.plan.items)),
                bind_session_title(self._runtime.rename),
                bind_invoked_skills(set(state.invoked_skills)),
                capture_run_messages() as captured,
            ):
                # Intentionally bypass observer: /btw is an ephemeral side question that
                # must not append to the session's canonical AG-UI message stream.
                async with self._runtime.agent.run_stream_events(
                    run_input,
                    message_history=history,
                    conversation_id=state.session_id,
                    run_id=native_run_id,
                    output_type=str,
                    deps=config.deps,
                    capabilities=[*(config.capabilities or ()), tool_free],
                    workspace=config.workspace,
                    model=resolved_model.model if resolved_model is not None else None,
                    model_settings=self._runtime.config.run_settings(state, resolved_model),
                    usage_limits=UsageLimits(request_limit=1),
                ) as stream:
                    async for event in stream:
                        if isinstance(event, AgentRunResultEvent):
                            result = event.result
                        elif isinstance(event, PartStartEvent):
                            part = event.part
                            if isinstance(part, TextPart) and part.content:
                                streamed_any = True
                                await self._deliver_text(part.content)
                        elif isinstance(event, PartDeltaEvent):
                            delta = event.delta
                            if isinstance(delta, TextPartDelta) and delta.content_delta:
                                streamed_any = True
                                await self._deliver_text(delta.content_delta)
        except UsageLimitExceeded:
            # Defense-in-depth: if a model without native tool_choice='none' attempted a
            # tool call anyway, block_tool_execute prevented execution and request_limit=1
            # stopped the loop before a second request.
            usage = RunUsage()
            last_response = _accumulate_captured_usage(usage, captured, history)
            if usage.cost is not None:
                state.cost = (state.cost or Decimal(0)) + usage.cost
            await self._runtime.events.emit_usage(state, response=last_response)
            if not streamed_any:
                await self._deliver_notice(
                    "Could not answer without calling tools",
                    severity="warning",
                    description="Ask in the main session instead.",
                )
            return schema.PromptResponse(
                stop_reason="end_turn",
                usage=_to_acp_usage(usage) if last_response is not None else None,
            )

        assert result is not None, "run_stream_events always yields a final result event"
        if result.usage.cost is not None:
            state.cost = (state.cost or Decimal(0)) + result.usage.cost
        await self._runtime.events.emit_usage(state, response=result.response)
        stop_reason = _finish_reason_to_stop_reason(result.response.finish_reason)
        return schema.PromptResponse(stop_reason=stop_reason, usage=_to_acp_usage(result.usage))

    async def _resolve_command_model(
        self, state: SessionState[AgentDepsT], *, required: bool
    ) -> tuple[Model | str | None, ModelSettings]:
        """Resolve the session's model and settings for a capability slash command.

        When ``required`` is ``False``, expected model-unavailability errors fall back to the
        agent's base model and empty settings so model-free commands can run before setup.
        """
        if not required and state.model is None:
            return self._runtime.agent.model, ModelSettings()
        await self._runtime.config.ensure_model_ready(state.model)
        try:
            resolved_model = self._runtime.config.resolve_run_model(state)
            effective_model = (
                resolved_model.model if resolved_model is not None else self._runtime.agent.model
            )
            effective_settings = self._runtime.config.resolver_settings(state)
            if resolved_model is not None and resolved_model.settings is not None:
                effective_settings = (
                    merge_settings(resolved_model.settings, effective_settings)
                    or effective_settings
                )
            return effective_model, effective_settings
        except (acp.RequestError, ValueError):
            if required:
                raise
            return self._runtime.agent.model, ModelSettings()

    async def dispatch_slash_command(
        self,
        state: SessionState[AgentDepsT],
        turn: _TurnState,
        prompt: Sequence[PromptContentBlock],
        command: SlashCommand[AgentDepsT],
        arguments: str,
        *,
        message_id: str | None = None,
    ) -> tuple[schema.PromptResponse | None, str | None]:
        """Run a matched capability slash command.

        Returns ``(prompt_response, rewritten_text)``: a non-``None`` response completes the
        turn immediately; otherwise the caller continues into the normal agent loop (with
        ``rewritten_text`` replacing the prompt when provided).
        """
        config = state.config
        effective_model, effective_settings = await self._resolve_command_model(
            state, required=command.requires_model
        )

        new_history: list[ModelMessage] | None = None
        recorded_user = False

        async def ensure_user_recorded() -> None:
            nonlocal recorded_user
            if not recorded_user:
                recorded_user = True
                await self._runtime.record_user_blocks(turn, prompt, message_id=message_id)

        def replace_history(messages: list[ModelMessage]) -> None:
            nonlocal new_history
            new_history = list(messages)

        async def emit(event: CapabilityEvent) -> None:
            await ensure_user_recorded()
            await self._runtime.events.emit_event(turn, event)

        async def emit_text(text: str) -> None:
            await ensure_user_recorded()
            await self._runtime.events.emit_text(turn, text, thought=False)

        async def emit_notice(notice: CommandNotice) -> None:
            if self._runtime.delivery.supports_notices():
                await self._deliver_notice(
                    notice.title,
                    severity=notice.severity,
                    description=notice.description,
                )
                return
            # Per ACP session-notices RFD, falling back to an agent message uses normal
            # message-history semantics so older v1 clients still see it.
            await ensure_user_recorded()
            await self._runtime.events.emit_text(
                turn,
                updates.notice_fallback_text(notice.title, notice.description),
                thought=False,
            )

        command_ctx = CommandContext[AgentDepsT](
            session_id=state.session_id,
            cwd=state.cwd,
            command=command.name,
            arguments=arguments,
            history=list(state.history),
            deps=config.deps,
            model=effective_model,
            model_settings=effective_settings,
            emit=emit,
            emit_text=emit_text,
            emit_notice=emit_notice,
            replace_history=replace_history,
        )
        try:
            result = await run_command_handler(command, command_ctx)
        except asyncio.CancelledError:
            with anyio.CancelScope(shield=True):
                await self._runtime.events.finish_outstanding_compactions(
                    turn, status="cancelled", record=True
                )
                if turn.updates or new_history is not None:
                    await self._runtime.commit_turn(state, turn)
            return schema.PromptResponse(stop_reason="cancelled"), None
        if isinstance(result, CommandHandled):
            if result.notice is not None:
                await emit_notice(result.notice)
            if result.message:
                await ensure_user_recorded()
                await self._runtime.events.emit_text(turn, result.message, thought=False)
            if new_history is not None:
                state.history = new_history
                await self._runtime.invalidate_cursors(turn)
            if result.cost is not None:
                state.cost = (state.cost or Decimal(0)) + result.cost
            if turn.updates or new_history is not None or result.cost is not None:
                try:
                    await self._runtime.commit_turn(state, turn)
                except asyncio.CancelledError:
                    return schema.PromptResponse(stop_reason="cancelled"), None
            return (
                schema.PromptResponse(
                    stop_reason=result.stop_reason,
                    usage=_to_acp_usage(result.usage) if result.usage is not None else None,
                ),
                None,
            )
        if isinstance(result, CommandPrompt):
            return None, result.text
        return None, None
