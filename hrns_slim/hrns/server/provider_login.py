"""Local provider sign-in using the runtime's provider implementations."""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import Awaitable, Callable, Coroutine
from contextlib import suppress
from dataclasses import asdict, dataclass
from functools import lru_cache
from typing import TYPE_CHECKING, Literal
from uuid import uuid4

import acp
from acp import schema
from acp.interfaces import Client
from pydantic import AnyUrl, TypeAdapter, ValidationError

from hrns.shared.config import GITHUB_COPILOT_CLIENT_ID, ProviderEntry
from hrns.shared.config.credentials import (
    KEYRING_SERVICE,
    keyring_secret,
    provider_credential_account,
    store_secret,
    stored_secret,
)

if TYPE_CHECKING:
    from pydantic_ai.providers.openai_codex import OpenAICodexCredentials

LoginMethod = Literal["api-key", "copilot", "codex", "aws", "aws-sso"]

_METHOD_LABELS: dict[LoginMethod, tuple[str, str]] = {
    "api-key": ("API key", "Save an API key to the OS keyring."),
    "copilot": ("GitHub Copilot", "Sign in via GitHub device authorization."),
    "codex": ("ChatGPT (Codex)", "Sign in with ChatGPT OAuth."),
    "aws": ("AWS credentials", "Verify credentials from the active AWS credential chain."),
    "aws-sso": ("AWS SSO", "Sign in with AWS CLI SSO for the configured AWS profile."),
}


def auth_method_id(provider_name: str, method: LoginMethod) -> str:
    """Encode a provider name and login method into a stable ACP ``AuthMethod`` id."""
    return f"{provider_name}:{method}"


def parse_auth_method_id(method_id: str) -> tuple[str, LoginMethod] | None:
    """Decode an ACP ``AuthMethod`` id produced by :func:`auth_method_id`."""
    provider_name, sep, raw_method = method_id.rpartition(":")
    if not sep or not provider_name:
        return None
    if raw_method in ("api-key", "copilot", "codex", "aws", "aws-sso"):
        return provider_name, raw_method
    return None


def build_auth_method(
    provider_name: str,
    entry: ProviderEntry,
    method: LoginMethod,
    *,
    terminal_supported: bool,
) -> schema.AuthMethodAgent | schema.TerminalAuthMethod:
    """Build an ACP ``AuthMethod`` descriptor for one provider sign-in method."""
    label, description = _METHOD_LABELS[method]
    identifier = auth_method_id(provider_name, method)
    name = f"{provider_name} · {label}"
    if method == "aws-sso" and terminal_supported:
        return schema.TerminalAuthMethod(
            id=identifier,
            name=name,
            description=description,
            args=["--terminal-login", identifier],
        )
    return schema.AuthMethodAgent(
        id=identifier,
        name=name,
        description=description,
    )


@lru_cache(maxsize=1)
def _codex_credentials_adapter() -> TypeAdapter[OpenAICodexCredentials]:
    from pydantic_ai.providers.openai_codex import OpenAICodexCredentials

    return TypeAdapter(OpenAICodexCredentials)


def login_methods(provider_type: str) -> tuple[LoginMethod, ...]:
    match provider_type:
        case "github-copilot":
            return ("copilot",)
        case "openai-codex":
            return ("codex",)
        case "bedrock":
            return ("aws", "aws-sso")
        case _:
            return ("api-key",)


def login_account(name: str, entry: ProviderEntry) -> str:
    return provider_credential_account(name, entry.provider_id(name), entry.base_url)


def _save_secret(account: str, secret: str) -> None:
    if store_secret(account, secret) is None:
        raise ProviderLoginError("The OS keyring could not save the credential.")


@dataclass(frozen=True)
class CodexKeyring:
    account: str

    async def load(self) -> OpenAICodexCredentials:
        # Refresh tokens can rotate in another process.
        raw = await asyncio.to_thread(keyring_secret, KEYRING_SERVICE, self.account, fresh=True)
        if raw is None:
            raise ProviderLoginError("Sign in to Codex with /login.")
        try:
            return _codex_credentials_adapter().validate_json(raw)
        except ValidationError:
            raise ProviderLoginError(
                "The saved Codex credentials are invalid. Run /login."
            ) from None

    async def save(self, credentials: OpenAICodexCredentials) -> None:
        await asyncio.to_thread(_save_secret, self.account, json.dumps(asdict(credentials)))


