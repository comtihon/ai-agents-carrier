"""Proof that a request comes from the agent a grant was issued to.

A grant (``app.infrastructure.auth.agent_grant``) is sender-constrained by its
``cnf`` claim. A bare grant is not enough once ``AGENT_IDENTITY_REQUIRED`` is
on — the caller must also prove it *is* that agent:

Cluster agents (``cnf.kind == "pod"``)
    The pod mounts a projected ServiceAccount token with audience
    ``AGENT_IDENTITY_AUDIENCE`` and a short expiry, and sends it as
    ``X-Carrier-Agent-Token``. Carrier verifies it with a TokenReview (so the
    API server vouches for signature, expiry, audience and that the bound pod
    still exists), then reads that pod and checks:

    * namespace == the grant's namespace (the agent namespace);
    * the pod's ``app.kubernetes.io/instance`` label == the helm release carrier
      created for this run, and its UID == the UID the token is bound to — so
      a token of any other pod, or of a pod re-created under the same name,
      is refused;
    * every running container's image digest is in
      ``AGENT_IMAGE_DIGEST_ALLOWLIST`` (when that is set).

Runner agents (``cnf.kind == "runner"``)
    A runner registers a public key (P-256 JWK) when it enrolls. Each request
    carries ``X-Carrier-Proof``: a JWS signed with that key, DPoP-style —
    header ``{"typ": "carrier-proof+jwt", "alg": "ES256", "jwk": {...}}``,
    claims ``{"htm", "htu", "iat", "jti", "ath"}`` where ``ath`` is the
    base64url SHA-256 of the grant. The JWK's RFC 7638 thumbprint must be one
    the grant names; ``iat`` must be recent and ``jti`` unseen.
"""
from __future__ import annotations

import asyncio
import base64
import hashlib
import json
import logging
import time
from dataclasses import dataclass
from typing import Any

import jwt

logger = logging.getLogger(__name__)

POD_TOKEN_HEADER = "x-carrier-agent-token"
PROOF_HEADER = "x-carrier-proof"
PROOF_TYP = "carrier-proof+jwt"
RELEASE_LABEL = "app.kubernetes.io/instance"


class IdentityError(Exception):
    """The caller is not (or cannot prove to be) the agent the grant names."""


def b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def jwk_thumbprint(jwk: dict[str, Any]) -> str:
    """RFC 7638 thumbprint of an EC or RSA public JWK."""
    kty = jwk.get("kty")
    if kty == "EC":
        members = {k: jwk[k] for k in ("crv", "kty", "x", "y")}
    elif kty == "RSA":
        members = {k: jwk[k] for k in ("e", "kty", "n")}
    elif kty == "OKP":
        members = {k: jwk[k] for k in ("crv", "kty", "x")}
    else:
        raise IdentityError("unsupported key type")
    canonical = json.dumps(members, separators=(",", ":"), sort_keys=True).encode()
    return b64u(hashlib.sha256(canonical).digest())


def normalize_public_jwk(jwk: Any) -> dict[str, Any]:
    """A public EC P-256 JWK, or :class:`IdentityError`. Private parts refused."""
    if not isinstance(jwk, dict) or jwk.get("kty") != "EC" or jwk.get("crv") != "P-256":
        raise IdentityError("device key must be an EC P-256 public JWK")
    if "d" in jwk:
        raise IdentityError("device key must not contain private material")
    out = {k: str(jwk[k]) for k in ("kty", "crv", "x", "y") if k in jwk}
    if len(out) != 4:
        raise IdentityError("device key is incomplete")
    jwt.algorithms.ECAlgorithm.from_jwk(json.dumps(out))  # parses = valid point
    return out


# ── pods ──────────────────────────────────────────────────────────────────


@dataclass
class PodIdentity:
    namespace: str
    name: str
    uid: str
    release: str
    image_digests: list[str]


