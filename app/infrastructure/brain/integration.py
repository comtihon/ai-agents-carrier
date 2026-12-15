"""The shared memory (gbrain) integration: where its settings come from and
the client built from them.

Precedence (see :mod:`app.infrastructure.integration_settings`): settings
stored from the UI override the deployment's (``GBRAIN_URL``,
``GBRAIN_API_KEY``, ``GBRAIN_TOOL_PREFIX``, ``GBRAIN_WRITE_NAMESPACE``,
``GBRAIN_TIMEOUT_SECONDS``); without stored settings the deployment's are
used. Saving or removing an override takes effect without a restart: the
client is rebuilt from the new effective configuration.

Stays deployment-only: ``GBRAIN_WRITE_PREFIXES_ALLOWED`` (operator allowlist)
and the grant signing key.

A URL entered in the UI may use ``http`` only for a host listed in
``EGRESS_ALLOWED_INTERNAL_HOSTS`` (typically the in-cluster service,
``http://gbrain.gbrain.svc.cluster.local:3131/mcp``) and ``https`` otherwise,
and every request to it goes through the egress guard: the UI can never point
carrier at an internal host the operator did not allow. The deployment's URL
is trusted as before.
"""
from __future__ import annotations

import asyncio
import datetime as dt
import logging
import re
import time
from dataclasses import dataclass
from typing import Any, Callable

import httpx

from app.infrastructure.brain.gbrain_client import BrainStatus, GbrainClient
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

logger = logging.getLogger(__name__)

CONFIG_CACHE_SECONDS = 60
SECRET_FIELDS = ("api_key",)
DEFAULT_NAMESPACE = "carrier"
_TOOL_PREFIX = re.compile(r"^[A-Za-z0-9_.-]{0,32}$")
_NAMESPACE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}(/[A-Za-z0-9][A-Za-z0-9_-]{0,63}){0,3}$")


class GbrainConfigError(IntegrationConfigError):
    pass


@dataclass(frozen=True)
class GbrainConfig:
    source: str  # "env" | "ui"
    url: str
    api_key: str
    tool_prefix: str
    write_namespace: str
    timeout_seconds: float


# ── validation ───────────────────────────────────────────────────────────────


def check_gbrain_url(url: str | None, allowed_internal: list[str]) -> str:
    """A UI-entered gbrain URL, or :class:`GbrainConfigError`."""
    from app.infrastructure.net.egress import EgressBlockedError, _check_host_name, host_matches

    raw = (url or "").strip()
    if not raw:
        raise GbrainConfigError("a gbrain URL is required")
    try:
        u = httpx.URL(raw)
    except Exception as exc:  # noqa: BLE001
        raise GbrainConfigError("the gbrain URL is not a valid URL") from exc
    if u.scheme not in ("http", "https") or not u.host:
        raise GbrainConfigError("the gbrain URL must be an http(s) URL with a host")
    if u.userinfo or u.query or u.fragment:
        raise GbrainConfigError(
            "the gbrain URL must not carry credentials, a query or a fragment (put the key in the API key field)"
        )
    try:
        _check_host_name(u.host)
    except EgressBlockedError as exc:
        raise GbrainConfigError(str(exc)) from exc
    if u.scheme == "http" and not host_matches(u.host, allowed_internal):
        raise GbrainConfigError(
            f"http is allowed only for hosts in EGRESS_ALLOWED_INTERNAL_HOSTS ({u.host} is not); use https"
        )
    return str(u)


def check_tool_prefix(value: Any) -> str:
    prefix = str(value or "").strip()
    if not _TOOL_PREFIX.match(prefix):
        raise GbrainConfigError("tool prefix: up to 32 letters, digits, '_', '.' or '-'")
    return prefix


def check_namespace(value: Any) -> str:
    ns = str(value or "").strip().strip("/") or DEFAULT_NAMESPACE
    if not _NAMESPACE.match(ns):
        raise GbrainConfigError("write namespace: one to four path segments of letters, digits, '_' or '-'")
    return ns


def check_timeout(value: Any) -> float:
    try:
        timeout = float(value)
    except (TypeError, ValueError) as exc:
        raise GbrainConfigError("timeout: a number of seconds") from exc
    if not 1 <= timeout <= 120:
        raise GbrainConfigError("timeout: between 1 and 120 seconds")
    return timeout


# ── integration ──────────────────────────────────────────────────────────────


