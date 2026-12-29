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
3. caches each distinct (installation, repositories, permissions) token until
   five minutes before it expires.

The App key can instead be a PEM private key (``private_key``): the GitHub
integration (``app.infrastructure.github``) lets a super admin paste one,
stored KMS-encrypted, when no KMS signing key exists. One provider serves
every installation of the App: :meth:`GitHubAppTokenProvider.installation_token`
takes the installation, defaulting to ``GITHUB_APP_INSTALLATION_ID``.

Which App and installation: the GitHub integration
(:class:`app.infrastructure.github.integration.GitHubIntegration`) is the one
source of truth. At startup carrier registers it here
(:func:`set_github_app_source`), so every consumer below mints with the
*effective* App — the one saved in the UI (e.g. created with the one-click
manifest flow, PEM key KMS-encrypted) or else the deployment's
``GITHUB_APP_*`` — and with the connected installation that owns the
requested repositories (see ``GitHubIntegration.select_installation``).
Without a registered integration (scripts, unit tests) the deployment-only
provider of :func:`get_github_app_provider` is used, as before.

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
import inspect
import hashlib
import json
import logging
import time
from datetime import datetime
from typing import Any, Protocol

import httpx

logger = logging.getLogger(__name__)

_JWT_LIFETIME = 540        # GitHub allows at most 10 minutes
_CLOCK_SKEW = 60
_REFRESH_BEFORE = 300
_PERMISSIONS_TTL = 600
_LEVEL_RANK = {"read": 1, "write": 2, "admin": 3}


def clip_permissions(requested: dict[str, str], granted: dict[str, str]) -> dict[str, str]:
    """*requested* limited to what the installation was *granted*: a permission
    it lacks is dropped, a level above its own is lowered. Never widens."""
    out: dict[str, str] = {}
    for name, level in requested.items():
        have = granted.get(name)
        if have is None:
            continue
        out[name] = level if _LEVEL_RANK.get(level, 0) <= _LEVEL_RANK.get(have, 0) else have
    return out


class GitHubAppError(RuntimeError):
    pass


def _b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def pem_signer(private_key_pem: str) -> Any:
    """A signer (``(key_version, digest) -> signature``) over a PEM RSA key.

    For an App key pasted into the UI instead of held in KMS. The parsed key
    lives only in this closure; the PEM is never logged.
    """
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import padding, utils

    try:
        key = serialization.load_pem_private_key(private_key_pem.encode("utf-8"), password=None)
    except Exception as exc:  # noqa: BLE001 - never echo key material
        raise GitHubAppError("the GitHub App private key is not a valid PEM RSA key") from exc

    async def sign(_key_version: str, digest: bytes) -> bytes:
        return key.sign(digest, padding.PKCS1v15(), utils.Prehashed(hashes.SHA256()))  # type: ignore[union-attr]

    return sign


