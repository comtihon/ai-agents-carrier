"""Run-bound credential-broker grants for agents (``MCP_BROKER_ENABLED``).

An agent never receives an MCP token or an LLM provider key. It gets one
grant: a JWT signed by carrier, naming exactly what this run's agent may do
through carrier's brokers until the step ends —

* ``mcp``: brokered MCP server → tool allow-list (fnmatch globs: the
  integration's ``allowed_tools`` ceiling, or ``["*"]``);
* ``mcp_layers``: brokered MCP server → further tool allow-lists, one per
  narrowing layer (agent addon access level, workflow step, pool entry —
  ``app.domain.models.mcp_access``); a tool must match every one. Grants that
  carry any narrowing are ``v: 2``, so a carrier that predates layers refuses
  them instead of ignoring the narrowing;
* ``llm``: LLM integration → model allow-list (fnmatch globs);
* ``mcp_opts``: per-server options carrier applies upstream (e.g. the GitHub
  repositories and permissions an installation token is narrowed to, and
  ``git_read: false`` to withhold read-only clone credentials);
* ``cnf``: the identity it is bound to (``app.infrastructure.auth.agent_identity``):
  ``{"pod": {"namespace", "release"}}`` for a cluster agent,
  ``{"jkt": <device key thumbprint>, "runner_id"}`` for a runner;
* ``run_id``, ``scope`` (the step's task key), ``agent_id``, ``jti``, ``iat``,
  ``exp`` (the step's lifetime, capped at ``AGENT_GRANT_MAX_TTL_SECONDS``).

Signing key: ``AGENT_GRANT_KMS_KEY_VERSION`` (EC P-256, ES256) — signed by
Cloud KMS ``asymmetricSign``, verified locally with the cached public key, so
the private key is never in carrier's memory. ``AGENT_GRANT_SIGNING_KEY``
(HS256) is the fallback for deployments without KMS; it is deliberately a key
of its own, not ``MCP_DATASOURCES_API_KEY``.

Revocation: a grant is revoked when its step ends (``scope``) and when its
run ends (``run_id``); see :class:`GrantRevocations`.
"""
from __future__ import annotations

import asyncio
import fnmatch
import hashlib
import json
import logging
import time
import uuid
from typing import Any

import jwt
from pydantic import BaseModel, Field

from app.infrastructure.auth._signed_token import b64u_encode

logger = logging.getLogger(__name__)

GRANT_TYP = "carrier-grant+jwt"
ISSUER = "carrier"


SUPPORTED_GRANT_VERSIONS = frozenset({1, 2})


class AgentGrant(BaseModel):
    # 1: no narrowing beyond ``mcp``; 2: ``mcp_layers`` / narrowed ``mcp_opts``
    # (see :meth:`with_version`).
    v: int = 1
    jti: str = Field(default_factory=lambda: uuid.uuid4().hex)
    run_id: str = ""
    scope: str = ""
    agent_id: str = ""
    workflow_id: str = ""
    mcp: dict[str, list[str]] = Field(default_factory=dict)
    mcp_layers: dict[str, list[list[str]]] = Field(default_factory=dict)
    mcp_opts: dict[str, dict[str, Any]] = Field(default_factory=dict)
    llm: dict[str, list[str]] = Field(default_factory=dict)
    cnf: dict[str, Any] = Field(default_factory=dict)
    iat: int = 0
    exp: int = 0

    def tool_allowed(self, server: str, tool: str) -> bool:
        if not any(fnmatch.fnmatchcase(tool, p) for p in self.mcp.get(server, [])):
            return False
        return all(
            any(fnmatch.fnmatchcase(tool, p) for p in layer)
            for layer in self.mcp_layers.get(server, [])
        )

    def narrowed(self) -> bool:
        """Whether this grant narrows a server beyond what a v1 grant can say."""
        if any(self.mcp_layers.values()):
            return True
        return any(
            "permissions" in opts or opts.get("git_read") is False
            for opts in self.mcp_opts.values()
        )

    def with_version(self) -> "AgentGrant":
        """This grant with ``v`` set: 2 when it narrows anything, else 1."""
        return self.model_copy(update={"v": 2 if self.narrowed() else 1})

    def model_allowed(self, provider: str, model: str) -> bool:
        return any(fnmatch.fnmatchcase(model, p) for p in self.llm.get(provider, []))


