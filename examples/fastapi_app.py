"""Mount ACP on a FastAPI app.

Run with:

    DEEPSEEK_API_KEY=... uvicorn examples.fastapi_app:app --reload

Sessions default to ``deepseek-flash`` and can switch to ``deepseek-pro`` over
ACP. Provider keys stay server-side (read from ``DEEPSEEK_API_KEY``); the
client never sends an API key with a prompt.

Reasoning effort is a session config option too: the resolver advertises one
``thought_level`` select and turns the client's choice into ``thinking`` model
settings before every request, so it can change between turns — or mid-turn, on
the model request that follows a tool call.

The app also exposes one client-manageable provider, so a client can route these
models through its own OpenAI-compatible gateway with ``providers/set`` (the
terminal client's ``/providers``). That routing lives in this process only.

Two skills are defined in Python rather than on disk: a deployment can ship a fixed
skill library with the app, and the client sees them in ``/skills`` exactly like
discovered ones. The agent loads one itself with ``load_capability``, or a person
writes ``$release-notes`` in the composer.

Capabilities can also advertise ACP slash commands via ``available_commands_update``:
this example attaches ``Compaction()`` (automatic summarizing compaction plus ``/compact``)
and ``SlashCommands`` (``/status`` handled directly on the server, and ``/review``
expanding into a structured prompt for the model).

The agent also installs the ACP client filesystem and terminal toolsets. A client
that connects with ``client_io = "all"`` (the terminal's default) gives it
``read_file``, ``write_file``, and ``run_command`` against the client's machine;
``"read"`` advertises only reads, and ``"off"`` gives it no client tools. This
example has no server-side ``Coder``, so those are its only file and command tools.
"""

from __future__ import annotations

import os
from collections.abc import Mapping, Sequence
from contextlib import asynccontextmanager
from dataclasses import dataclass

from fastapi import FastAPI
from pydantic_ai.agent import AbstractAgent, Agent
from pydantic_ai.models.openai import OpenAIChatModel
from pydantic_ai.providers.deepseek import DeepSeekProvider
from pydantic_ai.providers.openai import OpenAIProvider
from pydantic_ai.settings import ModelSettings
from pydantic_ai_skills import Skill, SkillResource
from starlette.requests import HTTPConnection

from hrns.server import HrnsServer
from hrns.server.acp import (
    AcpAttachmentConfig,
    AcpSession,
    DeletableSessionStore,
    InMemorySessionStore,
    ListableSessionStore,
    SessionAccess,
    SessionContext,
    SessionSummary,
    StoredSession,
    acp_filesystem,
    acp_terminal,
)
from hrns.server.capabilities import (
    AskUser,
    CommandContext,
    CommandHandled,
    CommandPrompt,
    Compaction,
    Plan,
    Skills,
    SlashCommand,
    SlashCommands,
)
from hrns.server.models import (
    ModelChoice,
    ProviderModelResolver,
    ResolvedModel,
    SettingChoice,
    SettingOption,
)
from hrns.server.providers import (
    ProviderConfig,
    ProviderDescriptor,
    ProviderRoute,
)
from hrns.server.reasoning import native_efforts

_DEEPSEEK_BASE_URL = "https://api.deepseek.com"

# ACP model switching is opt-in: the first id is each session's default. ACP
# advertises string ids, so keep the mapping from each advertised id to the model
# name the provider wants, and build the model per run in the resolver below.
# Building it lazily keeps this module importable without ``DEEPSEEK_API_KEY``; the
# missing key surfaces when a turn actually runs.
_MODEL_NAMES = {
    "deepseek-flash": "deepseek-flash",
    "deepseek-pro": "deepseek-v4-pro",
}

_EFFORT_COPY: dict[str, tuple[str, str]] = {
    "default": ("Default", "Let DeepSeek choose its default reasoning effort."),
    "off": ("Off", "Answer without reasoning; fastest and cheapest."),
    "low": ("Low", "Light reasoning for straightforward edits."),
    "high": ("High", "Deeper reasoning for harder problems."),
    "max": ("Max", "Maximum reasoning depth."),
}

# One provider covers every model above, because they share an endpoint. It speaks
# the OpenAI protocol, so a client may point it at any OpenAI-compatible gateway.
# ``required`` says this deployment cannot run without it.
_PROVIDER_ID = "deepseek"


