"""Provider secrets in the OS keyring, shared by the client and the runtime.

Provider logins bind each account to the entry, provider type, and configured endpoint.
"""

from __future__ import annotations

import os
import threading
from hashlib import sha256

from ..errors import SecretMissing

#: Keyring service that holds provider credentials.
KEYRING_SERVICE = "hrns"

#: One successful lookup per account per process. macOS authorizes every keychain
#: read separately, so the same credential must not be read twice during startup.
_LOOKUPS: dict[tuple[str, str], str] = {}
_LOOKUPS_LOCK = threading.Lock()

#: GitHub Copilot's public OAuth client. Copilot decides which model catalog an
#: account may list from the OAuth app that issued its token: this client sees the
#: current catalog, while a token from an unrelated app only sees legacy ids.
#: Override per user with ``copilot_client_id`` or ``GITHUB_OAUTH_CLIENT_ID``.
GITHUB_COPILOT_CLIENT_ID = "Iv1.b507a08c87ecfe98"


def keyring_account(provider: str, api_key_env: str = "") -> str:
    """The account a provider's credential is stored under."""
    return api_key_env or provider or "default"


def provider_credential_account(name: str, provider_type: str, base_url: str = "") -> str:
    """Scope a saved credential to the entry, provider type and configured endpoint."""
    account = f"provider/{provider_type}/{name}"
    if base_url:
        account += "/" + sha256(base_url.encode()).hexdigest()
    return account


def secret_ref(account: str) -> str:
    """Reference the client resolves before launching the runtime."""
    return f"keyring:{KEYRING_SERVICE}/{account}"


def keyring_secret(service: str, account: str, *, fresh: bool = False) -> str | None:
    """Read one secret, reusing a successful lookup for the life of the process.

    Missing entries are not cached: a login or pasted key that lands after the first
    probe becomes visible to the next check. Successful reads are cached because each
    macOS keychain read may ask the user for permission.
    """
    key = (service, account)
    with _LOOKUPS_LOCK:
        cached = _LOOKUPS.get(key)
        if cached is not None and not fresh:
            return cached
        import keyring

        value = keyring.get_password(service, account)
        if value is not None:
            _LOOKUPS[key] = value
        elif fresh:
            _LOOKUPS.pop(key, None)
        return value


def secret_value(reference: str, *, env: dict[str, str] | None = None) -> str | None:
    """Resolve ``env:`` and ``keyring:`` references; literals pass through unchanged."""
    if not reference:
        return None
    if reference.startswith("env:"):
        name = reference[4:]
        if not name:
            raise SecretMissing(reference, "no environment variable named")
        value = (env if env is not None else os.environ).get(name)
        if value is None:
            raise SecretMissing(reference, f"environment variable '{name}' is not set")
        return value
    if reference.startswith("keyring:"):
        remainder = reference[len("keyring:") :]
        if not remainder:
            raise SecretMissing(reference, "no service named")
        service, _, username = remainder.partition("/")
        if username == "":
            username = "default"
        try:
            value = keyring_secret(service, username)
        except Exception as exc:
            raise SecretMissing(reference, f"keyring lookup failed ({exc})") from exc
        if value is None:
            raise SecretMissing(reference, f"keyring has no entry '{service}' for '{username}'")
        return value
    return reference


def _forget_lookup(service: str, account: str) -> None:
    with _LOOKUPS_LOCK:
        _LOOKUPS.pop((service, account), None)


def forget_stored_secret(account: str) -> None:
    """Discard a cached lookup so the next read uses the current keyring entry."""
    _forget_lookup(KEYRING_SERVICE, account)


def stored_secret(account: str) -> str | None:
    """The stored secret for an account, or ``None`` when nothing is stored."""
    try:
        return keyring_secret(KEYRING_SERVICE, account)
    except Exception:
        return None


def store_secret(account: str, secret: str) -> str | None:
    """Save a secret and return its reference; ``None`` when the keyring is unavailable."""
    try:
        import keyring

        keyring.set_password(KEYRING_SERVICE, account, secret)
    except Exception:
        return None
    with _LOOKUPS_LOCK:
        _LOOKUPS[(KEYRING_SERVICE, account)] = secret
    return secret_ref(account)


def delete_secret(account: str) -> None:
    """Forget an account's secret; a missing keyring entry is not an error."""
    forget_stored_secret(account)
    try:
        import keyring

        keyring.delete_password(KEYRING_SERVICE, account)
    except Exception:
        return


def stored_api_key_ref(provider: str, api_key_env: str = "") -> str | None:
    """Keyring reference for a previously saved provider credential."""
    account = keyring_account(provider, api_key_env)
    return secret_ref(account) if stored_secret(account) is not None else None


def store_api_key(provider: str, api_key_env: str, api_key: str) -> str | None:
    """Save a pasted key under the provider's account; return its reference."""
    return store_secret(keyring_account(provider, api_key_env), api_key)