class GrantError(Exception):
    pass


# ── signing ───────────────────────────────────────────────────────────────


class GrantSigner:
    """Signs and verifies grants with KMS (ES256) or an HMAC key (HS256)."""

    def __init__(self, kms_key_version: str | None = None, hmac_key: str | None = None) -> None:
        self.kms_key_version = (kms_key_version or "").strip() or None
        self.hmac_key = (hmac_key or "").strip() or None
        self._public_pem: str | None = None

    @property
    def configured(self) -> bool:
        return bool(self.kms_key_version or self.hmac_key)

    @property
    def alg(self) -> str:
        return "ES256" if self.kms_key_version else "HS256"

    def _kid(self) -> str:
        if self.kms_key_version:
            return self.kms_key_version
        return "hmac-" + hashlib.sha256((self.hmac_key or "").encode()).hexdigest()[:8]

    async def sign(self, claims: dict[str, Any]) -> str:
        if not self.configured:
            raise GrantError("no grant signing key (AGENT_GRANT_KMS_KEY_VERSION / AGENT_GRANT_SIGNING_KEY)")
        headers = {"alg": self.alg, "typ": GRANT_TYP, "kid": self._kid()}
        if not self.kms_key_version:
            return jwt.encode(claims, self.hmac_key, algorithm="HS256", headers=headers)
        header_b = b64u_encode(json.dumps(headers, separators=(",", ":"), sort_keys=True).encode())
        payload_b = b64u_encode(json.dumps(claims, separators=(",", ":"), sort_keys=True).encode())
        signing_input = f"{header_b}.{payload_b}".encode("ascii")
        digest = hashlib.sha256(signing_input).digest()
        from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

        from app.infrastructure.gcp.rest import get_gcp_client

        der = await asyncio.to_thread(get_gcp_client().asymmetric_sign_sha256, self.kms_key_version, digest)
        r, s = decode_dss_signature(der)
        raw = r.to_bytes(32, "big") + s.to_bytes(32, "big")
        return f"{header_b}.{payload_b}.{b64u_encode(raw)}"

    async def _verify_key(self) -> Any:
        if self.kms_key_version:
            if self._public_pem is None:
                from app.infrastructure.gcp.rest import get_gcp_client

                self._public_pem = await asyncio.to_thread(
                    get_gcp_client().public_key_pem, self.kms_key_version
                )
            return self._public_pem
        return self.hmac_key

    async def verify(self, token: str, *, now: float | None = None) -> dict[str, Any]:
        if not self.configured:
            raise GrantError("grant verification is not configured")
        try:
            header = jwt.get_unverified_header(token)
        except jwt.PyJWTError:
            raise GrantError("not a grant") from None
        if header.get("typ") != GRANT_TYP or header.get("alg") != self.alg:
            raise GrantError("not a grant of this deployment")
        key = await self._verify_key()
        options = {"require": ["exp", "iat", "jti", "iss"], "verify_aud": False, "verify_iat": False}
        if now is not None:
            options["verify_exp"] = False  # checked by the caller against *now*
        try:
            return jwt.decode(token, key, algorithms=[self.alg], issuer=ISSUER, options=options)
        except jwt.PyJWTError as exc:
            raise GrantError(f"invalid grant ({type(exc).__name__})") from None


def looks_like_grant(token: str) -> bool:
    if token.count(".") != 2:
        return False
    try:
        return jwt.get_unverified_header(token).get("typ") == GRANT_TYP
    except jwt.PyJWTError:
        return False


# ── revocation ────────────────────────────────────────────────────────────


