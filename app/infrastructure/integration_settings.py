"""Shared plumbing for integrations configurable both by the deployment (env /
Helm / Secret Manager) and in the UI: Sentry, gbrain.

Precedence, the same for every integration: a settings document stored from
the UI (``integrations`` collection, ``_id: <name>``) **overrides** the
deployment's configuration whole; without one, the deployment's is used.
Deleting the document reverts to the deployment's.

Secrets in a stored document are never plaintext. Each is either

* ``{"secret_enc": "kms1:..."}`` — typed into the UI and encrypted with Cloud
  KMS (``<NAME>_SECRET_KMS_KEY`` → ``INTEGRATION_SECRET_KMS_KEY`` →
  ``DATASOURCE_SECRET_KMS_KEY``). The additional authenticated data names the
  integration, the field and the target host, so a ciphertext cannot be
  swapped into another field / integration or redirected to another host by
  editing the database; or
* ``{"secret_ref": "<Secret Manager ref>"}`` — read with the backend's own
  identity, allowed only for a reference bound to the target host in
  ``SECRET_HOST_BINDINGS``.

Deployment secrets are never copied into a stored document: overriding a
deployment configuration needs its secrets entered again.
"""
from __future__ import annotations

import asyncio
import base64
import logging
from abc import ABC, abstractmethod
from typing import Any, Awaitable, Callable

logger = logging.getLogger(__name__)

ENC_PREFIX = "kms1:"

Encryptor = Callable[[str, bytes, bytes], Awaitable[bytes]]  # (key, data, aad) -> bytes
RefReader = Callable[[str], Awaitable[str | None]]


class IntegrationConfigError(ValueError):
    """A settings change the caller has to fix (shown as a 4xx)."""

    def __init__(self, message: str, status_code: int = 422) -> None:
        super().__init__(message)
        self.status_code = status_code


class IntegrationSecretError(Exception):
    """A stored secret cannot be resolved (KMS refused, reference unreadable)."""


# ── keys, hosts, AAD ─────────────────────────────────────────────────────────


def kms_key(settings: Any, specific: str | None = None) -> str:
    """The KMS key for typed-in secrets of one integration, or ``""``."""
    for attr in (specific, "integration_secret_kms_key", "datasource_secret_kms_key"):
        if not attr:
            continue
        value = (getattr(settings, attr, None) or "").strip()
        if value:
            return value
    return ""


def host_of(url: str | None) -> str:
    from app.infrastructure.net.secret_binding import url_host

    return url_host(url)


def aad(name: str, field: str, url: str) -> bytes:
    return f"carrier-integration:{name}:{field}:{host_of(url)}".encode()


async def kms_encrypt(key: str, data: bytes, aad_: bytes) -> bytes:
    from app.infrastructure.gcp.rest import get_gcp_client

    return await asyncio.to_thread(get_gcp_client().encrypt, key, data, aad_)


async def kms_decrypt(key: str, data: bytes, aad_: bytes) -> bytes:
    from app.infrastructure.gcp.rest import get_gcp_client

    return await asyncio.to_thread(get_gcp_client().decrypt, key, data, aad_)


def mask(value: str | None) -> None:
    """Register a resolved secret with the output masker (best effort)."""
    if not value:
        return
    try:
        from app.infrastructure.net.secret_mask import get_secret_masker

        get_secret_masker().add(value)
    except Exception:  # noqa: BLE001
        pass


def check_ref_binding(ref: str, url: str, settings: Any) -> None:
    from app.infrastructure.auth.datasource_secrets import DatasourceSecretError, check_binding

    try:
        check_binding(ref, url, settings)
    except DatasourceSecretError as exc:
        raise IntegrationConfigError(str(exc)) from exc


# ── one secret field ─────────────────────────────────────────────────────────