class GitHubAppTokenProvider:
    def __init__(
        self,
        app_id: str,
        installation_id: str | None,
        kms_key_version: str | None,
        *,
        api_url: str = "https://api.github.com",
        signer: Any = None,
        http: httpx.AsyncClient | None = None,
        clock: Any = time.time,
        require_installation: bool = True,
    ) -> None:
        """*installation_id* is the default installation (``GITHUB_APP_INSTALLATION_ID``);
        with ``require_installation=False`` it may be empty and every call names
        its own. A *signer* (e.g. :func:`pem_signer`) replaces KMS signing."""
        if not (app_id and (kms_key_version or signer) and (installation_id or not require_installation)):
            raise GitHubAppError("GITHUB_APP_ID, GITHUB_APP_INSTALLATION_ID and GITHUB_APP_KMS_KEY_VERSION are required")
        self.app_id = str(app_id)
        self.installation_id = str(installation_id or "")
        self.kms_key_version = kms_key_version or ""
        self.api_url = api_url.rstrip("/")
        self._signer = signer
        self._http = http
        self._clock = clock
        self._cache: dict[str, tuple[str, float]] = {}
        self._locks: dict[str, asyncio.Lock] = {}
        # installation → (its permissions or None when GitHub could not say, until)
        self._permissions: dict[str, tuple[dict[str, str] | None, float]] = {}

    async def _sign(self, digest: bytes) -> bytes:
        if self._signer is not None:
            return await self._signer(self.kms_key_version, digest)
        from app.infrastructure.gcp.rest import get_gcp_client

        return await asyncio.to_thread(get_gcp_client().asymmetric_sign_sha256, self.kms_key_version, digest)

    def http_client(self) -> tuple[httpx.AsyncClient, bool]:
        """The injected client, or a fresh one the caller must close (``True``)."""
        if self._http is not None:
            return self._http, False
        return httpx.AsyncClient(timeout=15), True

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

    def _installation(self, installation_id: str | int | None) -> str:
        inst = str(installation_id or self.installation_id or "")
        if not inst:
            raise GitHubAppError("no GitHub App installation given")
        return inst

    def _key(
        self,
        repositories: list[str] | None,
        permissions: dict[str, str] | None,
        installation_id: str | int | None = None,
    ) -> str:
        return json.dumps(
            {
                "i": self._installation(installation_id),
                "r": sorted(repositories or []),
                "p": dict(sorted((permissions or {}).items())),
            },
            sort_keys=True,
        )

    async def installation_permissions(self, installation_id: str | int | None = None) -> dict[str, str] | None:
        """The permissions the installation was granted (``GET
        /app/installations/{id}``), cached for ten minutes; None if GitHub
        cannot be asked. Needs no installation token."""
        inst = self._installation(installation_id)
        cached = self._permissions.get(inst)
        if cached and cached[1] > self._clock():
            return dict(cached[0]) if cached[0] is not None else None
        perms = await self._fetch_installation_permissions(inst)
        # A failure is remembered too, so a GitHub that will not say is not
        # asked again on every mint.
        self._permissions[inst] = (perms, self._clock() + _PERMISSIONS_TTL)
        return dict(perms) if perms is not None else None

    async def _fetch_installation_permissions(self, inst: str) -> dict[str, str] | None:
        try:
            jwt_token = await self.app_jwt()
            client, owned = self.http_client()
            try:
                resp = await client.get(
                    f"{self.api_url}/app/installations/{inst}",
                    headers={
                        "Authorization": f"Bearer {jwt_token}",
                        "Accept": "application/vnd.github+json",
                        "X-GitHub-Api-Version": "2022-11-28",
                    },
                )
            finally:
                if owned:
                    await client.aclose()
            if resp.status_code != 200:
                return None
            raw = (resp.json() or {}).get("permissions")
        except Exception as exc:  # noqa: BLE001 - best effort: the caller falls back
            logger.info("github app: installation permissions unavailable (%s)", type(exc).__name__)
            return None
        if not isinstance(raw, dict):
            return None
        return {str(k): str(v) for k, v in raw.items()}

    async def installation_token(
        self,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
        *,
        installation_id: str | int | None = None,
    ) -> str:
        """A (cached) installation token, optionally narrowed for one run.

        Requested *permissions* are first clipped to what the installation
        has (:func:`clip_permissions`), so an access level that names a
        permission the App was never given still mints, with less.
        """
        inst = self._installation(installation_id)
        if permissions:
            granted = await self.installation_permissions(inst)
            if granted is not None:
                clipped = clip_permissions(permissions, granted)
                if not clipped:
                    raise GitHubAppError(
                        "the GitHub App installation has none of the requested permissions "
                        f"({', '.join(sorted(permissions))})"
                    )
                permissions = clipped
        key = self._key(repositories, permissions, inst)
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
            url = f"{self.api_url}/app/installations/{inst}/access_tokens"
            headers = {
                "Authorization": f"Bearer {jwt_token}",
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
            }
            client, owned = self.http_client()
            try:
                resp = await client.post(url, headers=headers, json=body or None)
            finally:
                if owned:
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
                "github app: minted installation token (installation=%s, repositories=%s, permissions=%s)",
                inst, body.get("repositories") or "all", sorted((permissions or {}).keys()) or "all",
            )
            return token

    def invalidate(
        self,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
        *,
        installation_id: str | int | None = None,
    ) -> None:
        """Forget a cached token, e.g. after GitHub rejected it."""
        self._cache.pop(self._key(repositories, permissions, installation_id), None)
        granted = self._permissions.get(self._installation(installation_id)) if permissions else None
        if granted is not None and granted[0] is not None:
            # The token was cached under the clipped permissions.
            clipped = clip_permissions(permissions or {}, granted[0])
            self._cache.pop(self._key(repositories, clipped, installation_id), None)


