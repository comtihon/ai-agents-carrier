"""The Sentry integration: where its settings come from, how its secrets are
kept, and whether carrier can reach Sentry.

Precedence (see :mod:`app.infrastructure.integration_settings`): settings
stored from the UI override the deployment's (``SENTRY_URL``, ``SENTRY_ORG``,
``SENTRY_AUTH_TOKEN``, ``SENTRY_CLIENT_SECRET``); without stored settings the
deployment's are used. The UI always shows the effective configuration, the
deployment's secrets only as "set by the deployment".

Decrypted values live only in this process's memory (cached for
:data:`CONFIG_CACHE_SECONDS`) and are registered with the secret masker.
"""
from __future__ import annotations

import asyncio
import datetime as dt
import hashlib
import hmac
import logging
import time
from dataclasses import dataclass
from typing import Any, Callable

from app.infrastructure.integration_settings import (
    Encryptor,
    IntegrationConfigError,
    IntegrationSecretError,
    IntegrationSettingsStore,
    RefReader,
    SecretCodec,
    check_ref_binding,
    host_of,
    keep_or_replace_secrets,
    secret_kind,
    secret_ref_of,
)
from app.infrastructure.sentry.client import (
    SentryClient,
    SentryError,
    check_org_slug,
    normalize_base_url,
)

logger = logging.getLogger(__name__)

CONFIG_CACHE_SECONDS = 60
STATUS_CACHE_SECONDS = 30
SECRET_FIELDS = ("auth_token", "client_secret")
DEFAULT_URL = "https://sentry.io"

# Kept for callers and tests written against the Sentry-only names.
SentryConfigError = IntegrationConfigError


class SentryNotConfigured(SentryError):
    pass


@dataclass(frozen=True)
class SentryConfig:
    source: str  # "env" | "ui"
    url: str
    org: str
    auth_token: str
    client_secret: str


