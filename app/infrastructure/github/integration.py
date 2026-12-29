"""The GitHub integration: where the App's settings come from, how its secrets
are kept, how installations are connected, and whether carrier can reach GitHub.

Precedence (see :mod:`app.infrastructure.integration_settings`): settings
stored from the UI override the deployment's (``GITHUB_APP_ID``,
``GITHUB_APP_SLUG``, ``GITHUB_APP_KMS_KEY_VERSION`` or
``GITHUB_APP_PRIVATE_KEY``, ``GITHUB_APP_WEBHOOK_SECRET``,
``GITHUB_APP_CLIENT_ID`` / ``GITHUB_APP_CLIENT_SECRET``); without stored
settings the deployment's are used. Secrets are never returned by the API,
are held decrypted only in memory (:data:`CONFIG_CACHE_SECONDS`) and are
registered with the secret masker.

Connecting an installation needs no copied token: the UI asks for
:meth:`GitHubIntegration.install_url` (GitHub's install page with a signed,
single-use ``state``), GitHub sends the browser back to the setup URL, and
:meth:`GitHubIntegration.complete_setup` checks the state, confirms with the
App JWT that the installation belongs to this App, and stores it.

Nor does creating the App: :meth:`GitHubIntegration.start_manifest` builds a
GitHub App manifest (:mod:`.manifest`) from ``BASE_URL``, GitHub creates the
App and redirects back with a code, and
:meth:`GitHubIntegration.complete_manifest` exchanges it for the App's ID,
slug, private key, webhook secret and OAuth credentials and stores them as
the UI settings, secrets KMS-encrypted.
"""
from __future__ import annotations

import asyncio
import base64
import datetime as dt
import hashlib
import hmac
import json
import logging
import secrets as pysecrets
import time
from dataclasses import dataclass
from typing import Any, Callable
from urllib.parse import urlencode, urlparse

from pydantic import ValidationError

from app.infrastructure.github import events as ev
from app.infrastructure.github import manifest as mf
from app.infrastructure.github.client import (
    GitHubApiError,
    GitHubAppApi,
    GitHubAppRestApi,
    GitHubClient,
    GitHubManifestApi,
    GitHubManifestRestApi,
    GitHubRestClient,
)
from app.domain.models.github_installation import GitHubInstallation
from app.infrastructure.github.policy import GitHubPolicy
from app.infrastructure.integration_settings import (
    ENC_PREFIX,
    Encryptor,
    IntegrationConfigError,
    IntegrationSecretError,
    IntegrationSettingsStore,
    RefReader,
    SecretCodec,
    check_ref_binding,
    host_of,
    keep_or_replace_secrets,
    mask,
    secret_kind,
    secret_ref_of,
)
from app.infrastructure.integrations.github_app import GitHubAppError, GitHubAppTokenProvider, pem_signer
from app.infrastructure.persistence.claims import ClaimStore
from app.infrastructure.persistence.github_installation_backend import InstallationStore
from app.infrastructure.triggers.webhook_validator import validate_webhook_signature

logger = logging.getLogger(__name__)

CONFIG_CACHE_SECONDS = 60
STATUS_CACHE_SECONDS = 30
STATE_TTL_SECONDS = 3600
SECRET_FIELDS = ("private_key", "webhook_secret", "client_secret")
PLAIN_FIELDS = ("app_id", "app_slug", "client_id", "api_url", "web_url", "kms_key_version")
DEFAULT_API_URL = "https://api.github.com"
DEFAULT_WEB_URL = "https://github.com"
_STATE_LABEL = b"carrier-github-install-state"


class GitHubNotConfigured(GitHubApiError):
    pass


@dataclass(frozen=True)
class GitHubConfig:
    source: str  # "env" | "ui"
    app_id: str
    app_slug: str
    client_id: str
    api_url: str
    web_url: str
    kms_key_version: str
    private_key: str
    webhook_secret: str
    client_secret: str

    def provider_key(self) -> tuple:
        digest = hashlib.sha256(self.private_key.encode()).hexdigest() if self.private_key else ""
        return (self.app_id, self.api_url, self.kms_key_version, digest)


def normalize_url(url: str | None, default: str) -> str:
    url = (url or default).strip().rstrip("/")
    parsed = urlparse(url)
    if parsed.scheme != "https" or not parsed.netloc:
        raise IntegrationConfigError(f"not an https URL: {url!r}")
    return url


def _check_app_id(value: Any) -> str:
    text = str(value or "").strip()
    if not text.isdigit():
        raise IntegrationConfigError("the App ID is the number on the App's settings page")
    return text


def _check_slug(value: Any) -> str:
    text = str(value or "").strip()
    if text and not all(c.isalnum() or c == "-" for c in text):
        raise IntegrationConfigError("the App slug is the last part of https://github.com/apps/<slug>")
    return text