class ExampleModelResolver(ProviderModelResolver):
    """The example's models, plus the one provider a client may reroute.

    One object answers everything ACP asks: which models to advertise, how a selection
    resolves for a run, which settings a model offers and what they mean, and which
    providers exist and what they currently point at.
    """

    def __init__(self) -> None:
        super().__init__(
            [
                ProviderDescriptor(
                    provider_id=_PROVIDER_ID,
                    supported=("openai",),
                    required=True,
                    current=ProviderRoute(api_type="openai", base_url=_DEEPSEEK_BASE_URL),
                )
            ]
        )

    def list_models(self) -> Sequence[ModelChoice]:
        return [
            ModelChoice(model_id=model_id, name=model_id, provider_id=_PROVIDER_ID)
            for model_id in _MODEL_NAMES
        ]

    def build_model(self, model_id: str, config: ProviderConfig | None) -> ResolvedModel:
        name = _MODEL_NAMES.get(model_id)
        if name is None:
            # Unknown ids fall back to Pydantic AI's own resolver via the unchanged string.
            return ResolvedModel(model=model_id)
        api_key = os.environ.get("DEEPSEEK_API_KEY", "")
        if config is None:
            # The client has not configured routing, so the deployment endpoint stands.
            return ResolvedModel(
                model=OpenAIChatModel(name, provider=DeepSeekProvider(api_key=api_key))
            )
        # The client's gateway: same model, its base URL, its headers. Headers are model
        # settings in Pydantic AI, not provider arguments.
        return ResolvedModel(
            model=OpenAIChatModel(
                name, provider=OpenAIProvider(base_url=config.route.base_url, api_key=api_key)
            ),
            settings=ModelSettings(extra_headers=dict(config.headers)) if config.headers else None,
        )

    def _efforts(self, model_id: str) -> dict[str, ModelSettings]:
        model_name = _MODEL_NAMES.get(model_id)
        # A client gateway supplies its own model capabilities.
        if model_name is None or self.current_config(_PROVIDER_ID) is not None:
            return {}
        return native_efforts("deepseek", model_name, _DEEPSEEK_BASE_URL, {}, {})

    def list_options(self, model_id: str) -> Sequence[SettingOption]:
        """Advertise the verified native DeepSeek efforts for this model."""
        efforts = self._efforts(model_id)
        if not efforts:
            return ()
        return [
            SettingOption(
                id="effort",
                name="Reasoning Effort",
                category="thought_level",
                description="How much the model reasons before it answers.",
                choices=[
                    SettingChoice(
                        value=value,
                        name=name,
                        description=description,
                        is_default=value == "default",
                    )
                    for value, (name, description) in _EFFORT_COPY.items()
                    if value == "default" or value in efforts
                ],
            )
        ]

    def resolve_settings(
        self, model_id: str, setting_selections: Mapping[str, str]
    ) -> ModelSettings:
        """Turn the session's effort choice into a settings delta for each request."""
        value = setting_selections.get("effort")
        if value in (None, "default"):
            return ModelSettings()
        efforts = self._efforts(model_id)
        settings = efforts.get(value)
        if settings is None:
            choices = ", ".join(("default", *efforts))
            raise ValueError(
                f"Reasoning effort {value!r} is unsupported for {model_id!r}. Choose {choices}."
            )
        return settings


#: Hard-coded skills, shipped with the app rather than discovered on disk. A deployment
#: can bake its house workflows into the binary this way; the client can list and invoke
#: them, and the model can load them through ``load_capability``.
_RELEASE_NOTES = Skill(
    name="release-notes",
    description=(
        "Write release notes from a list of merged changes, grouped by user impact and "
        "using the team's house style."
    ),
    content="""# Release notes

Turn the changes you are given into notes a customer can read.

1. Group changes under **New**, **Improved**, and **Fixed**. Leave out a group with no entries.
2. Write each line in the present tense, from the user's point of view: "Sessions survive a
   reconnect", not "Fixed a bug in the reconnect handler".
3. Name the affected surface (terminal, server, API) when a reader could not guess it.
4. End with a one-sentence upgrade note if anything requires an action.

Follow the style guide resource when a rule here is ambiguous.
""",
    resources=[
        SkillResource(
            name="style-guide",
            content="""# Style guide

- One sentence per change, at most 120 characters.
- No internal ticket ids, branch names, or author names.
- Prefer "you" over "the user".
- Say what changed, not how it was implemented.
""",
        )
    ],
)

_INCIDENT_REVIEW = Skill(
    name="incident-review",
    description=(
        "Run a blameless incident review: build a timeline, separate trigger from cause, "
        "and produce follow-up actions with owners."
    ),
    content="""# Incident review

1. Build a timeline from the first signal to recovery, with timestamps and sources.
2. Separate the **trigger** (what changed) from the **causes** (why the system allowed
   it to matter). Name the missing safeguard, not the person.
3. List what went well: detection, rollback, communication.
4. Produce follow-up actions. Each one needs an owner, a due date, and a check that
   proves it worked.
5. State what would have caught this earlier, and whether it is worth the cost.
""",
)

#: The capability the example ships: only the two programmatic skills, no disk discovery.
_EXAMPLE_SKILLS = Skills(skills=(_RELEASE_NOTES, _INCIDENT_REVIEW))

resolver = ExampleModelResolver()


@dataclass(frozen=True)
class Principal:
    user_id: str
    read_only: bool = False


async def authenticate(connection: HTTPConnection) -> Principal | None:
    """Resolve each connection's identity and permissions from its token."""
    token = connection.headers.get("authorization")
    if token == "Bearer example-token":
        return Principal(user_id="example-user")
    if token == "Bearer example-readonly-token":
        return Principal(user_id="example-user", read_only=True)
    return None


def require_principal(principal: Principal | None) -> Principal:
    if principal is None:
        raise PermissionError
    return principal


