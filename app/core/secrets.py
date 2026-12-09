"""Just-in-time secrets: read from Secret Manager at time of use, never from env.

``SECRETS_SOURCE=env`` (the default) keeps the historical behaviour: a secret
is whatever the process environment (or ``.env``) holds under its name.

``SECRETS_SOURCE=gsm`` switches every name listed in ``SECRET_REFS`` to Secret
Manager. ``SECRET_REFS`` is plain, non-secret config mapping the name the code
asks for to a secret reference::

    {"SLACK_BOT_TOKEN": "my-slack-bot-token",
     "SERVICE_AUTH_PRIVATE_KEY": "my-service-key#key",
     "MONGODB_URI": "projects/p/secrets/mongo-uri/versions/3"}

A reference is ``<secret>[#<json property>][@<version>]`` (secret resolved in
``SECRETS_GSM_PROJECT``, version ``latest`` by default) or a full
``projects/*/secrets/*/versions/*`` resource name (optionally with
``#property``). The pod's own Workload Identity reads it, so the GSA needs
``roles/secretmanager.secretAccessor`` on exactly those secrets and nothing
else.

Values live only in this process's memory: a small cache with a TTL
(``SECRETS_CACHE_TTL_SECONDS``, default 5 minutes) so a rotated secret is
picked up without a restart. They are never written to ``os.environ``, to
Mongo or to a log line; each fetched value is registered with the secret
masker (when present) so it is masked in outputs exactly like an env secret.

A name that is not listed in ``SECRET_REFS`` still falls back to the
environment, so non-secret config read through the same paths
(``from_config: JIRA_URL``) keeps working.
"""
from __future__ import annotations

import asyncio
import json
import logging
import os
import threading
import time
from collections.abc import Callable, Iterable
from typing import Any

logger = logging.getLogger(__name__)

DEFAULT_TTL_SECONDS = 300.0


class SecretUnavailable(RuntimeError):
    """A managed secret could not be read (and no earlier value is cached)."""


def parse_ref(ref: str, project: str | None) -> tuple[str, str | None]:
    """``(version resource name, json property or None)`` for *ref*."""
    ref = ref.strip()
    version = "latest"
    if not ref.startswith("projects/") and "@" in ref:
        ref, version = ref.rsplit("@", 1)
        version = version.strip() or "latest"
    prop: str | None = None
    if "#" in ref:
        ref, prop = ref.split("#", 1)
        prop = prop.strip() or None
    if ref.startswith("projects/"):
        name = ref if "/versions/" in ref else f"{ref}/versions/latest"
        return name, prop
    if not project:
        raise ValueError(
            f"secret reference '{ref}' needs SECRETS_GSM_PROJECT (or GOOGLE_CLOUD_PROJECT)"
        )
    return f"projects/{project}/secrets/{ref.strip()}/versions/{version}", prop


def _register_with_masker(value: str) -> None:
    """Hand a fetched value to the output/log masker, when that module exists."""
    try:
        from app.infrastructure.net.secret_mask import get_secret_masker  # type: ignore
    except ImportError:
        return
    try:
        get_secret_masker().add(value)
    except Exception:  # noqa: BLE001 - masking must never break secret reads
        logger.debug("secret masker refused a value", exc_info=True)