class K8sIdentityApi:
    """The two Kubernetes calls the check needs (blocking client in a thread)."""

    def __init__(self) -> None:
        self._auth = None
        self._core = None

    def _clients(self):
        if self._auth is None:
            from kubernetes import client, config

            try:
                config.load_incluster_config()
            except Exception:  # noqa: BLE001 - local dev
                config.load_kube_config()
            self._auth = client.AuthenticationV1Api()
            self._core = client.CoreV1Api()
        return self._auth, self._core

    def token_review(self, token: str, audience: str) -> dict[str, Any]:
        from kubernetes import client

        auth, _ = self._clients()
        review = auth.create_token_review(
            client.V1TokenReview(spec=client.V1TokenReviewSpec(token=token, audiences=[audience]))
        )
        status = review.status
        user = status.user if status else None
        return {
            "authenticated": bool(status and status.authenticated),
            "audiences": list((status.audiences if status else None) or []),
            "username": getattr(user, "username", None) or "",
            "extra": dict(getattr(user, "extra", None) or {}),
        }

    def read_pod(self, namespace: str, name: str) -> dict[str, Any]:
        _, core = self._clients()
        pod = core.read_namespaced_pod(name, namespace)
        return {
            "uid": pod.metadata.uid,
            "labels": dict(pod.metadata.labels or {}),
            "phase": getattr(pod.status, "phase", None),
            "image_ids": [cs.image_id for cs in (pod.status.container_statuses or []) if cs.image_id],
        }


def _digest(image_id: str) -> str:
    return image_id.split("@", 1)[1] if "@" in image_id else image_id


class PodIdentityVerifier:
    def __init__(self, api: Any | None = None, cache_seconds: float = 30.0) -> None:
        self._api = api or K8sIdentityApi()
        self._cache: dict[str, tuple[PodIdentity, float]] = {}
        self._cache_seconds = cache_seconds

    async def verify(self, token: str, cnf_pod: dict[str, Any], settings: Any) -> PodIdentity:
        audience = settings.agent_identity_audience
        key = hashlib.sha256(token.encode()).hexdigest()
        cached = self._cache.get(key)
        if cached and cached[1] > time.monotonic():
            identity = cached[0]
        else:
            review = await asyncio.to_thread(self._api.token_review, token, audience)
            if not review["authenticated"]:
                raise IdentityError("agent token not authenticated")
            if review["audiences"] and audience not in review["audiences"]:
                raise IdentityError("agent token has the wrong audience")
            parts = review["username"].split(":")
            if len(parts) != 4 or parts[:2] != ["system", "serviceaccount"]:
                raise IdentityError("agent token is not a ServiceAccount token")
            namespace = parts[2]
            extra = review["extra"]
            pod_name = (extra.get("authentication.kubernetes.io/pod-name") or [""])[0]
            pod_uid = (extra.get("authentication.kubernetes.io/pod-uid") or [""])[0]
            if not pod_name or not pod_uid:
                raise IdentityError("agent token is not bound to a pod")
            pod = await asyncio.to_thread(self._api.read_pod, namespace, pod_name)
            if pod["uid"] != pod_uid:
                raise IdentityError("agent pod UID does not match its token")
            identity = PodIdentity(
                namespace=namespace, name=pod_name, uid=pod_uid,
                release=pod["labels"].get(RELEASE_LABEL, ""),
                image_digests=[_digest(i) for i in pod["image_ids"]],
            )
            self._cache[key] = (identity, time.monotonic() + self._cache_seconds)
        if identity.namespace != cnf_pod.get("namespace"):
            raise IdentityError("agent pod is in the wrong namespace")
        if not identity.release or identity.release != cnf_pod.get("release"):
            raise IdentityError("agent pod is not the one carrier created for this run")
        allow = [d.strip() for d in (settings.agent_image_digest_allowlist or []) if d.strip()]
        if allow:
            if not identity.image_digests or any(d not in allow for d in identity.image_digests):
                raise IdentityError("agent pod runs an image that is not allow-listed")
        return identity


def request_url(scope: dict[str, Any]) -> str:
    """The URL the client addressed (what a proof's ``htu`` names).

    Behind an ingress the ASGI scope holds the backend's own scheme, so the
    forwarded scheme/host win when present.
    """
    headers = {k.decode("latin-1").lower(): v.decode("latin-1") for k, v in scope.get("headers") or ()}
    scheme = (headers.get("x-forwarded-proto") or scope.get("scheme", "http")).split(",")[0].strip()
    host = (headers.get("x-forwarded-host") or headers.get("host", "")).split(",")[0].strip()
    root, path = scope.get("root_path", "") or "", scope.get("path", "") or ""
    # Starlette keeps the full path in scope["path"] under a Mount and only
    # sets root_path; older servers strip it. Prefix it only when missing.
    if root and not (path == root or path.startswith(f"{root}/")):
        path = f"{root}{path}"
    return f"{scheme}://{host}{path}"


