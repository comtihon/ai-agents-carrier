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

Team brains. A team may have a gbrain of its own (typically one gbrain source
per team, through a token whose write source is that team's). The same
precedence applies per team: the team's UI override, else its entry in
``GBRAIN_TEAMS`` (keyed by team id or exact team name), else nothing, in which
case the team uses the brain above. :meth:`GbrainIntegration.resolve` picks the
brain a workflow's agents talk to; the per-run grant carries the workflow's
team so ``/mcp/brain`` calls the same one.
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
SECRET_FIELDS = ("api_key", "wake_secret")
AUTH_TYPES = ("api_key", "client_credentials")
TOKEN_AUTH_METHODS = ("client_secret_basic", "client_secret_post")
DEFAULT_NAMESPACE = "carrier"
_TOOL_PREFIX = re.compile(r"^[A-Za-z0-9_.-]{0,32}$")
_NAMESPACE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}(/[A-Za-z0-9][A-Za-z0-9_-]{0,63}){0,3}$")


def _close_later(client: Any, grace_s: float) -> None:
    """Close a replaced client's pooled connections once calls still running
    on it (at most its timeout) are done."""
    close = getattr(client, "aclose", None)
    if close is None:
        return

    async def _later() -> None:
        await asyncio.sleep(grace_s + 5)
        try:
            await close()
        except Exception as exc:  # noqa: BLE001 - best effort cleanup
            logger.debug("closing replaced gbrain client failed: %s", exc)

    try:
        task = asyncio.get_running_loop().create_task(_later())
    except RuntimeError:
        return
    _CLOSING.add(task)
    task.add_done_callback(_CLOSING.discard)


_CLOSING: set[asyncio.Task[None]] = set()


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
    # "api_key" (static bearer) or "client_credentials" (OAuth, carrier as
    # gbrain's executor: see app.infrastructure.brain.oauth).
    auth_type: str = "api_key"
    token_url: str = ""
    client_id: str = ""
    client_secret: str = ""
    token_scope: str = ""
    token_auth_method: str = "client_secret_basic"
    # Shared secret gbrain signs its wake pushes with; "" = wake refused.
    wake_secret: str = ""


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


def check_auth(raw: Any, allowed_internal: list[str], *, trusted: bool = False) -> dict[str, str]:
    """The non-secret part of a brain's ``auth`` block, validated.

    ``{type: "api_key"}`` (the default) or ``{type: "client_credentials",
    token_url, client_id, scope?, auth_method?}``. A UI-entered token URL
    obeys the same egress rules as the gbrain URL; a deployment's
    (*trusted*) is taken as given.
    """
    if raw is None:
        return {"type": "api_key"}
    if not isinstance(raw, dict):
        raise GbrainConfigError("auth: an object with a type")
    kind = str(raw.get("type") or "api_key").strip()
    if kind not in AUTH_TYPES:
        raise GbrainConfigError(f"auth type: one of {', '.join(AUTH_TYPES)}")
    if kind == "api_key":
        return {"type": "api_key"}
    client_id = str(raw.get("client_id") or "").strip()
    if not client_id or len(client_id) > 256:
        raise GbrainConfigError("auth: client_credentials needs a client_id")
    token_url = str(raw.get("token_url") or "").strip()
    if trusted:
        if not token_url.startswith(("https://", "http://")):
            raise GbrainConfigError("auth: client_credentials needs an http(s) token_url")
    else:
        try:
            token_url = check_gbrain_url(token_url, allowed_internal)
        except GbrainConfigError as exc:
            raise GbrainConfigError(f"auth token_url: {exc}") from exc
    method = str(raw.get("auth_method") or "client_secret_basic").strip()
    if method not in TOKEN_AUTH_METHODS:
        raise GbrainConfigError(f"auth method: one of {', '.join(TOKEN_AUTH_METHODS)}")
    scope = " ".join(str(raw.get("scope") or "").split())
    if len(scope) > 512:
        raise GbrainConfigError("auth scope: at most 512 characters")
    return {"type": kind, "token_url": token_url, "client_id": client_id, "scope": scope, "auth_method": method}