class GitHubAppTokens(Protocol):
    """What the broker, the agent tool env and the backend MCP client need."""

    async def tokens_configured(self) -> bool:
        """Whether a token could be minted at all (App, key and an installation)."""

    async def installation_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> str:
        """A (cached) installation token, optionally narrowed for one run."""

    async def invalidate_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> None:
        """Forget a cached token, e.g. after GitHub rejected it."""


class GitHubAppAuth(httpx.Auth):
    """httpx auth that sends a current installation token on every request.

    The source caches the token until five minutes before it expires, so a
    long-lived client never sends a stale one. A 401 drops the cached token and
    retries the request once with a freshly minted one.
    """

    requires_request_body = True

    def __init__(
        self,
        tokens_factory: Any,
        *,
        repositories: list[str] | None = None,
        permissions: dict[str, str] | None = None,
    ) -> None:
        # A factory, not a source: the effective source is process-wide and
        # may be replaced (startup, settings reloads, tests). It returns a
        # :class:`GitHubAppTokens` or a bare :class:`GitHubAppTokenProvider`.
        self._tokens_factory = tokens_factory
        self._repositories = repositories
        self._permissions = permissions

    async def _token(self) -> str:
        return await self._tokens_factory().installation_token(
            repositories=self._repositories, permissions=self._permissions,
        )

    async def _invalidate(self) -> None:
        source = self._tokens_factory()
        drop = getattr(source, "invalidate_token", None) or source.invalidate
        result = drop(self._repositories, self._permissions)
        if inspect.isawaitable(result):
            await result

    def sync_auth_flow(self, request: httpx.Request):  # pragma: no cover - async clients only
        raise RuntimeError("GitHubAppAuth supports async clients only")

    async def async_auth_flow(self, request: httpx.Request):
        request.headers["Authorization"] = f"Bearer {await self._token()}"
        response = yield request
        if response.status_code == 401:
            await self._invalidate()
            request.headers["Authorization"] = f"Bearer {await self._token()}"
            yield request


_provider: GitHubAppTokenProvider | None = None
_source: GitHubAppTokens | None = None


def get_github_app_provider(settings: Any) -> GitHubAppTokenProvider:
    """The deployment-only provider (``GITHUB_APP_ID`` /
    ``GITHUB_APP_INSTALLATION_ID`` / ``GITHUB_APP_KMS_KEY_VERSION``), used
    when no GitHub integration is registered. Prefer :func:`github_app_tokens`."""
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


class _DeploymentAppTokens:
    """The deployment's ``GITHUB_APP_*`` App and its one installation."""

    def __init__(self, settings: Any) -> None:
        self._settings = settings

    async def tokens_configured(self) -> bool:
        return bool(self._settings.github_app_configured())

    async def installation_permissions(self) -> dict[str, str] | None:
        return await get_github_app_provider(self._settings).installation_permissions()

    async def installation_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> str:
        return await get_github_app_provider(self._settings).installation_token(
            repositories=repositories, permissions=permissions,
        )

    async def invalidate_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> None:
        get_github_app_provider(self._settings).invalidate(repositories, permissions)


def set_github_app_source(source: GitHubAppTokens | None) -> None:
    """Register the GitHub integration as the source of App tokens (``None``
    unregisters it). Called by the app at startup and shutdown."""
    global _source
    _source = source


def has_github_app_source() -> bool:
    return _source is not None


def github_app_tokens(settings: Any) -> GitHubAppTokens:
    """The effective App token source: the registered GitHub integration (UI
    settings over deployment env), else the deployment-only provider."""
    return _source if _source is not None else _DeploymentAppTokens(settings)