class SecretCodec:
    """Protects and reveals the secret fields of one integration."""

    def __init__(
        self,
        name: str,
        settings: Any,
        *,
        kms_setting: str | None = None,
        encrypt: Encryptor | None = None,
        decrypt: Encryptor | None = None,
        read_ref: RefReader | None = None,
    ) -> None:
        self.name = name
        self._settings = settings
        self._kms_setting = kms_setting
        self._encrypt = encrypt or kms_encrypt
        self._decrypt = decrypt or kms_decrypt
        self._read_ref = read_ref

    def kms_key(self) -> str:
        return kms_key(self._settings, self._kms_setting)

    async def protect(self, field: str, change: dict[str, Any], url: str) -> dict[str, Any]:
        """``{"value"}`` → KMS ciphertext, ``{"secret_ref"}`` → checked reference,
        empty → ``{}`` (cleared). Never returns plaintext."""
        ref = str(change.get("secret_ref") or "").strip()
        value = str(change.get("value") or "").strip()
        label = field.replace("_", " ")
        if ref and value:
            raise IntegrationConfigError(f"{label}: give a value or a secret_ref, not both")
        if ref:
            check_ref_binding(ref, url, self._settings)
            return {"secret_ref": ref}
        if not value:
            return {}
        key = self.kms_key()
        if not key:
            raise IntegrationConfigError(
                f"{label}: no KMS key is configured (INTEGRATION_SECRET_KMS_KEY / "
                "DATASOURCE_SECRET_KMS_KEY), so a typed secret cannot be stored safely. "
                "Use a Secret Manager reference or the Helm values."
            )
        try:
            ct = await self._encrypt(key, value.encode("utf-8"), aad(self.name, field, url))
        except Exception as exc:  # noqa: BLE001
            raise IntegrationConfigError(f"{label}: KMS encryption failed ({type(exc).__name__})", 502) from exc
        return {"secret_enc": ENC_PREFIX + base64.b64encode(ct).decode("ascii")}

    async def reveal(self, field: str, stored: dict[str, Any] | None, url: str) -> str:
        """The plaintext of a stored secret, ``""`` when unset."""
        stored = stored or {}
        label = f"{self.name} {field.replace('_', ' ')}"
        if stored.get("secret_ref"):
            value = await self._read_secret_ref(str(stored["secret_ref"]))
            if not value:
                raise IntegrationSecretError(f"{label}: the Secret Manager reference could not be read")
            value = value.strip()
            mask(value)
            return value
        blob = stored.get("secret_enc") or ""
        if not blob:
            return ""
        if not blob.startswith(ENC_PREFIX):
            raise IntegrationSecretError(f"{label}: unknown encrypted secret format")
        key = self.kms_key()
        if not key:
            raise IntegrationSecretError(f"{label}: no KMS key configured to decrypt it")
        try:
            plain = await self._decrypt(key, base64.b64decode(blob[len(ENC_PREFIX):]), aad(self.name, field, url))
        except Exception as exc:  # noqa: BLE001
            raise IntegrationSecretError(f"{label}: decryption failed ({type(exc).__name__})") from exc
        value = plain.decode("utf-8")
        mask(value)
        return value

    async def _read_secret_ref(self, ref: str) -> str | None:
        if self._read_ref is not None:
            return await self._read_ref(ref)
        from app.infrastructure.auth.datasource_secrets import _read_ref

        return await _read_ref(ref, self._settings)


def secret_kind(stored: Any) -> str | None:
    """How a stored secret is held: ``encrypted`` | ``secret_ref`` | ``None``."""
    if not isinstance(stored, dict):
        return None
    if stored.get("secret_ref"):
        return "secret_ref"
    if stored.get("secret_enc"):
        return "encrypted"
    return None


def secret_ref_of(doc: dict | None, field: str) -> str | None:
    stored = (doc or {}).get(field) or {}
    return stored.get("secret_ref") if isinstance(stored, dict) else None


def keep_or_replace_secrets(
    *,
    fields: tuple[str, ...],
    update: dict[str, Any],
    current: dict[str, Any],
    host_changed: bool,
    env_secret_set: Callable[[str], bool],
) -> dict[str, Any]:
    """Which stored secrets survive an update that does not mention them.

    Returns ``{field: stored}`` for every field left out of *update* whose
    stored value can be kept. Refuses (with a message for the caller):

    * keeping a ciphertext across a host change (it is bound to the old host);
    * creating an override of a deployment configuration without re-entering
      a secret the deployment sets — deployment secrets are never copied.
    """
    kept: dict[str, Any] = {}
    for field in fields:
        if update.get(field) is not None:
            continue
        label = field.replace("_", " ")
        stored = current.get(field) or {}
        if stored:
            if stored.get("secret_enc") and host_changed:
                raise IntegrationConfigError(
                    f"the host changed: re-enter the {label} (its stored ciphertext is bound to the old host)"
                )
            kept[field] = stored
            continue
        if not current and env_secret_set(field):
            raise IntegrationConfigError(
                f"overriding the deployment configuration: enter the {label} too "
                "(deployment secrets are never copied into the stored settings)"
            )
    return kept


# ── storage ──────────────────────────────────────────────────────────────────


class IntegrationSettingsStore(ABC):
    @abstractmethod
    async def load(self) -> dict[str, Any] | None: ...

    @abstractmethod
    async def save(self, doc: dict[str, Any]) -> None: ...

    @abstractmethod
    async def delete(self) -> None: ...


class InMemoryIntegrationSettingsStore(IntegrationSettingsStore):
    def __init__(self) -> None:
        self.doc: dict[str, Any] | None = None

    async def load(self) -> dict[str, Any] | None:
        return dict(self.doc) if self.doc else None

    async def save(self, doc: dict[str, Any]) -> None:
        self.doc = dict(doc)

    async def delete(self) -> None:
        self.doc = None


class MongoIntegrationSettingsStore(IntegrationSettingsStore):
    _COLLECTION = "integrations"

    def __init__(self, uri: str, database: str, doc_id: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self._COLLECTION]
        self._id = doc_id

    async def load(self) -> dict[str, Any] | None:
        doc = await self._col.find_one({"_id": self._id})
        if not doc:
            return None
        doc.pop("_id", None)
        return doc

    async def save(self, doc: dict[str, Any]) -> None:
        await self._col.replace_one({"_id": self._id}, {**doc, "_id": self._id}, upsert=True)

    async def delete(self) -> None:
        await self._col.delete_one({"_id": self._id})