class GrantRevocations:
    """Revoked grant ``jti``s, step ``scope``s and ``run_id``s.

    In memory, and mirrored to Mongo (``agent_grant_revocations``, TTL-indexed
    on ``expires_at``) when a collection is attached, so every replica and a
    restarted backend see the same revocations.
    """

    _COLLECTION = "agent_grant_revocations"

    def __init__(self) -> None:
        self._local: dict[str, float] = {}
        self._col: Any = None
        self._cache: dict[str, tuple[bool, float]] = {}

    def attach(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self._COLLECTION]

    async def ensure_indexes(self) -> None:
        if self._col is not None:
            await self._col.create_index("expires_at", expireAfterSeconds=0)

    async def revoke(self, key: str, expires_at: float | None = None) -> None:
        exp = float(expires_at or (time.time() + 13 * 3600))
        self._local[key] = exp
        self._cache.pop(key, None)
        if self._col is not None:
            from datetime import datetime, timezone

            try:
                await self._col.update_one(
                    {"_id": key},
                    {"$set": {"expires_at": datetime.fromtimestamp(exp, tz=timezone.utc)}},
                    upsert=True,
                )
            except Exception:  # noqa: BLE001
                logger.exception("could not persist grant revocation %s", key)

    async def is_revoked(self, *keys: str) -> bool:
        now = time.time()
        for key in keys:
            if not key:
                continue
            exp = self._local.get(key)
            if exp is not None and exp > now:
                return True
            if self._col is None:
                continue
            cached = self._cache.get(key)
            if cached is not None and cached[1] > time.monotonic():
                if cached[0]:
                    return True
                continue
            try:
                found = await self._col.find_one({"_id": key}, {"_id": 1}) is not None
            except Exception:  # noqa: BLE001 - fail closed on a storage error
                logger.exception("grant revocation lookup failed; refusing")
                return True
            self._cache[key] = (found, time.monotonic() + 5.0)
            if found:
                return True
        return False


_revocations = GrantRevocations()


def get_revocations() -> GrantRevocations:
    return _revocations


def set_revocations(store: GrantRevocations) -> None:
    global _revocations
    _revocations = store


# ── mint / verify ─────────────────────────────────────────────────────────


def signer_from_settings(settings: Any) -> GrantSigner:
    return GrantSigner(settings.agent_grant_kms_key_version, settings.agent_grant_signing_key)


async def mint_agent_grant(
    grant: AgentGrant, settings: Any, *, ttl_seconds: int | None = None, now: float | None = None
) -> str:
    """Sign *grant*; ``exp`` = now + min(ttl, AGENT_GRANT_MAX_TTL_SECONDS)."""
    now_i = int(now if now is not None else time.time())
    cap = int(settings.agent_grant_max_ttl_seconds)
    ttl = cap if ttl_seconds is None else max(1, min(int(ttl_seconds), cap))
    claims = grant.with_version().model_copy(update={"iat": now_i, "exp": now_i + ttl}).model_dump(mode="json")
    if not claims.get("mcp_layers"):
        # v1 grants stay byte-for-byte what they were.
        claims.pop("mcp_layers", None)
    claims["iss"] = ISSUER
    return await signer_from_settings(settings).sign(claims)


async def verify_agent_grant(
    token: str, settings: Any, *, revocations: GrantRevocations | None = None, now: float | None = None
) -> AgentGrant:
    """The grant *token* carries; raises :class:`GrantError` for anything else."""
    claims = await signer_from_settings(settings).verify(token, now=now)
    if now is not None and int(claims.get("exp", 0)) <= int(now):
        raise GrantError("invalid grant (ExpiredSignatureError)")
    claims.pop("iss", None)
    try:
        grant = AgentGrant.model_validate(claims)
    except Exception:  # noqa: BLE001
        raise GrantError("grant payload does not match the schema") from None
    if grant.v not in SUPPORTED_GRANT_VERSIONS:
        raise GrantError("unsupported grant version")
    store = revocations or get_revocations()
    if await store.is_revoked(grant.jti, f"scope:{grant.scope}" if grant.scope else "",
                              f"run:{grant.run_id}" if grant.run_id else ""):
        raise GrantError("grant revoked")
    return grant


async def revoke_scope(scope: str, expires_at: float | None = None) -> None:
    if scope:
        await get_revocations().revoke(f"scope:{scope}", expires_at)


async def revoke_run(run_id: str, expires_at: float | None = None) -> None:
    if run_id:
        await get_revocations().revoke(f"run:{run_id}", expires_at)