class ProviderLoginError(ValueError):
    """A sign-in error safe to display to the user."""


class ProviderLogin:
    """A cancellable sign-in attempt with a result retained for its caller."""

    def __init__(
        self, *, refresh_models: Callable[[str], Awaitable[str | None]] | None = None
    ) -> None:
        self._refresh_models = refresh_models
        self._task: asyncio.Task[str | None] | None = None
        self._challenge: dict[str, object] = {}

    @property
    def active(self) -> bool:
        return self._task is not None and not self._task.done()

    def _track(self, task: asyncio.Task[str | None]) -> None:
        self._task = task
        # The terminal may disconnect before polling a failed attempt.
        task.add_done_callback(
            lambda finished: None if finished.cancelled() else finished.exception()
        )

    async def start(
        self, name: str, entry: ProviderEntry, method: LoginMethod, key: str | None
    ) -> dict[str, object]:
        if method not in login_methods(entry.provider_id(name)):
            raise ProviderLoginError("This sign-in method is unavailable for the provider.")
        if self.active:
            raise ProviderLoginError("Finish or cancel the current sign-in first.")
        self._challenge = {}
        account = login_account(name, entry)
        match method:
            case "api-key":
                if not key or not key.strip():
                    raise ProviderLoginError("Enter an API key.")
                task = asyncio.create_task(asyncio.to_thread(_save_secret, account, key.strip()))
                self._track(task)
                await asyncio.shield(task)
                self._task = None
                return {"done": True}
            case "copilot":
                from pydantic_ai.providers.github_copilot import GitHubCopilotOAuthFlow

                if entry.base_url:
                    raise ProviderLoginError(
                        "Remove the custom endpoint to sign in to GitHub Copilot."
                    )
                client_id = (
                    entry.copilot_client_id
                    or os.getenv("GITHUB_OAUTH_CLIENT_ID")
                    or GITHUB_COPILOT_CLIENT_ID
                )
                flow = GitHubCopilotOAuthFlow(client_id=client_id)

                async def copilot() -> str | None:
                    device = await flow.start()
                    self._challenge = {"url": device.verification_uri, "code": device.user_code}
                    credentials = await flow.wait_for_authorization()
                    await asyncio.to_thread(_save_secret, account, credentials.access_token)
                    return await self._refresh_models(name) if self._refresh_models else None

                self._track(asyncio.create_task(copilot()))
                return {}
            case "codex":
                from pydantic_ai.providers.openai_codex import OpenAICodexOAuthFlow

                codex_flow = OpenAICodexOAuthFlow()

                async def codex() -> str | None:
                    credentials = await asyncio.wait_for(
                        codex_flow.exchange_code_from_callback(), timeout=300
                    )
                    await CodexKeyring(account).save(credentials)
                    return await self._refresh_models(name) if self._refresh_models else None

                self._track(asyncio.create_task(codex()))
                return {"url": codex_flow.authorization_url()}
            case "aws" | "aws-sso":
                self._track(asyncio.create_task(_aws_login(entry, sso=method == "aws-sso")))
                return {}

    async def status(self) -> dict[str, object]:
        task = self._task
        if task is None:
            raise ProviderLoginError("No sign-in is in progress.")
        await asyncio.wait((task,), timeout=0.5)
        if self._task is not task:
            raise ProviderLoginError("The sign-in attempt has ended. Run /login to try again.")
        if not task.done():
            return {"done": False, **self._challenge}
        self._task = None
        self._challenge = {}
        try:
            warning = task.result()
        except ProviderLoginError:
            raise
        except Exception:
            raise ProviderLoginError(
                "Sign-in failed or expired. Run /login to try again."
            ) from None
        return {"done": True, "warning": warning}

    async def cancel(self) -> None:
        task = self._task
        if task is not None:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)
            if self._task is task:
                self._task = None
                self._challenge = {}


def codex_source(name: str, entry: ProviderEntry) -> CodexKeyring | None:
    account = login_account(name, entry)
    return CodexKeyring(account) if stored_secret(account) is not None else None


