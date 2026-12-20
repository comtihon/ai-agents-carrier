"""GitHub App installation tokens, with the App's private key held in Cloud KMS.

Replaces a long-lived personal access token for the GitHub MCP server:

1. carrier builds the App JWT (``iss`` = ``GITHUB_APP_ID``, RS256, 9 minutes)
   and has Cloud KMS sign it (``asymmetricSign`` on
   ``GITHUB_APP_KMS_KEY_VERSION``, RSA_SIGN_PKCS1_2048_SHA256) — the private
   key never exists in carrier's memory, only the right to ask KMS to sign;
2. exchanges it for an installation token (1 hour) at
   ``POST /app/installations/{GITHUB_APP_INSTALLATION_ID}/access_tokens``,
   optionally narrowed to some ``repositories`` and/or ``permissions`` for the
   run that needs it;
3. caches each distinct (repositories, permissions) token until five minutes
   before it expires.

Where the token goes:

* the MCP broker (``app.api.broker``) uses it as the upstream bearer for a
  ``github_app`` MCP server; the agent never sees it;
* the backend's own MCP client (``app.infrastructure.tools.mcp_client``) sends
  it on every request to a ``github_app`` MCP server through
  :class:`GitHubAppAuth`, which refreshes it before it expires;
* an ``AGENT_TOOLS`` env entry ``{"github_app": true}`` hands the agent one,
  narrowed to the step's repositories (``app.application.agent_github_env``).
  That token is not refreshed: it is valid for one hour from agent start.
"""
from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import logging
import time
from datetime import datetime
from typing import Any

import httpx
import httpx2

logger = logging.getLogger(__name__)

_JWT_LIFETIME = 540        # GitHub allows at most 10 minutes
_CLOCK_SKEW = 60
_REFRESH_BEFORE = 300


class GitHubAppError(RuntimeError):
    pass


def _b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