# ── runners ───────────────────────────────────────────────────────────────


class ProofReplayCache:
    def __init__(self) -> None:
        self._seen: dict[str, float] = {}

    def check_and_add(self, jti: str, ttl: float) -> bool:
        now = time.monotonic()
        if len(self._seen) > 50_000:
            self._seen = {k: v for k, v in self._seen.items() if v > now}
        if self._seen.get(jti, 0) > now:
            return False
        self._seen[jti] = now + ttl
        return True


def verify_runner_proof(
    proof: str,
    grant_token: str,
    allowed_thumbprints: set[str],
    *,
    method: str,
    url: str,
    max_age: int,
    replay: ProofReplayCache,
    now: float | None = None,
) -> str:
    """Return the verified key thumbprint, or raise :class:`IdentityError`."""
    try:
        header = jwt.get_unverified_header(proof)
    except jwt.PyJWTError:
        raise IdentityError("malformed proof") from None
    if header.get("typ") != PROOF_TYP or header.get("alg") != "ES256":
        raise IdentityError("proof must be an ES256 carrier-proof+jwt")
    jwk = normalize_public_jwk(header.get("jwk"))
    thumb = jwk_thumbprint(jwk)
    if thumb not in allowed_thumbprints:
        raise IdentityError("proof key is not the one this grant is bound to")
    key = jwt.algorithms.ECAlgorithm.from_jwk(json.dumps(jwk))
    try:
        claims = jwt.decode(proof, key, algorithms=["ES256"], options={"verify_aud": False, "verify_exp": False})
    except jwt.PyJWTError:
        raise IdentityError("bad proof signature") from None
    t = now if now is not None else time.time()
    iat = claims.get("iat")
    if not isinstance(iat, (int, float)) or abs(t - iat) > max_age:
        raise IdentityError("stale proof")
    if str(claims.get("htm", "")).upper() != method.upper():
        raise IdentityError("proof is for another method")
    if str(claims.get("htu", "")).split("?", 1)[0].rstrip("/") != url.split("?", 1)[0].rstrip("/"):
        raise IdentityError("proof is for another URL")
    if claims.get("ath") != b64u(hashlib.sha256(grant_token.encode()).digest()):
        raise IdentityError("proof is for another grant")
    jti = claims.get("jti")
    if not isinstance(jti, str) or not jti or not replay.check_and_add(jti, 2 * max_age):
        raise IdentityError("proof replayed")
    return thumb


# ── one entry point for the brokers ───────────────────────────────────────

_pod_verifier: PodIdentityVerifier | None = None
_replay = ProofReplayCache()


def get_pod_verifier() -> PodIdentityVerifier:
    global _pod_verifier
    if _pod_verifier is None:
        _pod_verifier = PodIdentityVerifier()
    return _pod_verifier


def set_pod_verifier(verifier: PodIdentityVerifier | None) -> None:
    global _pod_verifier
    _pod_verifier = verifier


async def check_sender(
    grant: Any, grant_token: str, headers: dict[str, str], *, method: str, url: str, settings: Any
) -> str:
    """Enforce the grant's sender binding; returns a short identity label.

    Without ``AGENT_IDENTITY_REQUIRED`` a request that presents no proof is let
    through (rollout mode) — but a proof that *is* presented must be valid.
    """
    required = bool(settings.agent_identity_required)
    cnf = grant.cnf or {}
    kind = cnf.get("kind")
    pod_token = headers.get(POD_TOKEN_HEADER)
    proof = headers.get(PROOF_HEADER)
    if kind == "pod" and (pod_token or required):
        if not pod_token:
            raise IdentityError("this grant needs the agent pod's identity token")
        identity = await get_pod_verifier().verify(pod_token, cnf, settings)
        return f"pod:{identity.namespace}/{identity.name}"
    if kind == "runner" and (proof or required):
        if not proof:
            raise IdentityError("this grant needs a request proof signed with the runner's device key")
        thumbs = {t for t in (cnf.get("runners") or {}).values() if t}
        thumb = verify_runner_proof(
            proof, grant_token, thumbs, method=method, url=url,
            max_age=int(settings.runner_proof_max_age_seconds), replay=_replay,
        )
        runner = next((r for r, t in (cnf.get("runners") or {}).items() if t == thumb), "?")
        return f"runner:{runner}"
    if required:
        raise IdentityError("this grant is not bound to a verifiable agent identity")
    return "unverified"