def _auth_fields(auth: dict[str, str]) -> dict[str, str]:
    """:class:`GbrainConfig` keyword arguments of a validated auth block."""
    if auth.get("type") != "client_credentials":
        return {"auth_type": "api_key"}
    return {
        "auth_type": "client_credentials",
        "token_url": auth["token_url"],
        "client_id": auth["client_id"],
        "token_scope": auth.get("scope", ""),
        "token_auth_method": auth.get("auth_method", "client_secret_basic"),
    }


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
        team_stores: TeamBrainStores | None = None,
        team_directory: Any = None,
        team_id: str | None = None,
        team_name: str | None = None,
    ) -> None:
        self._settings = settings
        self._store = store
        # A team's ciphertext is bound to the team (AAD), so a stored key cannot
        # be replayed under another team's settings.
        self._codec = SecretCodec(
            f"gbrain:team:{team_id}" if team_id else "gbrain", settings, kms_setting=None,
            encrypt=encrypt, decrypt=decrypt, read_ref=read_ref,
        )
        self._crypto = (encrypt, decrypt, read_ref)
        self._client_factory = client_factory
        self._config_cache: tuple[float, GbrainConfig | None] | None = None
        self._client: tuple[GbrainConfig, Any] | None = None
        self._lock = asyncio.Lock()
        # Team brains (only on the root integration).
        self.team_id = team_id
        self.team_name = team_name
        self._team_stores = team_stores
        self._team_directory = team_directory
        self._teams: dict[str, GbrainIntegration] = {}

    def kms_key(self) -> str:
        return self._codec.kms_key()

    def _allowed_internal(self) -> list[str]:
        return list(getattr(self._settings, "egress_allowed_internal_hosts", None) or [])

    def invalidate(self) -> None:
        self._config_cache = None
        self._client = None

    def _env_entry(self) -> dict[str, Any] | None:
        """The deployment's configuration of this brain, ``None`` without one:
        ``GBRAIN_*`` for the global brain, the ``GBRAIN_TEAMS`` entry for a team."""
        s = self._settings
        if self.team_id is not None:
            return team_env_entry(s, self.team_id, self.team_name)
        if not s.gbrain_configured():
            return None
        entry: dict[str, Any] = {
            "url": (s.gbrain_url or "").strip(),
            "api_key": (s.gbrain_api_key or "").strip(),
            "tool_prefix": s.gbrain_tool_prefix or "",
            "write_namespace": (s.gbrain_write_namespace or DEFAULT_NAMESPACE).strip("/") or DEFAULT_NAMESPACE,
            "timeout_seconds": float(s.gbrain_timeout_seconds),
            "wake_secret": (getattr(s, "gbrain_wake_secret", None) or "").strip(),
        }
        token_url = (getattr(s, "gbrain_token_url", None) or "").strip()
        client_id = (getattr(s, "gbrain_client_id", None) or "").strip()
        if token_url and client_id:
            entry.update(_auth_fields(check_auth({
                "type": "client_credentials", "token_url": token_url, "client_id": client_id,
                "scope": getattr(s, "gbrain_token_scope", "") or "",
                "auth_method": getattr(s, "gbrain_token_auth_method", None) or "client_secret_basic",
            }, [], trusted=True)))
            entry["client_secret"] = (getattr(s, "gbrain_client_secret", None) or "").strip()
        return entry

    def env_configured(self) -> bool:
        return self._env_entry() is not None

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
            try:
                auth = check_auth(doc.get("auth"), self._allowed_internal())
            except GbrainConfigError as exc:
                raise IntegrationSecretError(f"gbrain: stored auth refused ({exc})") from exc
            extra: dict[str, Any] = _auth_fields(auth)
            if auth["type"] == "client_credentials":
                # Bound to the token endpoint: that is where it is sent.
                extra["client_secret"] = await self._codec.reveal(
                    "client_secret", doc.get("client_secret"), auth["token_url"],
                )
            return GbrainConfig(
                source="ui", url=url, api_key=api_key,
                tool_prefix=str(doc.get("tool_prefix") or ""),
                write_namespace=str(doc.get("write_namespace") or DEFAULT_NAMESPACE),
                timeout_seconds=float(doc.get("timeout_seconds") or 15.0),
                wake_secret=await self._codec.reveal("wake_secret", doc.get("wake_secret"), url),
                **extra,
            )
        entry = self._env_entry()
        if entry is not None:
            return GbrainConfig(source="env", **entry)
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

    async def wake_secret(self) -> str:
        """The shared secret of this brain's wake push, ``""`` when unset."""
        cfg = await self.safe_config()
        return cfg.wake_secret if cfg else ""

    @property
    def brain_id(self) -> str:
        """``"global"`` or the team id: how gbrain_events and wake name a brain."""
        return self.team_id or "global"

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
        if current is not None:
            _close_later(current[1], cfg.timeout_seconds)
        return client

    def _build_client(self, cfg: GbrainConfig) -> Any:
        if self._client_factory is not None:
            return self._client_factory(cfg)
        transport = None
        token_transport = None
        if cfg.source == "ui":
            from app.infrastructure.net.egress import GuardedTransport

            from app.infrastructure.brain.gbrain_client import pool_limits

            transport = GuardedTransport(self._allowed_internal(), limits=pool_limits())
            token_transport = GuardedTransport(self._allowed_internal())
        token_source = None
        if cfg.auth_type == "client_credentials":
            from app.infrastructure.brain.oauth import ClientCredentialsTokenSource

            token_source = ClientCredentialsTokenSource(
                cfg.token_url, cfg.client_id, cfg.client_secret, scope=cfg.token_scope,
                auth_method=cfg.token_auth_method, timeout_seconds=cfg.timeout_seconds,
                transport=token_transport,
            )
        return GbrainClient(
            cfg.url, None if token_source else (cfg.api_key or None), tool_prefix=cfg.tool_prefix,
            timeout_seconds=cfg.timeout_seconds, transport=transport, token_source=token_source,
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
        entry = self._env_entry()
        env = entry is not None
        doc = await self._store.load() if self._store is not None else None
        if doc:
            source = "ui"
            auth_doc = doc.get("auth") if isinstance(doc.get("auth"), dict) else {"type": "api_key"}
            view = {
                "url": doc.get("url") or "",
                "tool_prefix": doc.get("tool_prefix") or "",
                "write_namespace": doc.get("write_namespace") or DEFAULT_NAMESPACE,
                "timeout_seconds": float(doc.get("timeout_seconds") or 15.0),
                "api_key": secret_kind(doc.get("api_key")),
                "auth": _auth_view(auth_doc, secret_kind(doc.get("client_secret"))),
                "wake_secret": secret_kind(doc.get("wake_secret")),
            }
        elif entry is not None:
            source = "env"
            view = {
                "url": entry["url"],
                "tool_prefix": entry["tool_prefix"],
                "write_namespace": entry["write_namespace"],
                "timeout_seconds": entry["timeout_seconds"],
                "api_key": "deployment" if entry["api_key"] else None,
                "auth": _auth_view(
                    {
                        "type": entry.get("auth_type", "api_key"), "token_url": entry.get("token_url", ""),
                        "client_id": entry.get("client_id", ""), "scope": entry.get("token_scope", ""),
                        "auth_method": entry.get("token_auth_method", "client_secret_basic"),
                    },
                    "deployment" if entry.get("client_secret") else None,
                ),
                "wake_secret": "deployment" if entry.get("wake_secret") else None,
            }
        else:
            source = None
            view = {
                "url": "", "tool_prefix": "", "write_namespace": DEFAULT_NAMESPACE,
                "timeout_seconds": 15.0, "api_key": None,
                "auth": _auth_view({"type": "api_key"}, None), "wake_secret": None,
            }
        return {
            "configured": source is not None,
            "source": source,
            "env_configured": env,
            "editable": self._store is not None,
            **view,
            "api_key_ref": secret_ref_of(doc, "api_key"),
            "client_secret_ref": secret_ref_of(doc, "client_secret"),
            "wake_secret_ref": secret_ref_of(doc, "wake_secret"),
            "brain_id": self.brain_id,
            "kms_available": bool(self.kms_key()),
            "allowed_internal_hosts": self._allowed_internal(),
            # Deployment-only, shown for context.
            "write_prefixes_allowed": list(s.gbrain_write_prefixes_allowed or []),
            "grant_signing_key_set": bool(s.resolved_brain_grant_signing_key()),
            "updated_by": (doc or {}).get("updated_by"),
            "updated_at": _iso((doc or {}).get("updated_at")),
            **self._team_view(source),
            **(await self.status()),
        }

    def _team_view(self, source: str | None) -> dict[str, Any]:
        if self.team_id is None:
            return {}
        return {"team_id": self.team_id, "team_name": self.team_name, "inherits_global": source is None}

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
        entry = self._env_entry()
        env = entry is not None
        current = await self._store.load() or {}
        if current:
            base = current
        elif entry is not None:
            base = {k: v for k, v in entry.items() if k != "api_key"}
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
            env_secret_set=lambda f: env and bool((entry or {}).get(f)),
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
        await self._save_auth(doc, update, current, entry)
        doc["updated_by"] = actor
        doc["updated_at"] = dt.datetime.now(dt.timezone.utc)
        await self._store.save(doc)
        self.invalidate()
        logger.info(
            "gbrain settings override stored by %s (host=%s%s)", actor or "?", host_of(url),
            f", team={self.team_id}" if self.team_id else "",
        )

    async def _save_auth(
        self, doc: dict[str, Any], update: dict[str, Any], current: dict[str, Any], entry: dict[str, Any] | None,
    ) -> None:
        """Put the validated ``auth`` block and its client secret into *doc*.

        ``update["auth"]``: ``{type, token_url, client_id, scope?, auth_method?,
        client_secret?: {value}|{secret_ref}}``; left out keeps the stored
        block. The client secret is bound to the token endpoint's host: a
        stored ciphertext does not survive a host change, and a first
        override of a deployment's client_credentials needs it entered again.
        """
        raw = update.get("auth")
        if raw is None:
            stored = current.get("auth")
            if stored is None and entry is not None and entry.get("auth_type") == "client_credentials" and not current:
                raise GbrainConfigError(
                    "overriding the deployment configuration: enter the auth block too "
                    "(its client secret is never copied into the stored settings)"
                )
            auth = check_auth(stored, self._allowed_internal())
            if auth["type"] == "client_credentials":
                doc["auth"] = auth
                doc["client_secret"] = current.get("client_secret") or {}
            else:
                doc["auth"] = {"type": "api_key"}
            return
        raw = dict(raw)
        change = raw.pop("client_secret", None)
        auth = check_auth(raw, self._allowed_internal())
        doc["auth"] = auth
        if auth["type"] != "client_credentials":
            doc.pop("client_secret", None)
            return
        stored_auth = current.get("auth") if isinstance(current.get("auth"), dict) else {}
        if change is not None:
            protected = await self._codec.protect("client_secret", change, auth["token_url"])
            if not protected:
                raise GbrainConfigError("auth: client_credentials needs a client_secret")
            doc["client_secret"] = protected
            return
        kept = current.get("client_secret") or {}
        if not kept:
            raise GbrainConfigError("auth: client_credentials needs a client_secret")
        if kept.get("secret_enc") and host_of(auth["token_url"]) != host_of(stored_auth.get("token_url")):
            raise GbrainConfigError(
                "the token endpoint's host changed: re-enter the client secret "
                "(its stored ciphertext is bound to the old host)"
            )
        if kept.get("secret_ref"):
            check_ref_binding(kept["secret_ref"], auth["token_url"], self._settings)
        doc["client_secret"] = kept

    async def delete(self) -> None:
        """Remove the UI override: the deployment's settings (if any) apply again."""
        if self._store is not None:
            await self._store.delete()
        self.invalidate()

    # ── team brains (root integration only) ───────────────────────────────

    async def is_set(self) -> bool:
        """Whether this brain is configured at all (UI override or deployment),
        whether or not that configuration is usable."""
        if self._env_entry() is not None:
            return True
        doc = await self._store.load() if self._store is not None else None
        return bool(doc and doc.get("url"))

    async def _team_record_name(self, team_id: str) -> str | None:
        directory = self._team_directory
        if directory is None:
            return None
        try:
            team = await directory.get_team(team_id)
        except Exception as exc:  # noqa: BLE001
            logger.warning("gbrain: team %s lookup failed: %s", team_id, type(exc).__name__)
            return None
        return getattr(team, "name", None) if team is not None else None

    def for_team(self, team_id: str, team_name: str | None = None) -> "GbrainIntegration":
        """The brain settings of *team_id* (configured or not). Cached, so its
        client (and status cache) is reused; rebuilt when the team is renamed,
        which can change the ``GBRAIN_TEAMS`` entry it matches."""
        if self.team_id is not None:
            raise RuntimeError("team brains hang off the global integration")
        child = self._teams.get(team_id)
        if child is None or child.team_name != team_name:
            encrypt, decrypt, read_ref = self._crypto
            store = self._team_stores.store(team_id) if self._team_stores is not None else None
            child = GbrainIntegration(
                self._settings, store, encrypt=encrypt, decrypt=decrypt, read_ref=read_ref,
                client_factory=self._client_factory, team_id=team_id, team_name=team_name,
            )
            self._teams[team_id] = child
        return child

    async def team(self, team_id: str) -> "GbrainIntegration":
        """:meth:`for_team` with the team's current name."""
        return self.for_team(team_id, await self._team_record_name(team_id))

    async def resolve(self, team_id: str | None) -> "GbrainIntegration":
        """The brain a workflow of *team_id* uses: the team's own when it has
        a usable one, else this (global) one."""
        if team_id and self.team_id is None:
            child = await self.team(team_id)
            if await child.safe_config() is not None:
                return child
        return self

    async def any_configured(self) -> bool:
        """Whether any brain at all is configured: the global one, a
        ``GBRAIN_TEAMS`` entry or a team's UI override."""
        if await self.configured():
            return True
        if team_env_entries(self._settings):
            return True
        if self._team_stores is not None:
            try:
                return bool(await self._team_stores.ids())
            except Exception as exc:  # noqa: BLE001
                logger.warning("gbrain: listing team brains failed: %s", type(exc).__name__)
        return False

    async def brains(self, *, team_ids: list[str] | None) -> list[dict[str, Any]]:
        """The configured brains to show: the global one and those of
        *team_ids* (``None``: every team). Each with its live status."""
        directory = self._team_directory
        teams: list[tuple[str, str | None]] = []
        if directory is not None:
            if team_ids is None:
                try:
                    teams = [(t.id, t.name) for t in await directory.list_teams()]
                except Exception as exc:  # noqa: BLE001
                    logger.warning("gbrain: listing teams failed: %s", type(exc).__name__)
            else:
                teams = [(tid, await self._team_record_name(tid)) for tid in team_ids if tid]
        candidates: list[GbrainIntegration] = [self] + [self.for_team(tid, name) for tid, name in teams]
        configured = [b for b in candidates if await b.is_set()]

        async def one(brain: GbrainIntegration) -> dict[str, Any]:
            cfg = await brain.safe_config()
            status = await brain.status()
            return {
                "id": brain.team_id or "global",
                "scope": "team" if brain.team_id else "global",
                "team_id": brain.team_id,
                "team_name": brain.team_name,
                "name": (brain.team_name or brain.team_id) if brain.team_id else "Default",
                "source": cfg.source if cfg else ("env" if brain.env_configured() else "ui"),
                "status": status.get("status", "unavailable"),
                "detail": status.get("detail"),
                "write_namespace": cfg.write_namespace if cfg else DEFAULT_NAMESPACE,
            }

        return list(await asyncio.gather(*(one(b) for b in configured)))


class TeamBrainStores:
    """Where team brains' UI overrides are kept: one settings document per team."""

    def store(self, team_id: str) -> IntegrationSettingsStore:  # pragma: no cover - interface
        raise NotImplementedError

    async def ids(self) -> set[str]:  # pragma: no cover - interface
        raise NotImplementedError


class InMemoryTeamBrainStores(TeamBrainStores):
    def __init__(self) -> None:
        from app.infrastructure.integration_settings import InMemoryIntegrationSettingsStore

        self._factory = InMemoryIntegrationSettingsStore
        self._stores: dict[str, Any] = {}

    def store(self, team_id: str) -> IntegrationSettingsStore:
        return self._stores.setdefault(team_id, self._factory())

    async def ids(self) -> set[str]:
        return {tid for tid, st in self._stores.items() if getattr(st, "doc", None)}


class MongoTeamBrainStores(TeamBrainStores):
    """Documents ``gbrain:team:<team_id>`` of the ``integrations`` collection."""

    PREFIX = "gbrain:team:"

    def __init__(self, uri: str, database: str) -> None:
        self._uri = uri
        self._database = database
        self._ids_cache: tuple[float, set[str]] | None = None

    def store(self, team_id: str) -> IntegrationSettingsStore:
        from app.infrastructure.integration_settings import MongoIntegrationSettingsStore

        self._ids_cache = None
        return _InvalidatingStore(
            MongoIntegrationSettingsStore(self._uri, self._database, self.PREFIX + team_id), self,
        )

    async def ids(self) -> set[str]:
        cached = self._ids_cache
        if cached is not None and time.monotonic() - cached[0] < CONFIG_CACHE_SECONDS:
            return cached[1]
        from motor.motor_asyncio import AsyncIOMotorClient

        col = AsyncIOMotorClient(self._uri)[self._database]["integrations"]
        found = {
            str(doc["_id"])[len(self.PREFIX):]
            async for doc in col.find({"_id": {"$regex": f"^{re.escape(self.PREFIX)}"}}, {"_id": 1})
        }
        self._ids_cache = (time.monotonic(), found)
        return found

    def forget_ids(self) -> None:
        self._ids_cache = None


class _InvalidatingStore(IntegrationSettingsStore):
    """A team's store that drops the stores' id cache on every change."""

    def __init__(self, inner: IntegrationSettingsStore, owner: MongoTeamBrainStores) -> None:
        self._inner = inner
        self._owner = owner

    async def load(self) -> dict[str, Any] | None:
        return await self._inner.load()

    async def save(self, doc: dict[str, Any]) -> None:
        await self._inner.save(doc)
        self._owner.forget_ids()

    async def delete(self) -> None:
        await self._inner.delete()
        self._owner.forget_ids()


# ── deployment configuration of team brains (GBRAIN_TEAMS) ───────────────────


def team_env_entries(settings: Any) -> dict[str, Any]:
    raw = getattr(settings, "gbrain_teams", None) or {}
    return raw if isinstance(raw, dict) else {}


def team_env_entry(settings: Any, team_id: str, team_name: str | None) -> dict[str, Any] | None:
    """The ``GBRAIN_TEAMS`` entry of a team, matched by id, else by exact name;
    normalized like the global ``GBRAIN_*`` settings. ``None`` without one,
    and (logged) when the entry is unusable."""
    entries = team_env_entries(settings)
    raw = entries.get(team_id)
    if raw is None and team_name:
        raw = entries.get(team_name)
    if raw is None:
        return None
    if not isinstance(raw, dict) or not str(raw.get("url") or "").strip():
        logger.warning("GBRAIN_TEAMS entry for team %s has no url — ignored", team_id)
        return None
    try:
        out: dict[str, Any] = {
            "url": str(raw["url"]).strip(),
            "api_key": str(raw.get("api_key") or "").strip(),
            "tool_prefix": check_tool_prefix(raw.get("tool_prefix", "")),
            "write_namespace": check_namespace(raw.get("write_namespace", DEFAULT_NAMESPACE)),
            "timeout_seconds": check_timeout(raw.get("timeout_seconds", 15.0)),
            "wake_secret": str(raw.get("wake_secret") or "").strip(),
        }
        auth = raw.get("auth")
        if isinstance(auth, dict) and auth.get("type") == "client_credentials":
            out.update(_auth_fields(check_auth(auth, [], trusted=True)))
            out["client_secret"] = str(auth.get("client_secret") or "").strip()
        return out
    except GbrainConfigError as exc:
        logger.warning("GBRAIN_TEAMS entry for team %s is invalid (%s) — ignored", team_id, exc)
        return None


# Process-wide handle for code without container access (agent step execution).
_CURRENT: GbrainIntegration | None = None


def set_current(integration: GbrainIntegration | None) -> None:
    global _CURRENT
    _CURRENT = integration


def get_current() -> GbrainIntegration | None:
    return _CURRENT


async def resolve_brain_client(container: Any, team_id: str | None = None) -> Any:
    """The gbrain client of *container* for a workflow of *team_id*: from its
    integration when it has one (the team's brain, else the global one), else
    its static ``brain_client`` (tests, embedders)."""
    integ = getattr(container, "brain", None)
    if isinstance(integ, GbrainIntegration):
        return await (await integ.resolve(team_id)).client()
    return getattr(container, "brain_client", None)


def _auth_view(auth: dict[str, Any], client_secret: str | None) -> dict[str, Any]:
    """The auth block as the UI shows it: never the client secret itself."""
    if auth.get("type") != "client_credentials":
        return {"type": "api_key"}
    return {
        "type": "client_credentials",
        "token_url": auth.get("token_url") or "",
        "client_id": auth.get("client_id") or "",
        "scope": auth.get("scope") or "",
        "auth_method": auth.get("auth_method") or "client_secret_basic",
        "client_secret": client_secret,
    }


def _iso(value: Any) -> str | None:
    if isinstance(value, dt.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=dt.timezone.utc)
        return value.isoformat()
    return value