class GitHubAppTokenProvider:
    def __init__(
        self,
        app_id: str,
        installation_id: str,
        kms_key_version: str,
        *,
        api_url: str = "https://api.github.com",
        signer: Any = None,
        http: httpx.AsyncClient | None = None,
        clock: Any = time.time,
    ) -> None:
        if not (app_id and installation_id and kms_key_version):
            raise GitHubAppError("GITHUB_APP_ID, GITHUB_APP_INSTALLATION_ID and GITHUB_APP_KMS_KEY_VERSION are required")
        self.app_id = str(app_id)
        self.installation_id = str(installation_id)
        self.kms_key_version = kms_key_version
        self.api_url = api_url.rstrip("/")
        self._signer = signer
        self._http = http
        self._clock = clock
        self._cache: dict[str, tuple[str, float]] = {}
        self._locks: dict[str, asyncio.Lock] = {}

    async def _sign(self, digest: bytes) -> bytes:
        if self._signer is not None:
            return await self._signer(self.kms_key_version, digest)
        from app.infrastructure.gcp.rest import get_gcp_client

        return await asyncio.to_thread(get_gcp_client().asymmetric_sign_sha256, self.kms_key_version, digest)

    async def app_jwt(self) -> str:
        """An RS256 App JWT whose signature was produced by Cloud KMS."""
        now = int(self._clock())
        header = {"alg": "RS256", "typ": "JWT"}
        payload = {"iat": now - _CLOCK_SKEW, "exp": now + _JWT_LIFETIME, "iss": self.app_id}
        signing_input = (
            _b64u(json.dumps(header, separators=(",", ":")).encode())
            + "."
            + _b64u(json.dumps(payload, separators=(",", ":")).encode())
        )
        signature = await self._sign(hashlib.sha256(signing_input.encode("ascii")).digest())
        return f"{signing_input}.{_b64u(signature)}"

    @staticmethod
    def _key(repositories: list[str] | None, permissions: dict[str, str] | None) -> str:
        return json.dumps(
            {"r": sorted(repositories or []), "p": dict(sorted((permissions or {}).items()))},
            sort_keys=True,
        )

    async def installation_token(
        self,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
    ) -> str:
        """A (cached) installation token, optionally narrowed for one run."""
        key = self._key(repositories, permissions)
        cached = self._cache.get(key)
        if cached and cached[1] - _REFRESH_BEFORE > self._clock():
            return cached[0]
        lock = self._locks.setdefault(key, asyncio.Lock())
        async with lock:
            cached = self._cache.get(key)
            if cached and cached[1] - _REFRESH_BEFORE > self._clock():
                return cached[0]
            body: dict[str, Any] = {}
            if repositories:
                # Short names within the installation's owner.
                body["repositories"] = [r.split("/", 1)[-1] for r in repositories]
            if permissions:
                body["permissions"] = permissions
            jwt_token = await self.app_jwt()
            url = f"{self.api_url}/app/installations/{self.installation_id}/access_tokens"
            headers = {
                "Authorization": f"Bearer {jwt_token}",
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
            }
            client = self._http or httpx.AsyncClient(timeout=15)
            try:
                resp = await client.post(url, headers=headers, json=body or None)
            finally:
                if self._http is None:
                    await client.aclose()
            if resp.status_code != 201:
                raise GitHubAppError(f"installation token request failed: HTTP {resp.status_code}")
            data = resp.json()
            token = data["token"]
            expires = data.get("expires_at")
            try:
                exp = datetime.fromisoformat(expires.replace("Z", "+00:00")).timestamp() if expires else 0
            except Exception:  # noqa: BLE001
                exp = 0
            exp = exp or (self._clock() + 3600)
            self._cache[key] = (token, exp)
            try:
                from app.infrastructure.net.secret_mask import get_secret_masker  # type: ignore

                get_secret_masker().add(token)
            except Exception:  # noqa: BLE001 - masker optional
                pass
            logger.info(
                "github app: minted installation token (repositories=%s, permissions=%s)",
                body.get("repositories") or "all", sorted((permissions or {}).keys()) or "all",
            )
            return token


    def invalidate(
        self,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
    ) -> None:
        """Forget a cached token, e.g. after GitHub rejected it."""
        self._cache.pop(self._key(repositories, permissions), None)


class GitHubAppAuth(httpx2.Auth):
    """httpx2 auth that sends a current installation token on every request.

    The provider caches the token until five minutes before it expires, so a
    long-lived client never sends a stale one. A 401 drops the cached token and
    retries the request once with a freshly minted one.
    """

    requires_request_body = True

    def __init__(
        self,
        provider_factory: Any,
        *,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
    ) -> None:
        # A factory, not a provider: the provider is a process-wide singleton
        # that tests (and settings reloads) may replace.
        self._provider_factory = provider_factory
        self._repositories = repositories
        self._permissions = permissions

    async def _token(self) -> str:
        return await self._provider_factory().installation_token(
            repositories=self._repositories, permissions=self._permissions,
        )

    def sync_auth_flow(self, request: httpx2.Request):  # pragma: no cover - async clients only
        raise RuntimeError("GitHubAppAuth supports async clients only")

    async def async_auth_flow(self, request: httpx2.Request):
        request.headers["Authorization"] = f"Bearer {await self._token()}"
        response = yield request
        if response.status_code == 401:
            self._provider_factory().invalidate(self._repositories, self._permissions)
            request.headers["Authorization"] = f"Bearer {await self._token()}"
            yield request


_provider: GitHubAppTokenProvider | None = None


def get_github_app_provider(settings: Any) -> GitHubAppTokenProvider:
    global _provider
    if _provider is None:
        _provider = GitHubAppTokenProvider(
            settings.github_app_id or "",
            settings.github_app_installation_id or "",
            settings.github_app_kms_key_version or "",
            api_url=settings.github_api_url,
        )
    return _provider


def set_github_app_provider(provider: GitHubAppTokenProvider | None) -> None:
    global _provider
    _provider = provider