class UserSessionStore(ListableSessionStore[Principal], DeletableSessionStore[Principal]):
    """Process-local per-user partitions; filtering precedes pagination."""

    def __init__(self) -> None:
        self._stores: dict[str, InMemorySessionStore[Principal]] = {}
        self._owners: dict[str, str] = {}

    def _store(self, principal: Principal) -> InMemorySessionStore[Principal]:
        return self._stores.setdefault(principal.user_id, InMemorySessionStore[Principal]())

    async def create(self, session_id: str, *, cwd: str, principal: Principal | None) -> None:
        user = require_principal(principal)
        if user.read_only:
            raise PermissionError
        await self._store(user).create(session_id, cwd=cwd, principal=user)
        self._owners[session_id] = user.user_id

    async def save(self, session_id: str, session: StoredSession) -> None:
        await self._stores[self._owners[session_id]].save(session_id, session)

    async def load(
        self, session_id: str, *, principal: Principal | None, operation: SessionAccess
    ) -> StoredSession | None:
        user = require_principal(principal)
        if self._owners.get(session_id) != user.user_id:
            return None
        if user.read_only and operation not in {"session/load", "ag-ui/snapshot", "ag-ui/events"}:
            raise PermissionError
        return await self._store(user).load(session_id, principal=user, operation=operation)

    async def list_sessions(
        self, *, principal: Principal | None, cwd: str | None = None, cursor: str | None = None
    ) -> tuple[Sequence[SessionSummary], str | None]:
        user = require_principal(principal)
        return await self._store(user).list_sessions(principal=user, cwd=cwd, cursor=cursor)

    async def delete(self, session_id: str, *, principal: Principal | None) -> None:
        user = require_principal(principal)
        if user.read_only or self._owners.get(session_id) != user.user_id:
            raise PermissionError
        await self._store(user).delete(session_id, principal=user)
        self._owners.pop(session_id, None)


def _handle_status(ctx: CommandContext[None]) -> CommandHandled:
    """Example server-side slash command that replies without invoking the model."""
    return CommandHandled(
        message=(
            f"Session `{ctx.session_id}` in `{ctx.cwd}` — "
            f"{len(ctx.history)} messages in model history."
        )
    )


def _handle_review(ctx: CommandContext[None]) -> CommandPrompt:
    """Example slash command that rewrites into a structured prompt for the agent."""
    target = ctx.arguments.strip() or "the current changes"
    return CommandPrompt(
        text=(
            f"Review {target}. Focus on correctness bugs, edge cases, and missing error "
            "handling, and keep findings concise with file/line references."
        )
    )


_EXAMPLE_COMMANDS = SlashCommands[None](
    commands=(
        SlashCommand(
            name="status",
            description="Show session id, workspace, and message history count",
            handler=_handle_status,
        ),
        SlashCommand(
            name="review",
            description="Ask the agent for a focused code review",
            input_hint="optional file or topic",
            handler=_handle_review,
        ),
    )
)


def agent_factory(session: SessionContext) -> AbstractAgent[None, str]:
    # Plan emits native ACP plan_update / plan_removed updates for the client's Plan
    # panel; AskUser travels as a form elicitation whenever the client advertises one.
    # Skills advertises the two programmatic skills on ``session/new`` and expands a
    # ``$release-notes`` reference without a model round trip. Compaction opts
    # this agent into automatic tiered compaction plus ``/compact``, and
    # _EXAMPLE_COMMANDS advertises ``/status`` and ``/review`` over ACP.
    return Agent(
        deps_type=type(None),
        capabilities=[Plan(), AskUser(), _EXAMPLE_SKILLS, Compaction(), _EXAMPLE_COMMANDS],
    )


def attachment_config(session: AcpSession) -> AcpAttachmentConfig[None]:
    """Add the client's filesystem and terminal as tools for this attachment.

    ``client_io`` only advertises ACP ``fs/`` and ``terminal/`` capabilities. They
    become model tools only when the agent installs the matching toolsets, which is
    why this hook exists: the factory above has no ``Coder``, so these are the
    agent's only file and command tools. ``client_io = "read"`` yields ``read_file``;
    ``"all"`` adds client-backed ``write_file`` and ``run_command``.
    """
    toolsets = [
        toolset
        for toolset in (acp_filesystem(session), acp_terminal(session))
        if toolset is not None
    ]
    return AcpAttachmentConfig(toolsets=toolsets)


server = HrnsServer[Principal]()
coder = server.add_agent(
    "coder",
    factory=agent_factory,
    session_store=UserSessionStore(),
    model_resolver=resolver,
    attachment_config=attachment_config,
)


@asynccontextmanager
async def lifespan(app: FastAPI):
    async with server:
        yield


app = FastAPI(title="hrns example", lifespan=lifespan)
server.mount_acp(app, prefix="/acp", authenticate=authenticate)
server.mount_ag_ui(app, prefix="/ag-ui", authenticate=authenticate)


if __name__ == "__main__":
    import uvicorn

    uvicorn.run("examples.fastapi_app:app", host="0.0.0.0", port=8000)