def _b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def _unb64u(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def _iso(value: Any) -> str | None:
    if isinstance(value, dt.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=dt.timezone.utc)
        return value.isoformat()
    return value


class GitHubIntegration:
    def __init__(
        self,
        settings: Any,
        store: IntegrationSettingsStore | None,
        *,
        installations: InstallationStore,
        policy_store: IntegrationSettingsStore | None,
        claims: ClaimStore | None,
        encrypt: Encryptor | None = None,
        decrypt: Encryptor | None = None,
        read_ref: RefReader | None = None,
        app_api_factory: Callable[[GitHubConfig, GitHubAppTokenProvider], GitHubAppApi] | None = None,
        client_factory: Callable[[GitHubConfig, int], GitHubClient] | None = None,
        manifest_api_factory: Callable[[str], GitHubManifestApi] | None = None,
        oauth_checker: Callable[..., Any] | None = None,
        clock: Callable[[], float] = time.time,
    ) -> None:
        self._settings = settings
        self._store = store
        self.installations = installations
        self._policy_store = policy_store
        self.claims = claims
        self._codec = SecretCodec(
            "github", settings, kms_setting="github_secret_kms_key",
            encrypt=encrypt, decrypt=decrypt, read_ref=read_ref,
        )
        self._app_api_factory = app_api_factory
        self._client_factory = client_factory
        self._manifest_api_factory = manifest_api_factory
        self._oauth_checker = oauth_checker
        self._clock = clock
        self._config_cache: tuple[float, GitHubConfig | None] | None = None
        self._status_cache: tuple[float, dict[str, Any]] | None = None
        self._provider: tuple[tuple, GitHubAppTokenProvider] | None = None
        self._lock = asyncio.Lock()

    # ── effective configuration ───────────────────────────────────────────

    def kms_key(self) -> str:
        return self._codec.kms_key()

    def invalidate(self) -> None:
        self._config_cache = None
        self._status_cache = None

    def _env(self, field: str) -> str:
        names = {
            "app_id": "github_app_id", "app_slug": "github_app_slug", "client_id": "github_app_client_id",
            "api_url": "github_api_url", "web_url": "github_web_url",
            "kms_key_version": "github_app_kms_key_version", "private_key": "github_app_private_key",
            "webhook_secret": "github_app_webhook_secret", "client_secret": "github_app_client_secret",
        }
        return str(getattr(self._settings, names[field], None) or "").strip()

    def _env_configured(self) -> bool:
        return bool(self._settings.github_env_configured())

    async def config(self) -> GitHubConfig | None:
        """The resolved configuration, or ``None`` when GitHub is not set up.

        Raises :class:`GitHubApiError` when a stored secret cannot be
        resolved; a broken UI override never falls back to the deployment's.
        """
        cached = self._config_cache
        if cached is not None and time.monotonic() - cached[0] < CONFIG_CACHE_SECONDS:
            return cached[1]
        async with self._lock:
            cached = self._config_cache
            if cached is not None and time.monotonic() - cached[0] < CONFIG_CACHE_SECONDS:
                return cached[1]
            cfg = await self._resolve()
            self._config_cache = (time.monotonic(), cfg)
            return cfg

    async def _resolve(self) -> GitHubConfig | None:
        doc = await self._store.load() if self._store is not None else None
        if doc and doc.get("app_id"):
            api_url = normalize_url(doc.get("api_url"), DEFAULT_API_URL)
            try:
                values = {f: await self._codec.reveal(f, doc.get(f), api_url) for f in SECRET_FIELDS}
            except IntegrationSecretError as exc:
                raise GitHubApiError(str(exc)) from exc
            plain = {f: str(doc.get(f) or "").strip() for f in PLAIN_FIELDS}
            plain.update(api_url=api_url, web_url=normalize_url(doc.get("web_url"), DEFAULT_WEB_URL))
            return GitHubConfig(source="ui", **plain, **values)
        if self._env_configured():
            plain = {f: self._env(f) for f in PLAIN_FIELDS}
            plain.update(
                api_url=normalize_url(plain["api_url"], DEFAULT_API_URL),
                web_url=normalize_url(plain["web_url"], DEFAULT_WEB_URL),
            )
            return GitHubConfig(source="env", **plain, **{f: self._env(f) for f in SECRET_FIELDS})
        return None

    async def _require(self) -> GitHubConfig:
        cfg = await self.config()
        if cfg is None:
            raise GitHubNotConfigured("GitHub is not configured on this carrier")
        return cfg

    # ── tokens and clients ────────────────────────────────────────────────

    def _provider_for(self, cfg: GitHubConfig) -> GitHubAppTokenProvider:
        """One provider per effective App key, so installation tokens stay
        cached across calls (until five minutes before they expire)."""
        key = cfg.provider_key()
        if self._provider is not None and self._provider[0] == key:
            return self._provider[1]
        if not cfg.kms_key_version and not cfg.private_key:
            raise GitHubNotConfigured("the GitHub App needs a KMS key version or a private key")
        try:
            provider = GitHubAppTokenProvider(
                cfg.app_id, None, cfg.kms_key_version or None, api_url=cfg.api_url,
                # A pasted PEM wins over KMS only when no KMS key version is set.
                signer=pem_signer(cfg.private_key) if cfg.private_key and not cfg.kms_key_version else None,
                require_installation=False,
            )
        except GitHubAppError as exc:
            raise GitHubNotConfigured(str(exc)) from exc
        self._provider = (key, provider)
        return provider

    async def provider(self) -> GitHubAppTokenProvider:
        return self._provider_for(await self._require())

    async def app_api(self) -> GitHubAppApi:
        cfg = await self._require()
        provider = self._provider_for(cfg)
        if self._app_api_factory is not None:
            return self._app_api_factory(cfg, provider)
        return GitHubAppRestApi(provider, float(getattr(self._settings, "github_timeout_seconds", 15.0)))

    async def client(self, installation_id: int) -> GitHubClient:
        """Actions in one installation carrier knows (and that is not suspended)."""
        cfg = await self._require()
        inst = await self.installations.get(int(installation_id))
        if inst is None:
            raise GitHubApiError(f"installation {installation_id} is not connected to carrier")
        if inst.suspended:
            raise GitHubApiError(f"installation {installation_id} is suspended")
        if self._client_factory is not None:
            return self._client_factory(cfg, int(installation_id))
        return GitHubRestClient(
            self._provider_for(cfg), int(installation_id),
            float(getattr(self._settings, "github_timeout_seconds", 15.0)),
        )

    async def client_for(self, installation_id: int | str | None, repositories: list[str]) -> GitHubClient:
        """A client for a workflow step: the given installation (an event's),
        else the one :meth:`select_installation` picks for *repositories*."""
        if not str(installation_id or "").strip():
            cfg = await self._require()
            try:
                installation_id = await self.select_installation(cfg, repositories)
            except GitHubAppError as exc:
                raise GitHubApiError(str(exc)) from exc
        return await self.client(int(str(installation_id).strip()))

    # ── installation tokens for the broker, agent env and MCP client ──────
    #
    # :class:`~app.infrastructure.integrations.github_app.GitHubAppTokens`:
    # registered at startup with ``set_github_app_source``, so the credential
    # broker, ``{"github_app": true}`` tool env and the backend's MCP client
    # mint with the same effective App as the integration itself.

    def _default_installation(self, cfg: GitHubConfig) -> str:
        """``GITHUB_APP_INSTALLATION_ID``, for the deployment's App only: it
        names an installation of that App, not of one saved in the UI."""
        if cfg.source != "env":
            return ""
        return str(getattr(self._settings, "github_app_installation_id", None) or "").strip()

    async def select_installation(self, cfg: GitHubConfig, repositories: list[str] | None) -> str:
        """The installation a token for *repositories* is minted in.

        * ``owner/name`` repositories (all one owner) pick the connected
          installation on that account;
        * else the deployment's default installation (env App only);
        * else, with no repositories, the only connected installation.

        Only installations carrier connected (and not suspended) are picked;
        the deployment's default is trusted as configured, as before.
        """
        owners = sorted({r.split("/", 1)[0].strip().lower() for r in repositories or [] if "/" in r})
        if len(owners) > 1:
            raise GitHubAppError(
                f"the repositories belong to several owners ({', '.join(owners)}); "
                "one installation token covers one owner"
            )
        connected = await self.installations.list_all()
        default = self._default_installation(cfg)

        def checked(inst: GitHubInstallation) -> str:
            if inst.suspended:
                raise GitHubAppError(f"the GitHub App installation on '{inst.account}' is suspended")
            return str(inst.installation_id)

        def default_or_none() -> str | None:
            if not default:
                return None
            known = next((i for i in connected if str(i.installation_id) == default), None)
            return checked(known) if known is not None else default

        if owners:
            match = next((i for i in connected if i.account.lower() == owners[0]), None)
            if match is not None:
                return checked(match)
            chosen = default_or_none()
            if chosen:
                return chosen
            raise GitHubAppError(f"no GitHub App installation on '{owners[0]}' is connected to carrier")
        chosen = default_or_none()
        if chosen:
            return chosen
        active = [i for i in connected if not i.suspended]
        if len(active) == 1:
            return str(active[0].installation_id)
        if not active:
            raise GitHubAppError("no GitHub App installation is connected to carrier")
        raise GitHubAppError(
            f"{len(active)} GitHub App installations are connected; name the repositories "
            "(owner/name) to choose one"
        )

    async def tokens_configured(self) -> bool:
        """Whether an installation token could be minted: an App with a key
        and a default or connected installation. Never raises."""
        try:
            cfg = await self.config()
            if cfg is None or not (cfg.kms_key_version or cfg.private_key):
                return False
            if self._default_installation(cfg):
                return True
            return any(not i.suspended for i in await self.installations.list_all())
        except Exception as exc:  # noqa: BLE001
            logger.warning("GitHub App token check failed: %s", type(exc).__name__)
            return False

    async def installation_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> str:
        """An installation token of the effective App, in the installation
        :meth:`select_installation` picks, narrowed to *repositories* /
        *permissions*. Cached by the provider, registered with the masker."""
        try:
            cfg = await self._require()
            provider = self._provider_for(cfg)
        except GitHubApiError as exc:
            raise GitHubAppError(str(exc)) from exc
        inst = await self.select_installation(cfg, repositories)
        return await provider.installation_token(repositories, permissions, installation_id=inst)

    async def installation_permissions(self, repositories: list[str] | None = None) -> dict[str, str] | None:
        """The permissions of the installation :meth:`select_installation`
        picks; None when unknown. Never raises."""
        try:
            cfg = await self._require()
            provider = self._provider_for(cfg)
            inst = await self.select_installation(cfg, repositories)
            return await provider.installation_permissions(inst)
        except Exception as exc:  # noqa: BLE001
            logger.info("GitHub App permissions unavailable: %s", type(exc).__name__)
            return None

    async def invalidate_token(
        self, repositories: list[str] | None = None, permissions: dict[str, str] | None = None,
    ) -> None:
        try:
            cfg = await self._require()
            inst = await self.select_installation(cfg, repositories)
            self._provider_for(cfg).invalidate(repositories, permissions, installation_id=inst)
        except (GitHubApiError, GitHubAppError):
            pass

    # ── webhook signature ─────────────────────────────────────────────────

    async def verify_signature(self, body: bytes, signature: str | None) -> bool:
        """``X-Hub-Signature-256: sha256=<hex>`` over the raw body, compared in
        constant time. ``False`` without a webhook secret."""
        try:
            cfg = await self.config()
        except GitHubApiError:
            return False
        if cfg is None or not cfg.webhook_secret or not signature:
            return False
        if not signature.strip().lower().startswith("sha256="):
            return False
        return validate_webhook_signature(body, signature, cfg.webhook_secret)

    # ── status ────────────────────────────────────────────────────────────

    async def status(self) -> dict[str, Any]:
        """``{status: not_configured | unavailable | ok, detail}``. Never raises,
        never reveals a secret. Cached for :data:`STATUS_CACHE_SECONDS`."""
        cached = self._status_cache
        if cached is not None and time.monotonic() - cached[0] < STATUS_CACHE_SECONDS:
            return cached[1]
        result = await self._probe()
        self._status_cache = (time.monotonic(), result)
        return result

    async def test_connection(self) -> dict[str, Any]:
        """The connection test, uncached: ``GET /app`` with the App JWT, then
        the App's installations as GitHub lists them."""
        self._status_cache = None
        return await self.status()

    async def _probe(self) -> dict[str, Any]:
        try:
            cfg = await self.config()
        except Exception as exc:  # noqa: BLE001
            return {"status": "unavailable", "detail": str(exc)[:200] if isinstance(exc, GitHubApiError) else type(exc).__name__}
        if cfg is None:
            return {"status": "not_configured", "detail": None}
        try:
            api = await self.app_api()
            app = await api.get_app()
            listed = await api.list_installations()
        except GitHubApiError as exc:
            if exc.status_code == 401:
                return {"status": "unavailable", "detail": "GitHub rejected the App JWT (App ID or key wrong?)"}
            return {"status": "unavailable", "detail": str(exc)[:200]}
        except Exception as exc:  # noqa: BLE001
            logger.warning("GitHub status probe failed: %s", type(exc).__name__)
            return {"status": "unavailable", "detail": type(exc).__name__}
        parts = [f"App '{app.get('slug') or app.get('name') or cfg.app_id}'", f"{len(listed)} installation(s) on GitHub"]
        if not cfg.webhook_secret:
            parts.append("no webhook secret: GitHub events are refused")
        return {"status": "ok", "detail": "; ".join(parts), "app_slug": app.get("slug")}

    # ── settings API ──────────────────────────────────────────────────────

    async def describe(self, *, webhook_url: str, setup_url: str) -> dict[str, Any]:
        """The effective settings as the UI shows them. Never a secret value."""
        env = self._env_configured()
        doc = await self._store.load() if self._store is not None else None
        if doc:
            source = "ui"
            plain = {f: str(doc.get(f) or "") for f in PLAIN_FIELDS}
            kinds = {f: secret_kind(doc.get(f)) for f in SECRET_FIELDS}
        elif env:
            source = "env"
            plain = {f: self._env(f) for f in PLAIN_FIELDS}
            kinds = {f: ("deployment" if self._env(f) else None) for f in SECRET_FIELDS}
        else:
            source = None
            plain = {f: "" for f in PLAIN_FIELDS}
            kinds = {f: None for f in SECRET_FIELDS}
        plain["api_url"] = plain["api_url"] or DEFAULT_API_URL
        plain["web_url"] = plain["web_url"] or DEFAULT_WEB_URL
        return {
            "configured": source is not None,
            "source": source,
            "env_configured": env,
            "editable": self._store is not None,
            **plain,
            # "deployment" | "encrypted" | "secret_ref" | None (unset)
            **kinds,
            **{f"{f}_ref": secret_ref_of(doc, f) for f in SECRET_FIELDS},
            "kms_available": bool(self.kms_key()),
            "webhook_url": webhook_url,
            "setup_url": setup_url,
            "can_install": bool(source and plain["app_slug"] and kinds["webhook_secret"]),
            # "Create GitHub App" (manifest flow): GitHub hands over a private
            # key, which only a KMS key can protect at rest.
            "can_create_app": self._store is not None and bool(self.kms_key()),
            "updated_by": (doc or {}).get("updated_by"),
            "updated_at": _iso((doc or {}).get("updated_at")),
            **(await self.status()),
        }

    async def save(self, update: dict[str, Any], *, actor: str | None) -> None:
        """Store (or change) the UI override; the same rules as Sentry's:
        typed secrets are KMS-encrypted (bound to the API host), references
        must be bound to it, deployment secrets are never copied."""
        if self._store is None:
            raise IntegrationConfigError("no settings store on this carrier", 503)
        env = self._env_configured()
        current = await self._store.load() or {}

        def base(field: str) -> str:
            if field in update and update[field] is not None:
                return str(update[field]).strip()
            if current:
                return str(current.get(field) or "")
            return self._env(field) if env else ""

        api_url = normalize_url(base("api_url"), DEFAULT_API_URL)
        doc: dict[str, Any] = {
            "app_id": _check_app_id(base("app_id")),
            "app_slug": _check_slug(base("app_slug")),
            "client_id": base("client_id"),
            "api_url": api_url,
            "web_url": normalize_url(base("web_url"), DEFAULT_WEB_URL),
            "kms_key_version": base("kms_key_version"),
        }
        host_changed = bool(current) and host_of(api_url) != host_of(current.get("api_url") or DEFAULT_API_URL)
        doc.update(keep_or_replace_secrets(
            fields=SECRET_FIELDS, update=update, current=current, host_changed=host_changed,
            env_secret_set=lambda f: env and bool(self._env(f)),
        ))
        for field in SECRET_FIELDS:
            change = update.get(field)
            if change is not None:
                if field == "private_key" and change.get("value"):
                    try:  # refuse a malformed key now, not at first use
                        pem_signer(str(change["value"]).strip())
                    except GitHubAppError as exc:
                        raise IntegrationConfigError(str(exc)) from exc
                protected = await self._codec.protect(field, change, api_url)
                if protected:
                    doc[field] = protected
                else:
                    doc.pop(field, None)
            elif (doc.get(field) or {}).get("secret_ref"):
                check_ref_binding(doc[field]["secret_ref"], api_url, self._settings)
        if not doc["kms_key_version"] and not doc.get("private_key"):
            raise IntegrationConfigError("give the App's KMS key version or its private key")
        doc["updated_by"] = actor
        doc["updated_at"] = dt.datetime.now(dt.timezone.utc)
        await self._store.save(doc)
        self.invalidate()
        logger.info("GitHub settings override stored by %s (app=%s, host=%s)", actor or "?", doc["app_id"], host_of(api_url))

    async def delete(self) -> None:
        """Remove the UI override: the deployment's settings (if any) apply again."""
        if self._store is not None:
            await self._store.delete()
        self.invalidate()

    # ── policy ────────────────────────────────────────────────────────────

    async def policy(self) -> GitHubPolicy:
        doc = await self._policy_store.load() if self._policy_store is not None else None
        if not doc:
            return GitHubPolicy()
        try:
            return GitHubPolicy.model_validate({k: v for k, v in doc.items() if k not in ("updated_by", "updated_at")})
        except ValidationError:
            logger.exception("stored GitHub policy is invalid; no rule applies until it is saved again")
            return GitHubPolicy()

    async def describe_policy(self) -> dict[str, Any]:
        doc = await self._policy_store.load() if self._policy_store is not None else None
        return {
            **(await self.policy()).model_dump(),
            "known_events": list(ev.ROUTED_EVENTS),   # what a rule's ``events`` may name
            "editable": self._policy_store is not None,
            "updated_by": (doc or {}).get("updated_by"),
            "updated_at": _iso((doc or {}).get("updated_at")),
        }

    async def save_policy(self, data: dict[str, Any], *, actor: str | None) -> None:
        if self._policy_store is None:
            raise IntegrationConfigError("no settings store on this carrier", 503)
        try:
            policy = GitHubPolicy.model_validate(data)
        except ValidationError as exc:
            raise IntegrationConfigError("; ".join(e["msg"] for e in exc.errors())) from exc
        await self._policy_store.save({
            **policy.model_dump(), "updated_by": actor, "updated_at": dt.datetime.now(dt.timezone.utc),
        })
        logger.info("GitHub routing policy stored by %s (%d rules)", actor or "?", len(policy.rules))

    # ── installation flow ─────────────────────────────────────────────────

    def _state_key(self, cfg: GitHubConfig) -> bytes:
        return hmac.new(cfg.webhook_secret.encode("utf-8"), _STATE_LABEL, hashlib.sha256).digest()

    async def install_url(self, *, actor: str | None) -> str:
        """GitHub's install page for this App, with a signed single-use state."""
        cfg = await self._require()
        if not cfg.app_slug:
            raise IntegrationConfigError("set the App slug first")
        if not cfg.webhook_secret:
            raise IntegrationConfigError("set the webhook secret first: it signs the install state and every event")
        payload = _b64u(json.dumps(self._new_state(actor), separators=(",", ":")).encode())
        sig = _b64u(hmac.new(self._state_key(cfg), payload.encode("ascii"), hashlib.sha256).digest())
        return f"{cfg.web_url}/apps/{cfg.app_slug}/installations/new?{urlencode({'state': f'{payload}.{sig}'})}"

    async def _consume_state(self, cfg: GitHubConfig, state: str | None) -> dict[str, Any] | None:
        """The state's claims if it is ours, unexpired and unused; else ``None``."""
        if not state or "." not in state or not cfg.webhook_secret:
            return None
        payload, _, sig = state.partition(".")
        expected = _b64u(hmac.new(self._state_key(cfg), payload.encode("ascii"), hashlib.sha256).digest())
        if not hmac.compare_digest(expected, sig):
            return None
        try:
            claims = json.loads(_unb64u(payload))
        except ValueError:
            return None
        return claims if await self._use_state(claims) else None

    def _new_state(self, actor: str | None, **extra: Any) -> dict[str, Any]:
        """The claims of a fresh state: a nonce, the initiating admin and the
        expiry (:data:`STATE_TTL_SECONDS`)."""
        return {
            "n": pysecrets.token_urlsafe(16), "a": actor or "", "e": int(self._clock()) + STATE_TTL_SECONDS, **extra,
        }

    async def _use_state(self, claims: Any) -> bool:
        """``True`` once for an authenticated state's claims that are unexpired;
        the nonce is claimed until it would expire anyway, so a replay fails."""
        if not isinstance(claims, dict) or not claims.get("n"):
            return False
        try:
            remaining = int(claims.get("e") or 0) - int(self._clock())
        except (TypeError, ValueError):
            return False
        if remaining <= 0:
            return False
        if self.claims is not None and not await self.claims.claim(f"state:{claims['n']}", remaining):
            return False
        return True

    async def complete_setup(
        self,
        *,
        installation_id: str | None,
        setup_action: str | None,
        state: str | None,
        code: str | None = None,
    ) -> dict[str, Any]:
        """Handle GitHub's redirect to the setup URL. Returns ``{status, installation?}``.

        ``install``: needs a valid state from :meth:`install_url`. ``update``
        (repository selection changed on GitHub): refreshes an installation
        carrier already has, state or not. ``request`` (an org owner must
        approve): nothing to store yet. Whatever the browser says, the
        installation itself is read from GitHub with the App JWT.
        """
        cfg = await self._require()
        if setup_action == "request":
            return {"status": "requested"}
        try:
            inst_id = int(str(installation_id or "").strip())
        except ValueError as exc:
            raise IntegrationConfigError("missing or invalid installation_id", 400) from exc
        claims = await self._consume_state(cfg, state)
        known = await self.installations.get(inst_id)
        if claims is None and not (setup_action == "update" and known):
            raise IntegrationConfigError("the install link expired or was not issued by this carrier; start again from carrier", 400)
        if code and cfg.client_id and cfg.client_secret and self._oauth_checker is not None:
            if not await self._oauth_checker(cfg, code, inst_id):
                raise IntegrationConfigError("the installing user cannot see this installation", 403)
        stored = await self.refresh_installation(inst_id, actor=(claims or {}).get("a") or None, new=known is None)
        return {"status": "installed" if known is None else "updated", "installation": stored}

    async def refresh_installation(self, installation_id: int, *, actor: str | None = None, new: bool = False) -> GitHubInstallation:
        """Read one installation (and its repositories) from GitHub and store it."""
        api = await self.app_api()
        try:
            view = ev.installation_view(await api.get_installation(installation_id))
            repos = await api.list_installation_repositories(installation_id) if not view["suspended"] else []
        except GitHubApiError as exc:
            if exc.status_code == 404:
                raise IntegrationConfigError("this installation does not belong to the configured GitHub App", 400) from exc
            raise IntegrationConfigError(str(exc), 502) from exc
        fields = {**view, "repositories": repos}
        if new:
            fields["created_by"] = actor
        await self.installations.upsert(installation_id, fields)
        logger.info(
            "GitHub installation %s (%s) stored: %s, %d repositories",
            installation_id, view["account"], view["repository_selection"], len(repos),
        )
        return await self.installations.get(installation_id) or GitHubInstallation.model_validate(
            {"installation_id": installation_id, **fields},
        )

    async def list_installations(self) -> list[dict[str, Any]]:
        return [i.model_dump(mode="json") for i in await self.installations.list_all()]

    async def remove_installation(self, installation_id: int) -> bool:
        """Stop acting on an installation. The App stays installed on GitHub
        (uninstall it there); its events are then ignored."""
        removed = await self.installations.delete(int(installation_id))
        if removed:
            logger.info("GitHub installation %s removed from carrier", installation_id)
        return removed

    # ── creating the App from a manifest ──────────────────────────────────

    async def _app_configured(self) -> bool:
        """Whether an App is set up, in the UI or by the deployment. Reads no
        secret, so a broken override still counts as configured."""
        doc = await self._store.load() if self._store is not None else None
        return bool(doc) or self._env_configured()

    async def _seal_state(self, claims: dict[str, Any], base_url: str) -> str:
        """A manifest state: the claims KMS-encrypted (authenticated, bound to
        this carrier's host), URL-safe. There is no App secret yet to sign
        with, as the install state is."""
        sealed = await self._codec.protect(
            mf.STATE_FIELD, {"value": json.dumps(claims, separators=(",", ":"))}, base_url,
        )
        return _b64u(base64.b64decode(sealed["secret_enc"].removeprefix(ENC_PREFIX)))

    async def _open_state(self, state: str | None, base_url: str) -> dict[str, Any] | None:
        """The manifest state's claims if this carrier issued it, it is
        unexpired and unused; else ``None``."""
        if not state or len(state) > 4096:
            return None
        try:
            blob = ENC_PREFIX + base64.b64encode(_unb64u(state)).decode("ascii")
            claims = json.loads(await self._codec.reveal(mf.STATE_FIELD, {"secret_enc": blob}, base_url))
        except (IntegrationSecretError, ValueError):
            return None
        if not isinstance(claims, dict) or claims.get("k") != mf.STATE_KIND:
            return None
        return claims if await self._use_state(claims) else None

    async def start_manifest(
        self,
        *,
        base_url: str,
        events_url: str,
        setup_url: str,
        redirect_url: str,
        actor: str | None,
        org: str | None = None,
        name: str | None = None,
        public: bool = False,
        replace: bool = False,
        web_url: str | None = None,
        api_url: str | None = None,
    ) -> dict[str, Any]:
        """The manifest and the GitHub page to POST it to, with a sealed,
        single-use state bound to *actor*. Returns ``{post_url, manifest}``.

        Refused when an App is configured already (unless *replace*), and
        when no KMS key could protect the private key GitHub will hand over:
        both are checked before the App exists on GitHub.
        """
        if self._store is None:
            raise IntegrationConfigError("no settings store on this carrier", 503)
        if not replace and await self._app_configured():
            raise IntegrationConfigError(
                "a GitHub App is already configured; remove it first or replace it explicitly", 409,
            )
        if not self.kms_key():
            raise IntegrationConfigError(
                "no KMS key is configured (GITHUB_SECRET_KMS_KEY / INTEGRATION_SECRET_KMS_KEY), so the "
                "App's private key could not be stored; set one, or create the App by hand"
            )
        if not str(base_url or "").strip():
            raise IntegrationConfigError("BASE_URL is not set: GitHub needs carrier's public URL")
        # GitHub Enterprise Server: the hosts the request names, else the
        # deployment's (GITHUB_WEB_URL / GITHUB_API_URL), else github.com.
        web = normalize_url(web_url or self._env("web_url"), DEFAULT_WEB_URL)
        if api_url:
            api = normalize_url(api_url, DEFAULT_API_URL)
        elif not web_url and self._env("api_url"):
            api = normalize_url(self._env("api_url"), DEFAULT_API_URL)
        else:
            api = DEFAULT_API_URL if host_of(web) == host_of(DEFAULT_WEB_URL) else f"{web}/api/v3"
        org_login = mf.check_org(org)
        manifest = mf.build_manifest(
            name=mf.check_app_name(name, base_url), base_url=base_url, events_url=events_url,
            setup_url=setup_url, redirect_url=redirect_url, public=public,
        )
        state = await self._seal_state(
            self._new_state(actor, k=mf.STATE_KIND, o=org_login, r=bool(replace), w=web, u=api), base_url,
        )
        logger.info(
            "GitHub App manifest flow started by %s (owner=%s, public=%s, replace=%s, host=%s)",
            actor or "?", org_login or "personal account", bool(public), bool(replace), host_of(web),
        )
        return {"post_url": mf.new_app_url(web, org_login, state), "manifest": manifest}

    async def complete_manifest(self, *, code: str | None, state: str | None, base_url: str) -> dict[str, Any]:
        """Handle GitHub's redirect after it created the App from the manifest.

        Checks the state, exchanges *code* (valid one hour, once) for the
        App's credentials and stores them as the UI settings (private key,
        webhook secret and client secret KMS-encrypted). Returns
        ``{status: "created", app_id, app_slug}``; never a secret.
        """
        claims = await self._open_state(state, base_url)
        if claims is None:
            raise IntegrationConfigError(
                "the Create GitHub App link expired or was not issued by this carrier; start again from carrier", 400,
            )
        if not claims.get("r") and await self._app_configured():
            raise IntegrationConfigError(
                "a GitHub App was configured meanwhile; the new App was not stored (delete it on GitHub)", 409,
            )
        if not code:
            raise IntegrationConfigError("GitHub sent no manifest code", 400)
        api_url = normalize_url(claims.get("u"), DEFAULT_API_URL)
        web_url = normalize_url(claims.get("w"), DEFAULT_WEB_URL)
        api = (
            self._manifest_api_factory(api_url) if self._manifest_api_factory is not None
            else GitHubManifestRestApi(api_url, float(getattr(self._settings, "github_timeout_seconds", 15.0)))
        )
        try:
            app = await api.convert_manifest(code)
        except GitHubApiError as exc:
            raise IntegrationConfigError(str(exc), 502) from exc
        secrets = {"private_key": app.get("pem"), "webhook_secret": app.get("webhook_secret"),
                   "client_secret": app.get("client_secret")}
        for value in secrets.values():
            mask(str(value or ""))
        if not (app.get("id") and app.get("slug") and secrets["private_key"] and secrets["webhook_secret"]):
            raise IntegrationConfigError("GitHub's answer lacks the App's ID, slug, key or webhook secret", 502)
        actor = str(claims.get("a") or "") or None
        await self.save({
            "app_id": str(app["id"]), "app_slug": str(app["slug"]), "client_id": str(app.get("client_id") or ""),
            "api_url": api_url, "web_url": web_url, "kms_key_version": "",
            **{f: {"value": str(v)} for f, v in secrets.items() if v},
        }, actor=actor)
        owner = (app.get("owner") or {}).get("login") if isinstance(app.get("owner"), dict) else None
        logger.info(
            "GitHub App %s (id %s, owner %s) created from the manifest by %s",
            app["slug"], app["id"], owner or "?", actor or "?",
        )
        return {"status": "created", "app_id": str(app["id"]), "app_slug": str(app["slug"])}

    # ── keeping installations in sync with webhooks ───────────────────────

    async def sync_from_event(self, event: str, payload: dict[str, Any]) -> str:
        """Apply an ``installation`` / ``installation_repositories`` delivery to
        a stored installation. Returns what happened (for logs and tests).

        Unknown installations are not added here: only the setup flow, which
        a carrier super admin started, connects one.
        """
        inst = payload.get("installation") or {}
        if not inst.get("id"):
            return "ignored"
        inst_id = int(inst["id"])
        action = str(payload.get("action") or "")
        known = await self.installations.get(inst_id)
        if known is None:
            return "unknown_installation"
        if event == "installation" and action == "deleted":
            await self.installations.delete(inst_id)
            return "deleted"
        if event == "installation":
            fields = ev.installation_view(inst)
            if action == "created" and payload.get("repositories") is not None:
                fields["repositories"] = sorted(r["full_name"] for r in payload["repositories"] if r.get("full_name"))
            await self.installations.upsert(inst_id, fields)
            return action or "updated"
        repos = set(known.repositories)
        repos |= {r["full_name"] for r in payload.get("repositories_added") or [] if r.get("full_name")}
        repos -= {r["full_name"] for r in payload.get("repositories_removed") or [] if r.get("full_name")}
        await self.installations.upsert(inst_id, {
            "repositories": sorted(repos),
            "repository_selection": str(payload.get("repository_selection") or known.repository_selection),
        })
        return f"repositories_{action}"
