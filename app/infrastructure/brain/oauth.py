"""OAuth2 ``client_credentials`` tokens for carrier's own calls to gbrain.

carrier runs gbrain's maintenance as the *executor*: one OAuth client per
brain, with gbrain's grant profile ``executor`` (scopes ``read`` and
``executor``), bound to its source(s). Its access tokens are short-lived and
replace the static ``GBRAIN_API_KEY``; the static key keeps working for
brains that are not switched over.

:class:`ClientCredentialsTokenSource` fetches a token from the token endpoint
and caches it until shortly before it expires. It never logs or raises the
secret or the token: failures name only what went wrong (HTTP status, a
malformed answer, a timeout).
"""
from __future__ import annotations

import asyncio
import logging
import time
from typing import Any

import httpx

logger = logging.getLogger(__name__)

# Refresh this long before the token's stated expiry, so a call that starts
# just before expiry does not reach gbrain with a dead token.
EXPIRY_SKEW_SECONDS = 30.0
# A token endpoint that states no lifetime: assume this one.
DEFAULT_LIFETIME_SECONDS = 300.0


class TokenError(RuntimeError):
    """The token endpoint did not issue a token. Safe to show (no secret)."""


class ClientCredentialsTokenSource:
    """Mints and caches ``client_credentials`` access tokens.

    *auth_method*: ``client_secret_basic`` (HTTP Basic, the OAuth default and
    what Zitadel and gbrain accept) or ``client_secret_post`` (in the form).
    """

    def __init__(
        self,
        token_url: str,
        client_id: str,
        client_secret: str,
        *,
        scope: str = "",
        auth_method: str = "client_secret_basic",
        timeout_seconds: float = 15.0,
        transport: Any = None,
    ) -> None:
        self._token_url = token_url.strip()
        self._client_id = client_id.strip()
        self._client_secret = client_secret
        self._scope = scope.strip()
        self._auth_method = auth_method
        self._timeout = float(timeout_seconds)
        self._transport = transport
        self._token: tuple[str, float] | None = None
        self._lock = asyncio.Lock()

    def invalidate(self) -> None:
        """Forget the cached token (gbrain refused it)."""
        self._token = None

    async def token(self) -> str:
        cached = self._token
        if cached is not None and time.monotonic() < cached[1]:
            return cached[0]
        async with self._lock:
            cached = self._token
            if cached is not None and time.monotonic() < cached[1]:
                return cached[0]
            value, lifetime = await self._fetch()
            self._token = (value, time.monotonic() + max(1.0, lifetime - EXPIRY_SKEW_SECONDS))
            return value

    async def _fetch(self) -> tuple[str, float]:
        form: dict[str, str] = {"grant_type": "client_credentials"}
        if self._scope:
            form["scope"] = self._scope
        auth: httpx.BasicAuth | None = None
        if self._auth_method == "client_secret_post":
            form["client_id"] = self._client_id
            form["client_secret"] = self._client_secret
        else:
            auth = httpx.BasicAuth(self._client_id, self._client_secret)
        try:
            async with httpx.AsyncClient(
                timeout=httpx.Timeout(self._timeout), transport=self._transport,
            ) as http:
                resp = await http.post(
                    self._token_url, data=form, auth=auth, headers={"Accept": "application/json"},
                )
        except httpx.TimeoutException:
            raise TokenError("gbrain token endpoint timed out") from None
        except httpx.HTTPError as exc:
            raise TokenError(f"gbrain token endpoint unreachable ({type(exc).__name__})") from None
        if resp.status_code != 200:
            raise TokenError(f"gbrain token endpoint answered HTTP {resp.status_code}")
        try:
            body = resp.json()
        except ValueError:
            raise TokenError("gbrain token endpoint answered with no JSON") from None
        token = body.get("access_token") if isinstance(body, dict) else None
        if not isinstance(token, str) or not token:
            raise TokenError("gbrain token endpoint answered without an access_token")
        try:
            lifetime = float(body.get("expires_in") or DEFAULT_LIFETIME_SECONDS)
        except (TypeError, ValueError):
            lifetime = DEFAULT_LIFETIME_SECONDS
        logger.info("gbrain executor token issued (client=%s, lifetime=%ss)", self._client_id, int(lifetime))
        return token, lifetime