class SecretProvider:
    """Resolves secret names to values: env, or Secret Manager on demand."""

    def __init__(
        self,
        source: str = "env",
        refs: dict[str, str] | None = None,
        project: str | None = None,
        ttl_seconds: float = DEFAULT_TTL_SECONDS,
        fetcher: Callable[[str], str] | None = None,
        environ: Any = None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.source = (source or "env").strip().lower()
        if self.source not in ("env", "gsm"):
            raise ValueError("SECRETS_SOURCE must be 'env' or 'gsm'")
        self.refs = dict(refs or {})
        self.project = project
        self.ttl = float(ttl_seconds)
        self._fetcher = fetcher
        self._environ = environ if environ is not None else os.environ
        self._clock = clock
        self._cache: dict[str, tuple[str, float]] = {}
        self._lock = threading.Lock()
        self._listeners: list[Callable[[str], None]] = [_register_with_masker]

    # ── what is managed ───────────────────────────────────────────────────

    def is_managed(self, name: str) -> bool:
        return self.source == "gsm" and name in self.refs

    def managed_names(self) -> list[str]:
        return sorted(self.refs) if self.source == "gsm" else []

    def add_listener(self, fn: Callable[[str], None]) -> None:
        self._listeners.append(fn)

    # ── reads ─────────────────────────────────────────────────────────────

    def _fetch(self, name: str) -> str:
        version, prop = parse_ref(self.refs[name], self.project)
        if self._fetcher is not None:
            raw = self._fetcher(version)
        else:
            from app.infrastructure.gcp.rest import get_gcp_client

            raw = get_gcp_client().access_secret(version)
        if prop is not None:
            try:
                raw = json.loads(raw)[prop]
            except Exception:  # noqa: BLE001 - never echo the payload
                raise SecretUnavailable(
                    f"secret for {name} has no JSON property '{prop}'"
                ) from None
            if not isinstance(raw, str):
                raw = json.dumps(raw)
        return raw.strip()

    def get(self, name: str, *, required: bool = False) -> str | None:
        """The value of *name*, or ``None`` when it is not set anywhere.

        A managed name is served from the cache while fresh and re-read from
        Secret Manager once stale. If the re-read fails, the stale value is
        kept (an outage of Secret Manager must not take the backend down
        mid-run); with nothing cached the read fails: ``None``, or
        :class:`SecretUnavailable` when *required*.
        """
        if not self.is_managed(name):
            value = self._environ.get(name)
            if required and not value:
                raise SecretUnavailable(f"{name} is not set")
            return value
        now = self._clock()
        with self._lock:
            cached = self._cache.get(name)
        if cached is not None and cached[1] > now:
            return cached[0]
        try:
            value = self._fetch(name)
        except Exception as exc:  # noqa: BLE001
            if cached is not None:
                logger.warning("secret %s: refresh failed (%s); keeping the cached value", name, exc)
                return cached[0]
            logger.error("secret %s: cannot be read from Secret Manager (%s)", name, exc)
            if required:
                raise SecretUnavailable(f"{name} cannot be read from Secret Manager") from None
            return None
        with self._lock:
            self._cache[name] = (value, now + self.ttl)
        for listener in self._listeners:
            listener(value)
        return value

    async def aget(self, name: str, *, required: bool = False) -> str | None:
        """:meth:`get` without blocking the event loop on a cache miss."""
        if not self.is_managed(name):
            return self.get(name, required=required)
        with self._lock:
            cached = self._cache.get(name)
        if cached is not None and cached[1] > self._clock():
            return cached[0]
        return await asyncio.to_thread(self.get, name, required=required)

    def prefetch(self, names: Iterable[str] | None = None) -> dict[str, bool]:
        """Warm the cache; returns ``{name: readable}`` (names only, never values)."""
        result: dict[str, bool] = {}
        for name in names if names is not None else self.managed_names():
            result[name] = bool(self.get(name))
        return result

    def invalidate(self, name: str | None = None) -> None:
        with self._lock:
            if name is None:
                self._cache.clear()
            else:
                self._cache.pop(name, None)


def build_secret_provider(settings: Any) -> SecretProvider:
    """The provider a :class:`~app.core.config.Settings` describes."""
    getter = object.__getattribute__
    project = (
        getter(settings, "secrets_gsm_project")
        or os.environ.get("GOOGLE_CLOUD_PROJECT")
        or None
    )
    return SecretProvider(
        source=getter(settings, "secrets_source"),
        refs=getter(settings, "secret_refs"),
        project=project,
        ttl_seconds=getter(settings, "secrets_cache_ttl_seconds"),
    )