class GbrainIntegration:
    def __init__(
        self,
        settings: Any,
        store: IntegrationSettingsStore | None,
        *,
        encrypt: Encryptor | None = None,
        decrypt: Encryptor | None = None,
        read_ref: RefReader | None = None,
        client_factory: Callable[[GbrainConfig], Any] | None = None,
    ) -> None:
        self._settings = settings
        self._store = store
        self._codec = SecretCodec(
            "gbrain", settings, kms_setting=None,
            encrypt=encrypt, decrypt=decrypt, read_ref=read_ref,
        )
        self._client_factory = client_factory
        self._config_cache: tuple[float, GbrainConfig | None] | None = None
        self._client: tuple[GbrainConfig, Any] | None = None
        self._lock = asyncio.Lock()

    def kms_key(self) -> str:
        return self._codec.kms_key()

    def _allowed_internal(self) -> list[str]:
        return list(getattr(self._settings, "egress_allowed_internal_hosts", None) or [])

    def invalidate(self) -> None:
        self._config_cache = None
        self._client = None

    def env_configured(self) -> bool:
        return bool(self._settings.gbrain_configured())

    # ── effective configuration ───────────────────────────────────────────

    async def config(self) -> GbrainConfig | None:
        """The effective configuration, ``None`` when shared memory is off.

        Raises :class:`IntegrationSecretError` when a stored override cannot
        be resolved; it never falls back to the deployment's settings then.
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

    async def _resolve(self) -> GbrainConfig | None:
        doc = await self._store.load() if self._store is not None else None
        if doc and doc.get("url"):
            # Re-checked on every load: a URL the operator no longer allows
            # (allowlist shrunk, record edited in the database) is refused.
            try:
                url = check_gbrain_url(doc["url"], self._allowed_internal())
            except GbrainConfigError as exc:
                raise IntegrationSecretError(f"gbrain: stored URL refused ({exc})") from exc
            api_key = await self._codec.reveal("api_key", doc.get("api_key"), url)
            return GbrainConfig(
                source="ui", url=url, api_key=api_key,
                tool_prefix=str(doc.get("tool_prefix") or ""),
                write_namespace=str(doc.get("write_namespace") or DEFAULT_NAMESPACE),
                timeout_seconds=float(doc.get("timeout_seconds") or 15.0),
            )
        s = self._settings
        if s.gbrain_configured():
            return GbrainConfig(
                source="env",
                url=(s.gbrain_url or "").strip(),
                api_key=(s.gbrain_api_key or "").strip(),
                tool_prefix=s.gbrain_tool_prefix or "",
                write_namespace=(s.gbrain_write_namespace or DEFAULT_NAMESPACE).strip("/") or DEFAULT_NAMESPACE,
                timeout_seconds=float(s.gbrain_timeout_seconds),
            )
        return None

    async def safe_config(self) -> GbrainConfig | None:
        """:meth:`config`, or ``None`` (logged) when the override is unusable."""
        try:
            return await self.config()
        except Exception as exc:  # noqa: BLE001
            logger.warning("gbrain configuration unusable: %s", exc)
            return None

    async def configured(self) -> bool:
        return await self.safe_config() is not None

    async def write_namespace(self) -> str:
        cfg = await self.safe_config()
        return cfg.write_namespace if cfg else DEFAULT_NAMESPACE

    async def client(self) -> Any:
        """The client for the effective configuration, or ``None``. Rebuilt
        when the configuration changes; reused (with its status cache) otherwise."""
        cfg = await self.safe_config()
        if cfg is None:
            return None
        current = self._client
        if current is not None and current[0] == cfg:
            return current[1]
        client = self._build_client(cfg)
        self._client = (cfg, client)
        return client

    def _build_client(self, cfg: GbrainConfig) -> Any:
        if self._client_factory is not None:
            return self._client_factory(cfg)
        transport = None
        if cfg.source == "ui":
            from app.infrastructure.net.egress import GuardedTransport

            transport = GuardedTransport(self._allowed_internal())
        return GbrainClient(
            cfg.url, cfg.api_key or None, tool_prefix=cfg.tool_prefix,
            timeout_seconds=cfg.timeout_seconds, transport=transport,
        )

    async def status(self) -> dict[str, Any]:
        """``{status, detail}`` like ``/health/brain``. Never raises."""
        try:
            cfg = await self.config()
        except Exception as exc:  # noqa: BLE001
            return {"status": "unavailable", "detail": str(exc)[:200] if isinstance(exc, IntegrationSecretError) else type(exc).__name__}
        if cfg is None:
            return {"status": "not_configured", "detail": None}
        try:
            client = await self.client()
            result = await client.status()
            return result.as_dict() if isinstance(result, BrainStatus) else dict(result)
        except Exception as exc:  # noqa: BLE001
            logger.warning("gbrain status failed: %s", type(exc).__name__)
            return {"status": "unavailable", "detail": type(exc).__name__}

    # ── settings API ──────────────────────────────────────────────────────

    async def describe(self) -> dict[str, Any]:
        """The effective settings as the UI shows them. Never the API key."""
        s = self._settings
        env = self.env_configured()
        doc = await self._store.load() if self._store is not None else None
        if doc:
            source = "ui"
            view = {
                "url": doc.get("url") or "",
                "tool_prefix": doc.get("tool_prefix") or "",
                "write_namespace": doc.get("write_namespace") or DEFAULT_NAMESPACE,
                "timeout_seconds": float(doc.get("timeout_seconds") or 15.0),
                "api_key": secret_kind(doc.get("api_key")),
            }
        elif env:
            source = "env"
            view = {
                "url": (s.gbrain_url or "").strip(),
                "tool_prefix": s.gbrain_tool_prefix or "",
                "write_namespace": s.gbrain_write_namespace or DEFAULT_NAMESPACE,
                "timeout_seconds": float(s.gbrain_timeout_seconds),
                "api_key": "deployment" if (s.gbrain_api_key or "").strip() else None,
            }
        else:
            source = None
            view = {
                "url": "", "tool_prefix": "", "write_namespace": DEFAULT_NAMESPACE,
                "timeout_seconds": 15.0, "api_key": None,
            }
        return {
            "configured": source is not None,
            "source": source,
            "env_configured": env,
            "editable": self._store is not None,
            **view,
            "api_key_ref": secret_ref_of(doc, "api_key"),
            "kms_available": bool(self.kms_key()),
            "allowed_internal_hosts": self._allowed_internal(),
            # Deployment-only, shown for context.
            "write_prefixes_allowed": list(s.gbrain_write_prefixes_allowed or []),
            "grant_signing_key_set": bool(s.resolved_brain_grant_signing_key()),
            "updated_by": (doc or {}).get("updated_by"),
            "updated_at": _iso((doc or {}).get("updated_at")),
            **(await self.status()),
        }

    async def save(self, update: dict[str, Any], *, actor: str | None) -> None:
        """Store (or change) the UI override; takes effect immediately.

        *update*: ``url``, ``tool_prefix``, ``write_namespace``,
        ``timeout_seconds`` and ``api_key`` (``{"value"}`` or
        ``{"secret_ref"}``; left out keeps the stored one, ``{}`` clears it).
        A first override of a deployment configuration starts from the
        deployment's non-secret values, but its API key has to be entered
        again (or cleared explicitly with ``{}``).
        """
        if self._store is None:
            raise GbrainConfigError("no settings store on this carrier", 503)
        s = self._settings
        env = self.env_configured()
        current = await self._store.load() or {}
        if current:
            base = current
        elif env:
            base = {
                "url": s.gbrain_url, "tool_prefix": s.gbrain_tool_prefix,
                "write_namespace": s.gbrain_write_namespace, "timeout_seconds": s.gbrain_timeout_seconds,
            }
        else:
            base = {}

        def pick(field: str, default: Any = None) -> Any:
            value = update.get(field)
            return value if value is not None else base.get(field, default)

        url = check_gbrain_url(pick("url"), self._allowed_internal())
        doc: dict[str, Any] = {
            "url": url,
            "tool_prefix": check_tool_prefix(pick("tool_prefix", "")),
            "write_namespace": check_namespace(pick("write_namespace", DEFAULT_NAMESPACE)),
            "timeout_seconds": check_timeout(pick("timeout_seconds", 15.0)),
        }
        host_changed = bool(current) and host_of(url) != host_of(current.get("url"))
        doc.update(keep_or_replace_secrets(
            fields=SECRET_FIELDS, update=update, current=current, host_changed=host_changed,
            env_secret_set=lambda f: env and bool((s.gbrain_api_key or "").strip()),
        ))
        change = update.get("api_key")
        if change is not None:
            protected = await self._codec.protect("api_key", change, url)
            if protected:
                doc["api_key"] = protected
            else:
                doc.pop("api_key", None)
        elif (doc.get("api_key") or {}).get("secret_ref"):
            check_ref_binding(doc["api_key"]["secret_ref"], url, s)
        doc["updated_by"] = actor
        doc["updated_at"] = dt.datetime.now(dt.timezone.utc)
        await self._store.save(doc)
        self.invalidate()
        logger.info("gbrain settings override stored by %s (host=%s)", actor or "?", host_of(url))

    async def delete(self) -> None:
        """Remove the UI override: the deployment's settings (if any) apply again."""
        if self._store is not None:
            await self._store.delete()
        self.invalidate()


# Process-wide handle for code without container access (agent step execution).
_CURRENT: GbrainIntegration | None = None


def set_current(integration: GbrainIntegration | None) -> None:
    global _CURRENT
    _CURRENT = integration


def get_current() -> GbrainIntegration | None:
    return _CURRENT


async def resolve_brain_client(container: Any) -> Any:
    """The gbrain client of *container*: from its integration when it has one,
    else its static ``brain_client`` (tests, embedders)."""
    integ = getattr(container, "brain", None)
    if isinstance(integ, GbrainIntegration):
        return await integ.client()
    return getattr(container, "brain_client", None)


def _iso(value: Any) -> str | None:
    if isinstance(value, dt.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=dt.timezone.utc)
        return value.isoformat()
    return value