class SentryIntegration:
    def __init__(
        self,
        settings: Any,
        store: IntegrationSettingsStore | None,
        *,
        encrypt: Encryptor | None = None,
        decrypt: Encryptor | None = None,
        read_ref: RefReader | None = None,
        client_factory: Callable[[SentryConfig], SentryClient] | None = None,
    ) -> None:
        self._settings = settings
        self._store = store
        self._codec = SecretCodec(
            "sentry", settings, kms_setting="sentry_secret_kms_key",
            encrypt=encrypt, decrypt=decrypt, read_ref=read_ref,
        )
        self._client_factory = client_factory
        self._config_cache: tuple[float, SentryConfig | None] | None = None
        self._status_cache: tuple[float, dict[str, Any]] | None = None
        self._lock = asyncio.Lock()

    # ── effective configuration ───────────────────────────────────────────

    def kms_key(self) -> str:
        return self._codec.kms_key()

    def invalidate(self) -> None:
        self._config_cache = None
        self._status_cache = None

    def _env_secret(self, field: str) -> str:
        return (getattr(self._settings, f"sentry_{field}", None) or "").strip()

    async def config(self) -> SentryConfig | None:
        """The resolved configuration, or ``None`` when Sentry is not set up.

        Raises :class:`SentryError` when a stored secret cannot be resolved:
        configured, but unusable. A broken UI override never falls back to
        the deployment's settings silently.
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

    async def _resolve(self) -> SentryConfig | None:
        doc = await self._store.load() if self._store is not None else None
        if doc and doc.get("auth_token"):
            url = normalize_base_url(doc.get("url") or DEFAULT_URL)
            try:
                values = {f: await self._codec.reveal(f, doc.get(f), url) for f in SECRET_FIELDS}
            except IntegrationSecretError as exc:
                raise SentryError(str(exc)) from exc
            return SentryConfig(
                source="ui", url=url, org=check_org_slug(doc.get("org")),
                auth_token=values["auth_token"], client_secret=values["client_secret"],
            )
        s = self._settings
        if s.sentry_env_configured():
            return SentryConfig(
                source="env",
                url=normalize_base_url(s.sentry_url or DEFAULT_URL),
                org=check_org_slug(s.sentry_org),
                auth_token=self._env_secret("auth_token"),
                client_secret=self._env_secret("client_secret"),
            )
        return None

    # ── use ───────────────────────────────────────────────────────────────

    async def client(self) -> SentryClient:
        cfg = await self.config()
        if cfg is None:
            raise SentryNotConfigured("Sentry is not configured on this carrier")
        if self._client_factory is not None:
            return self._client_factory(cfg)
        return SentryClient(
            cfg.url, cfg.org, cfg.auth_token,
            timeout_seconds=float(getattr(self._settings, "sentry_timeout_seconds", 15.0)),
        )

    async def verify_signature(self, body: bytes, signature: str | None) -> bool:
        """``Sentry-Hook-Signature``: hex HMAC-SHA256 of the raw body, keyed
        with the effective client secret. ``False`` without a secret."""
        try:
            cfg = await self.config()
        except SentryError:
            return False
        if cfg is None or not cfg.client_secret or not signature:
            return False
        expected = hmac.new(cfg.client_secret.encode("utf-8"), body, hashlib.sha256).hexdigest()
        return hmac.compare_digest(expected, signature.strip().lower())

    async def status(self) -> dict[str, Any]:
        """``{status: not_configured | unavailable | ok, detail}``. Never raises,
        never reveals the token or secret. Cached for :data:`STATUS_CACHE_SECONDS`."""
        cached = self._status_cache
        if cached is not None and time.monotonic() - cached[0] < STATUS_CACHE_SECONDS:
            return cached[1]
        result = await self._probe()
        self._status_cache = (time.monotonic(), result)
        return result

    async def _probe(self) -> dict[str, Any]:
        try:
            cfg = await self.config()
        except Exception as exc:  # noqa: BLE001
            return {"status": "unavailable", "detail": str(exc)[:200] if isinstance(exc, SentryError) else type(exc).__name__}
        if cfg is None:
            return {"status": "not_configured", "detail": None}
        try:
            client = await self.client()
            await client.get_organization()
        except SentryError as exc:
            if exc.status_code in (401, 403):
                return {"status": "unavailable", "detail": "Sentry rejected the auth token"}
            if exc.status_code == 404:
                return {"status": "unavailable", "detail": "Sentry organization not found"}
            return {"status": "unavailable", "detail": str(exc)[:200]}
        except Exception as exc:  # noqa: BLE001
            logger.warning("Sentry status probe failed: %s", type(exc).__name__)
            return {"status": "unavailable", "detail": type(exc).__name__}
        if not cfg.client_secret:
            return {"status": "ok", "detail": "no client secret: the Sentry webhook trigger is disabled"}
        return {"status": "ok", "detail": None}

    # ── settings API ──────────────────────────────────────────────────────

    async def describe(self, *, webhook_url: str) -> dict[str, Any]:
        """The effective settings as the UI shows them. Never a secret value."""
        s = self._settings
        env = s.sentry_env_configured()
        doc = await self._store.load() if self._store is not None else None
        if doc:
            source = "ui"
            url, org = doc.get("url") or DEFAULT_URL, doc.get("org") or ""
            kinds = {f: secret_kind(doc.get(f)) for f in SECRET_FIELDS}
        elif env:
            source = "env"
            url, org = s.sentry_url or DEFAULT_URL, s.sentry_org or ""
            kinds = {f: ("deployment" if self._env_secret(f) else None) for f in SECRET_FIELDS}
        else:
            source = None
            url, org = DEFAULT_URL, ""
            kinds = {f: None for f in SECRET_FIELDS}
        return {
            "configured": source is not None,
            # "ui": the stored override is in effect; "env": the deployment's settings.
            "source": source,
            # Whether the deployment configures Sentry too: removing the
            # override then reverts to it.
            "env_configured": env,
            "editable": self._store is not None,
            "url": url,
            "org": org,
            # "deployment" | "encrypted" | "secret_ref" | None (unset)
            "auth_token": kinds["auth_token"],
            "client_secret": kinds["client_secret"],
            "auth_token_ref": secret_ref_of(doc, "auth_token"),
            "client_secret_ref": secret_ref_of(doc, "client_secret"),
            "kms_available": bool(self.kms_key()),
            "webhook_url": webhook_url,
            "updated_by": (doc or {}).get("updated_by"),
            "updated_at": _iso((doc or {}).get("updated_at")),
            **(await self.status()),
        }

    async def save(self, update: dict[str, Any], *, actor: str | None) -> None:
        """Store (or change) the UI override.

        *update*: ``url``, ``org`` and, per secret field, ``{"value": str}``
        (typed in; KMS-encrypted) or ``{"secret_ref": str}`` (Secret Manager);
        a field left out keeps what the override stores. A first override of a
        deployment configuration starts from the deployment's URL and org but
        needs its secrets entered again. Changing the host needs every stored
        ciphertext re-entered: it is bound to the old host.
        """
        if self._store is None:
            raise IntegrationConfigError("no settings store on this carrier", 503)
        s = self._settings
        env = s.sentry_env_configured()
        current = await self._store.load() or {}
        base_url = current.get("url") or (s.sentry_url if env else None) or DEFAULT_URL
        base_org = current.get("org") if current else (s.sentry_org if env else None)
        try:
            url = normalize_base_url(update.get("url") or base_url)
            org = check_org_slug(update.get("org") if update.get("org") is not None else base_org)
        except SentryError as exc:
            raise IntegrationConfigError(str(exc)) from exc

        host_changed = bool(current) and host_of(url) != host_of(current.get("url") or DEFAULT_URL)
        doc: dict[str, Any] = {"url": url, "org": org}
        doc.update(keep_or_replace_secrets(
            fields=SECRET_FIELDS, update=update, current=current, host_changed=host_changed,
            env_secret_set=lambda f: env and bool(self._env_secret(f)),
        ))
        for field in SECRET_FIELDS:
            change = update.get(field)
            if change is not None:
                protected = await self._codec.protect(field, change, url)
                if protected:
                    doc[field] = protected
                else:
                    doc.pop(field, None)
            elif (doc.get(field) or {}).get("secret_ref"):
                check_ref_binding(doc[field]["secret_ref"], url, s)
        if not doc.get("auth_token"):
            raise IntegrationConfigError("an auth token is required")
        doc["updated_by"] = actor
        doc["updated_at"] = dt.datetime.now(dt.timezone.utc)
        await self._store.save(doc)
        self.invalidate()
        logger.info("Sentry settings override stored by %s (org=%s, host=%s)", actor or "?", org, host_of(url))

    async def delete(self) -> None:
        """Remove the UI override: the deployment's settings (if any) apply again."""
        if self._store is not None:
            await self._store.delete()
        self.invalidate()


def _iso(value: Any) -> str | None:
    if isinstance(value, dt.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=dt.timezone.utc)
        return value.isoformat()
    return value
