"""Data source credentials stored as references or ciphertext, resolved per request.

With ``DATASOURCE_SECRET_STORAGE=protected`` a stored data source definition
never holds a usable secret:

* ``{"type": "bearer", "from_config": "CRM_TOKEN"}`` — a backend config key
  (env, or Secret Manager through ``SECRET_REFS``);
* ``{"type": "bearer", "secret_ref": "crm-token"}`` — a Secret Manager
  reference read by the backend's own Workload Identity;
* ``{"type": "bearer", "secret_enc": "kms1:..."}`` — a hand-typed secret,
  encrypted with ``DATASOURCE_SECRET_KMS_KEY`` before it is stored.

The first two are host-bound by ``SECRET_HOST_BINDINGS`` (keyed by the config
key, or by the reference string), checked again on every request against the
URL the request goes to. The ciphertext is bound to ``bound_host`` through the
KMS additional authenticated data, so copying it into another definition with
another host yields nothing.

Why KMS encryption and not one Secret Manager secret per hand-typed
credential: creating secrets needs ``secretmanager.secrets.create`` on the
project (``roles/secretmanager.admin`` in practice), which would let the
backend create, and add versions to, any secret — far broader than one
``cryptoKeyEncrypterDecrypter`` grant on one key. A stolen database dump then
holds ciphertext only, and every decrypt is an auditable KMS call by the
backend's identity.
"""
from __future__ import annotations

import asyncio
import base64
import logging
from typing import Any

from app.core.config import Settings, get_settings
from app.core.secrets import SecretProvider

logger = logging.getLogger(__name__)

SECRET_FIELD: dict[str, str] = {
    "bearer": "token", "basic": "password", "header": "value", "query": "value",
}
REF_FIELDS = ("from_config", "secret_ref", "secret_enc")
ENC_PREFIX = "kms1:"


class DatasourceSecretError(ValueError):
    """A stored reference cannot be used (unknown, unbound or for another host)."""


def _get(auth: Any, field: str) -> Any:
    if isinstance(auth, dict):
        return auth.get(field)
    return getattr(auth, field, None)


def is_reference(auth: Any) -> bool:
    return any(_get(auth, f) for f in REF_FIELDS)


def _aad(bound_host: str | None) -> bytes:
    return f"carrier-ds:{(bound_host or '').lower()}".encode()


def check_binding(name: str, target_url: str | None, settings: Settings) -> None:
    """Refuse a config key / secret reference for a host it is not bound to."""
    from app.infrastructure.net.egress import host_matches
    from app.infrastructure.net.secret_binding import url_host

    hosts = (settings.secret_host_bindings or {}).get(name) or []
    if not hosts:
        raise DatasourceSecretError(
            f"'{name}' is not bound to any host; an operator must add it to "
            "SECRET_HOST_BINDINGS before a data source can use it"
        )
    host = url_host(target_url)
    if not host or not host_matches(host, hosts):
        raise DatasourceSecretError(
            f"'{name}' may only be sent to {', '.join(hosts)}, not to {host or 'an unknown host'}"
        )


# ── Secret Manager references ─────────────────────────────────────────────

_ref_provider: SecretProvider | None = None


def _refs(settings: Settings) -> SecretProvider:
    global _ref_provider
    if _ref_provider is None:
        import os

        _ref_provider = SecretProvider(
            source="gsm",
            refs={},
            project=settings.secrets_gsm_project or os.environ.get("GOOGLE_CLOUD_PROJECT"),
            ttl_seconds=settings.secrets_cache_ttl_seconds,
        )
    return _ref_provider


def _set_ref_provider(provider: SecretProvider | None) -> None:
    global _ref_provider
    _ref_provider = provider


async def _read_ref(ref: str, settings: Settings) -> str | None:
    provider = _refs(settings)
    provider.refs.setdefault(ref, ref)
    return await provider.aget(ref)


# ── KMS ───────────────────────────────────────────────────────────────────


def _kms_key(settings: Settings) -> str:
    key = (settings.datasource_secret_kms_key or "").strip()
    if not key:
        raise DatasourceSecretError(
            "DATASOURCE_SECRET_KMS_KEY is not set; a typed-in secret cannot be stored"
        )
    return key


