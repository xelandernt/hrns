"""Provider credentials submitted directly to an authenticated HRNS HTTPS endpoint."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass
from typing import Generic

from acp import schema
from pydantic import BaseModel, Field, SecretStr

from ._types import PrincipalT

API_KEY_LOGIN_META = "hrns/providers/api-key-login"
API_KEY_LOGIN_METHOD_SUFFIX = ":api-key-https"
_MAX_BODY_BYTES = 16_384


@dataclass(frozen=True, kw_only=True)
class ApiKeyLogin(Generic[PrincipalT]):
    """Host policy for listing and saving keys for an authenticated agent user.

    Both callbacks receive the authenticated principal and agent ID.
    ``save_key`` receives the provider ID and secret, enforces write authorization,
    and chooses where to store the key. It may raise ``PermissionError`` or
    ``ValueError`` to deny or reject the submission.
    """

    list_providers: Callable[[PrincipalT, str], Awaitable[Sequence[str]]]
    save_key: Callable[[PrincipalT, str, str, SecretStr], Awaitable[None]]


class ApiKeySubmission(BaseModel):
    provider_id: str = Field(alias="providerId", min_length=1, max_length=256)
    api_key: SecretStr = Field(alias="apiKey", min_length=1, max_length=4096)


async def api_key_login_methods(
    login: ApiKeyLogin[PrincipalT], principal: PrincipalT, agent_id: str, submit_path: str
) -> list[schema.AuthMethodAgent]:
    return [
        schema.AuthMethodAgent(
            id=f"{provider}{API_KEY_LOGIN_METHOD_SUFFIX}",
            name=f"{provider} · API key",
            field_meta={API_KEY_LOGIN_META: {"providerId": provider, "path": submit_path}},
        )
        for provider in await login.list_providers(principal, agent_id)
    ]
