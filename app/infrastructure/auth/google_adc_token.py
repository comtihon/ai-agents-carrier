"""Short-lived Google access tokens from the service's own identity (ADC).

Used by LLM integrations with ``auth: google_adc`` (e.g. Vertex AI's
OpenAI-compatible endpoint): no API key is stored anywhere, the backend's
Workload Identity / Cloud Run service account is the credential. Tokens live
about an hour, so they are never captured at build time; every outbound
request asks :func:`get_google_adc_token_source` for a current one, which is
cached and refreshed a few minutes before expiry.

Tokens are never logged; every token handed out is registered with the secret
masker so a stray echo in a step log is redacted.
"""
from __future__ import annotations

import asyncio
import logging
import threading
import time
from collections.abc import AsyncGenerator, Generator
from datetime import datetime, timezone
from typing import Any

import httpx

logger = logging.getLogger(__name__)

CLOUD_PLATFORM_SCOPE = "https://www.googleapis.com/auth/cloud-platform"
# Refresh this long before the token's stated expiry.
_REFRESH_BUFFER_SECONDS = 300.0
# Assumed lifetime when a credential reports no expiry.
_DEFAULT_TTL_SECONDS = 3000.0


class GoogleAdcError(RuntimeError):
    """No usable ambient Google credential. The message never carries a token."""


def _mask(token: str) -> None:
    try:
        from app.infrastructure.net.secret_mask import get_secret_masker

        get_secret_masker().add(token)
    except Exception:  # noqa: BLE001 - masking is best effort
        pass


def _default_credentials(scopes: tuple[str, ...]) -> Any:
    import google.auth

    credentials, _ = google.auth.default(scopes=list(scopes))
    return credentials


def _refresh(credentials: Any) -> None:
    import google.auth.transport.requests

    credentials.refresh(google.auth.transport.requests.Request())


def _expires_at_monotonic(credentials: Any) -> float:
    expiry = getattr(credentials, "expiry", None)
    now = time.monotonic()
    if expiry is None:
        return now + _DEFAULT_TTL_SECONDS
    try:
        if expiry.tzinfo is None:  # google-auth stores naive UTC
            expiry = expiry.replace(tzinfo=timezone.utc)
        remaining = (expiry - datetime.now(timezone.utc)).total_seconds()
    except Exception:  # noqa: BLE001 - an unreadable expiry is not fatal
        return now + _DEFAULT_TTL_SECONDS
    return now + max(remaining, 0.0)


class GoogleAdcTokenSource:
    """Thread-safe cache of one ADC credential's access token."""

    def __init__(self, scopes: tuple[str, ...] = (CLOUD_PLATFORM_SCOPE,), credentials: Any = None) -> None:
        self._scopes = scopes
        self._credentials = credentials
        self._token: str | None = None
        self._expires_at = 0.0
        self._lock = threading.Lock()

    def _cached(self) -> str | None:
        if self._token and self._expires_at - _REFRESH_BUFFER_SECONDS > time.monotonic():
            return self._token
        return None

    def token(self) -> str:
        """A current access token (blocking: may hit the metadata server)."""
        cached = self._cached()
        if cached:
            return cached
        with self._lock:
            cached = self._cached()
            if cached:
                return cached
            try:
                if self._credentials is None:
                    self._credentials = _default_credentials(self._scopes)
                _refresh(self._credentials)
            except Exception as exc:  # noqa: BLE001 - re-raised without a token
                raise GoogleAdcError(
                    "Could not obtain a Google access token from Application Default "
                    f"Credentials ({type(exc).__name__}). The service must run with a "
                    "Google identity (Workload Identity / Cloud Run service account)."
                ) from None
            token = getattr(self._credentials, "token", None)
            if not token or not isinstance(token, str):
                raise GoogleAdcError("Application Default Credentials returned no access token")
            _mask(token)
            self._token = token
            self._expires_at = _expires_at_monotonic(self._credentials)
            return token

    async def atoken(self) -> str:
        """Async variant: the cache hit stays on the loop, a refresh runs in a thread."""
        cached = self._cached()
        if cached:
            return cached
        return await asyncio.to_thread(self.token)


_sources: dict[tuple[str, ...], GoogleAdcTokenSource] = {}
_sources_lock = threading.Lock()


def get_google_adc_token_source(scopes: tuple[str, ...] = (CLOUD_PLATFORM_SCOPE,)) -> GoogleAdcTokenSource:
    """Process-wide token source per scope set."""
    with _sources_lock:
        source = _sources.get(scopes)
        if source is None:
            source = _sources[scopes] = GoogleAdcTokenSource(scopes)
        return source


def reset_google_adc_token_sources() -> None:
    """Drop cached credentials (tests)."""
    with _sources_lock:
        _sources.clear()


class GoogleAdcAuth(httpx.Auth):
    """httpx auth hook: a current ADC Bearer token on every request."""

    def __init__(self, source: GoogleAdcTokenSource | None = None) -> None:
        self._source = source

    def _src(self) -> GoogleAdcTokenSource:
        return self._source or get_google_adc_token_source()

    def sync_auth_flow(self, request: httpx.Request) -> Generator[httpx.Request, httpx.Response, None]:
        request.headers["Authorization"] = f"Bearer {self._src().token()}"
        yield request

    async def async_auth_flow(self, request: httpx.Request) -> AsyncGenerator[httpx.Request, httpx.Response]:
        request.headers["Authorization"] = f"Bearer {await self._src().atoken()}"
        yield request
