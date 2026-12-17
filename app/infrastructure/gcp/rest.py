"""Minimal Secret Manager and Cloud KMS REST client on the ambient credential.

The backend runs under Workload Identity, so ``google.auth.default()`` yields
the pod's own service account with no key file anywhere. Only four calls are
needed (secret access, asymmetric sign, public key, encrypt/decrypt), so they
are made over REST with google-auth's ``AuthorizedSession`` instead of pulling
in two more client libraries (and their gRPC stacks).

Every method is blocking; async callers wrap them in ``asyncio.to_thread``.
Nothing here logs a payload: secret values, plaintexts and signatures never
reach a log line, only resource names and HTTP status codes.
"""
from __future__ import annotations

import base64
import logging
import threading
from typing import Any

logger = logging.getLogger(__name__)

_SCOPE = "https://www.googleapis.com/auth/cloud-platform"
_SM = "https://secretmanager.googleapis.com/v1"
_KMS = "https://cloudkms.googleapis.com/v1"
_TIMEOUT = 15


class GcpError(RuntimeError):
    """A Secret Manager / KMS call failed. The message never carries a value."""


def _b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def _crc32c(data: bytes) -> int | None:
    """CRC32C when google-crc32c is installed (it ships with google-cloud-*)."""
    try:
        import google_crc32c  # type: ignore[import-not-found]
    except ImportError:  # pragma: no cover - dependency of google-cloud-storage
        return None
    return int(google_crc32c.value(data))


class GcpRestClient:
    """Blocking REST calls on one lazily created authorized session."""

    def __init__(self, session: Any = None) -> None:
        self._session = session
        self._lock = threading.Lock()

    def _authed(self) -> Any:
        with self._lock:
            if self._session is None:
                import google.auth
                from google.auth.transport.requests import AuthorizedSession

                credentials, _ = google.auth.default(scopes=[_SCOPE])
                self._session = AuthorizedSession(credentials)
            return self._session

    def _call(self, method: str, url: str, what: str, json: dict | None = None) -> dict[str, Any]:
        try:
            resp = self._authed().request(method, url, json=json, timeout=_TIMEOUT)
        except Exception as exc:  # noqa: BLE001 - transport errors carry no secret
            raise GcpError(f"{what}: {type(exc).__name__}") from None
        if resp.status_code >= 400:
            raise GcpError(f"{what}: HTTP {resp.status_code}")
        return resp.json()

    def get_json(self, url: str, what: str) -> dict[str, Any]:
        """A plain authorized GET (e.g. the Cloud Run Admin API); GcpError on failure."""
        return self._call("GET", url, what)

    # ── Secret Manager ────────────────────────────────────────────────────

    def access_secret(self, version_name: str) -> str:
        """Payload of ``projects/*/secrets/*/versions/*`` as text."""
        data = self._call("GET", f"{_SM}/{version_name}:access", f"access {version_name}")
        payload = data.get("payload") or {}
        raw = base64.b64decode(payload.get("data") or "")
        expected = payload.get("dataCrc32c")
        actual = _crc32c(raw)
        if expected is not None and actual is not None and int(expected) != actual:
            raise GcpError(f"access {version_name}: checksum mismatch")
        return raw.decode("utf-8")

    # ── Cloud KMS ─────────────────────────────────────────────────────────

    def asymmetric_sign_sha256(self, key_version: str, digest: bytes) -> bytes:
        """Sign a SHA-256 *digest*; the private key never leaves KMS."""
        body: dict[str, Any] = {"digest": {"sha256": _b64(digest)}}
        crc = _crc32c(digest)
        if crc is not None:
            body["digestCrc32c"] = str(crc)
        data = self._call("POST", f"{_KMS}/{key_version}:asymmetricSign", f"sign {key_version}", body)
        if crc is not None and data.get("verifiedDigestCrc32c") is False:
            raise GcpError(f"sign {key_version}: digest corrupted in transit")
        return base64.b64decode(data["signature"])

    def public_key_pem(self, key_version: str) -> str:
        data = self._call("GET", f"{_KMS}/{key_version}/publicKey", f"public key {key_version}")
        return data["pem"]

    def encrypt(self, key: str, plaintext: bytes, aad: bytes) -> bytes:
        data = self._call(
            "POST", f"{_KMS}/{key}:encrypt", f"encrypt {key}",
            {"plaintext": _b64(plaintext), "additionalAuthenticatedData": _b64(aad)},
        )
        return base64.b64decode(data["ciphertext"])

    def decrypt(self, key: str, ciphertext: bytes, aad: bytes) -> bytes:
        data = self._call(
            "POST", f"{_KMS}/{key}:decrypt", f"decrypt {key}",
            {"ciphertext": _b64(ciphertext), "additionalAuthenticatedData": _b64(aad)},
        )
        return base64.b64decode(data["plaintext"])


_client: GcpRestClient | None = None


def get_gcp_client() -> GcpRestClient:
    global _client
    if _client is None:
        _client = GcpRestClient()
    return _client


def set_gcp_client(client: GcpRestClient | None) -> None:
    """Swap the process-wide client (tests)."""
    global _client
    _client = client


__all__ = ["GcpError", "GcpRestClient", "get_gcp_client", "set_gcp_client"]