async def _aws_login(entry: ProviderEntry, *, sso: bool, interactive: bool = False) -> None:
    from boto3 import Session
    from botocore.exceptions import BotoCoreError, ClientError

    profile = entry.options.get("profile_name")
    region = entry.options.get("region_name")
    profile_name = profile if isinstance(profile, str) else None
    region_name = region if isinstance(region, str) else None

    def discover() -> None:
        session = Session(profile_name=profile_name, region_name=region_name)
        credentials = session.get_credentials()
        if credentials is None:
            raise ProviderLoginError("boto3 could not find AWS credentials.")
        credentials.get_frozen_credentials()

    if sso:
        args = ["aws", "sso", "login"]
        if profile_name:
            args.extend(("--profile", profile_name))
        try:
            process = await asyncio.create_subprocess_exec(
                *args,
                stdin=None if interactive else asyncio.subprocess.DEVNULL,
                stdout=None if interactive else asyncio.subprocess.DEVNULL,
                stderr=None if interactive else asyncio.subprocess.DEVNULL,
            )
        except FileNotFoundError:
            raise ProviderLoginError("Install AWS CLI v2 to start an AWS SSO login.") from None
        try:
            if await asyncio.wait_for(process.wait(), timeout=600):
                raise ProviderLoginError("AWS SSO login failed. Check the selected AWS profile.")
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()

    try:
        await asyncio.to_thread(discover)
    except (BotoCoreError, ClientError):
        raise ProviderLoginError(
            "AWS credentials are unavailable. Check your AWS profile or use AWS SSO."
        ) from None


async def authenticate_provider(
    name: str,
    entry: ProviderEntry,
    method: LoginMethod,
    *,
    conn: Client,
    capabilities: schema.ClientCapabilities | None,
    request_id: int | str,
    refresh_models: Callable[[str], Awaitable[str | None]] | None = None,
) -> None:
    """Authenticate one configured provider using standard ACP elicitation flows."""
    if method not in login_methods(entry.provider_id(name)):
        raise acp.RequestError.invalid_params(
            {"reason": f"Sign-in method {method!r} is unavailable for provider {name!r}."}
        )
    account = login_account(name, entry)
    elicitation = capabilities.elicitation if capabilities is not None else None
    supports_form = elicitation is not None and elicitation.form is not None
    supports_url = elicitation is not None and elicitation.url is not None

    match method:
        case "api-key":
            if not supports_form:
                raise acp.RequestError.invalid_params(
                    {
                        "reason": (
                            "This client does not support form elicitation. "
                            f"Run `hrns login {name}` in a terminal instead."
                        )
                    }
                )
            key_schema = schema.ElicitationSchema(
                title=f"Sign in to {name}",
                description="Save an API key in the OS keyring.",
                properties={
                    "api_key": schema.ElicitationStringPropertySchema(
                        title="API key",
                        description=f"Enter the API key for {name}.",
                        field_meta={"hrns/secret": True},
                    )
                },
                required=["api_key"],
            )
            response = await conn.create_elicitation(
                message=f"Enter the API key for {name}.",
                mode=schema.ElicitationFormRequestMode(
                    request_id=request_id,
                    requested_schema=key_schema,
                ),
            )
            if isinstance(response, schema.CancelElicitationResponse):
                raise acp.RequestError.request_cancelled({"reason": "Sign-in cancelled."})
            if not isinstance(response, schema.AcceptElicitationResponse):
                raise acp.RequestError.invalid_params({"reason": "Sign-in declined."})
            raw_key = (response.content or {}).get("api_key")
            key = raw_key.strip() if isinstance(raw_key, str) else ""
            if not key:
                raise acp.RequestError.invalid_params({"reason": "Enter an API key."})
            try:
                await asyncio.to_thread(_save_secret, account, key)
            except ProviderLoginError as exc:
                raise acp.RequestError.internal_error({"reason": str(exc)}) from exc

        case "copilot":
            if entry.base_url:
                raise acp.RequestError.invalid_params(
                    {"reason": "Remove the custom endpoint to sign in to GitHub Copilot."}
                )
            if not supports_url:
                raise acp.RequestError.invalid_params(
                    {
                        "reason": (
                            "This client does not support URL elicitation. "
                            f"Run `hrns login {name}` in a terminal instead."
                        )
                    }
                )
            from pydantic_ai.providers.github_copilot import GitHubCopilotOAuthFlow

            client_id = (
                entry.copilot_client_id
                or os.getenv("GITHUB_OAUTH_CLIENT_ID")
                or GITHUB_COPILOT_CLIENT_ID
            )
            flow = GitHubCopilotOAuthFlow(client_id=client_id)
            try:
                device = await flow.start()
            except Exception as exc:
                raise acp.RequestError.internal_error(
                    {"reason": f"Could not start GitHub Copilot sign-in: {exc}"}
                ) from exc

            async def _finish_copilot() -> None:
                credentials = await flow.wait_for_authorization()
                await asyncio.to_thread(_save_secret, account, credentials.access_token)
                if refresh_models is not None:
                    await refresh_models(name)

            await _run_url_elicitation(
                conn=conn,
                request_id=request_id,
                url=device.verification_uri,
                message=(
                    f"Sign in to GitHub Copilot ({name})\n"
                    f"Device code: {device.user_code}\n"
                    f"Open {device.verification_uri} and enter the code above."
                ),
                work=_finish_copilot(),
            )

        case "codex":
            if not supports_url:
                raise acp.RequestError.invalid_params(
                    {
                        "reason": (
                            "This client does not support URL elicitation. "
                            f"Run `hrns login {name}` in a terminal instead."
                        )
                    }
                )
            from pydantic_ai.providers.openai_codex import OpenAICodexOAuthFlow

            codex_flow = OpenAICodexOAuthFlow()

            async def _finish_codex() -> None:
                credentials = await asyncio.wait_for(
                    codex_flow.exchange_code_from_callback(), timeout=300
                )
                await CodexKeyring(account).save(credentials)
                if refresh_models is not None:
                    await refresh_models(name)

            await _run_url_elicitation(
                conn=conn,
                request_id=request_id,
                url=codex_flow.authorization_url(),
                message=f"Open the URL in your browser to sign in to {name} (ChatGPT).",
                work=_finish_codex(),
            )

        case "aws" | "aws-sso":
            try:
                await _aws_login(entry, sso=method == "aws-sso")
            except ProviderLoginError as exc:
                raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc


async def _run_url_elicitation(
    *,
    conn: Client,
    request_id: int | str,
    url: str,
    message: str,
    work: Coroutine[object, object, None],
) -> None:
    """Coordinate a URL elicitation with an out-of-band OAuth/device completion task."""
    elicitation_id = uuid4().hex
    work_task = asyncio.create_task(work)
    elicit_task = asyncio.create_task(
        conn.create_elicitation(
            message=message,
            mode=schema.ElicitationUrlRequestMode(
                request_id=request_id,
                elicitation_id=elicitation_id,
                url=AnyUrl(url),
            ),
        )
    )
    try:
        while not work_task.done():
            pending: set[asyncio.Task[object]] = {work_task}
            if not elicit_task.done():
                pending.add(elicit_task)
            done, _ = await asyncio.wait(pending, return_when=asyncio.FIRST_COMPLETED)
            if elicit_task in done:
                response = elicit_task.result()
                if isinstance(response, schema.CancelElicitationResponse):
                    raise acp.RequestError.request_cancelled({"reason": "Sign-in cancelled."})
                if isinstance(response, schema.DeclineElicitationResponse):
                    raise acp.RequestError.invalid_params({"reason": "Sign-in declined."})
                if not isinstance(response, schema.AcceptElicitationResponse):
                    raise acp.RequestError.invalid_params({"reason": "Sign-in declined."})
                # Client accepted (opened the URL); keep waiting for out-of-band completion.
        work_task.result()
        with suppress(Exception):
            await conn.complete_elicitation(elicitation_id)
    except acp.RequestError:
        raise
    except ProviderLoginError as exc:
        raise acp.RequestError.invalid_params({"reason": str(exc)}) from exc
    except Exception as exc:
        raise acp.RequestError.invalid_params(
            {"reason": f"Sign-in failed or expired: {exc}"}
        ) from exc
    finally:
        for task in (work_task, elicit_task):
            if not task.done():
                task.cancel()
        await asyncio.gather(work_task, elicit_task, return_exceptions=True)


async def run_terminal_login(name: str, entry: ProviderEntry, method: LoginMethod) -> None:
    """Run an interactive terminal login for ``AuthMethodTerminal`` invocation."""
    if method == "aws-sso":
        await _aws_login(entry, sso=True, interactive=True)
        return
    if method == "aws":
        await _aws_login(entry, sso=False, interactive=True)
        return
    raise ProviderLoginError(f"Terminal login is not configured for {method!r}.")