async def encrypt_secret(value: str, bound_host: str | None, settings: Settings | None = None) -> str:
    from app.infrastructure.gcp.rest import get_gcp_client

    settings = settings or get_settings()
    ct = await asyncio.to_thread(
        get_gcp_client().encrypt, _kms_key(settings), value.encode("utf-8"), _aad(bound_host)
    )
    return ENC_PREFIX + base64.b64encode(ct).decode("ascii")


async def decrypt_secret(blob: str, bound_host: str | None, settings: Settings | None = None) -> str:
    from app.infrastructure.gcp.rest import get_gcp_client

    settings = settings or get_settings()
    if not blob.startswith(ENC_PREFIX):
        raise DatasourceSecretError("unknown encrypted secret format")
    ct = base64.b64decode(blob[len(ENC_PREFIX):])
    pt = await asyncio.to_thread(get_gcp_client().decrypt, _kms_key(settings), ct, _aad(bound_host))
    return pt.decode("utf-8")


# ── write path ────────────────────────────────────────────────────────────


def validate_reference(auth: dict[str, Any], target_url: str | None, settings: Settings) -> dict[str, Any]:
    """Check a ``from_config`` / ``secret_ref`` block and return it as stored.

    The secret field is emptied; the reference is kept. Raises
    :class:`DatasourceSecretError` with a message meant for the caller.
    """
    auth_type = auth.get("type", "")
    field = SECRET_FIELD.get(auth_type)
    if not field:
        raise DatasourceSecretError(f"auth type '{auth_type}' has no secret that can be referenced")
    stored = dict(auth)
    key = (stored.get("from_config") or "").strip()
    ref = (stored.get("secret_ref") or "").strip()
    if key and ref:
        raise DatasourceSecretError("give either auth.from_config or auth.secret_ref, not both")
    if key:
        if key not in settings.forwardable_config_names():
            raise DatasourceSecretError(f"config key '{key}' is not set on this backend")
        check_binding(key, target_url, settings)
        stored["from_config"] = key
    elif ref:
        check_binding(ref, target_url, settings)
        stored["secret_ref"] = ref
    stored[field] = ""
    stored.pop("secret_enc", None)
    return stored


async def protect_definition(definition: Any, settings: Settings | None = None) -> Any:
    """Encrypt a typed-in secret of *definition* before it is stored.

    No-op in ``plaintext`` mode, for auth types without a secret, and for
    blocks that already hold a reference or ciphertext.
    """
    settings = settings or get_settings()
    if settings.datasource_secret_storage != "protected":
        return definition
    auth = getattr(definition, "auth", None)
    field = SECRET_FIELD.get(getattr(auth, "type", ""))
    if not field:
        return definition
    value = getattr(auth, field, "") or ""
    if _get(auth, "from_config") or _get(auth, "secret_ref"):
        # A reference wins; never store a value next to it.
        if value or _get(auth, "secret_enc"):
            auth = auth.model_copy(update={field: "", "secret_enc": None})
            return definition.model_copy(update={"auth": auth})
        return definition
    if not value:
        return definition
    blob = await encrypt_secret(value, getattr(auth, "bound_host", None), settings)
    new_auth = auth.model_copy(update={field: "", "secret_enc": blob})
    return definition.model_copy(update={"auth": new_auth})


# ── request path ──────────────────────────────────────────────────────────


async def materialize_auth(auth: Any, url: str | None, settings: Settings | None = None) -> Any:
    """*auth* with its secret field filled in, for one outbound request to *url*.

    The returned copy lives only for the request; nothing is written back.
    """
    field = SECRET_FIELD.get(getattr(auth, "type", ""))
    if not field or not is_reference(auth):
        return auth
    settings = settings or get_settings()
    key = _get(auth, "from_config")
    ref = _get(auth, "secret_ref")
    if key:
        check_binding(key, url, settings)
        value = await settings.secret_provider().aget(key) if settings.secret_provider().is_managed(key) \
            else settings.get_config_value(key)
        what = f"config key '{key}'"
    elif ref:
        check_binding(ref, url, settings)
        value = await _read_ref(ref, settings)
        what = f"secret reference '{ref}'"
    else:
        value = await decrypt_secret(_get(auth, "secret_enc"), _get(auth, "bound_host"), settings)
        what = "encrypted credential"
    if not value:
        raise DatasourceSecretError(f"{what} of this data source cannot be resolved")
    return auth.model_copy(update={field: value})
