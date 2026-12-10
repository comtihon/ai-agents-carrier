"""Shared memory (/mcp/brain) grants are bound to the agent's identity like broker grants."""
from __future__ import annotations

import base64
import hashlib
import json
import logging
import time
import uuid

import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import ec
from httpx import ASGITransport, AsyncClient
from starlette.applications import Starlette

from app.api.app import _BrainAuthWrapper, _McpDispatcher
from app.application.agent_broker import bind_brain_grant, runner_binding
from app.core.config import BRAIN_MCP_NAME, Settings
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.auth.brain_grant import BrainGrant, mint_brain_grant, verify_brain_grant

KEY = "brain-signing-key-0123456789abcdef"
URL = "https://carrier.example/mcp/brain/"


def _settings(**kw) -> Settings:
    return Settings(BRAIN_GRANT_SIGNING_KEY=KEY, **kw)


def _device():
    key = ec.generate_private_key(ec.SECP256R1())
    jwk = json.loads(jwt.algorithms.ECAlgorithm.to_jwk(key.public_key()))
    return key, {k: jwk[k] for k in ("kty", "crv", "x", "y")}


def _proof(key, jwk, grant: str, url: str = URL, method: str = "POST") -> str:
    ath = base64.urlsafe_b64encode(hashlib.sha256(grant.encode()).digest()).decode().rstrip("=")
    return jwt.encode({"htm": method, "htu": url, "iat": int(time.time()), "jti": uuid.uuid4().hex, "ath": ath},
                      key, algorithm="ES256", headers={"typ": ai.PROOF_TYP, "jwk": jwk})


class _Ok:
    def __init__(self) -> None:
        self.calls = 0

    async def __call__(self, scope, receive, send) -> None:
        self.calls += 1
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})


def _app(settings: Settings) -> tuple[Starlette, _Ok]:
    inner = _Ok()
    app = Starlette()
    app.mount("/mcp", _McpDispatcher({"/brain": _BrainAuthWrapper(inner, KEY, lambda: settings)}))
    return app, inner


async def _post(app, token: str, **headers) -> int:
    async with AsyncClient(transport=ASGITransport(app=app), base_url="https://carrier.example") as c:
        r = await c.post("/mcp/brain/", headers={"Authorization": f"Bearer {token}", **headers})
        return r.status_code


def _runner_token(thumb: str | None) -> str:
    cnf = {"kind": "runner", "runners": {"rnr-1": thumb}} if thumb else {}
    return mint_brain_grant(BrainGrant(run_id="run-1", agent_id="a", cnf=cnf), KEY)


async def test_valid_runner_proof_passes_and_is_logged(caplog):
    key, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, inner = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, token, **{ai.PROOF_HEADER: _proof(key, jwk, token)}) == 200
    assert inner.calls == 1
    line = next(r.getMessage() for r in caplog.records if r.getMessage().startswith("brain_audit "))
    record = json.loads(line.split(" ", 1)[1])
    assert record["identity"] == "runner:rnr-1" and record["outcome"] == "ok" and record["run_id"] == "run-1"


async def test_proof_from_another_device_is_403_even_in_rollout():
    key, jwk = _device()
    other_key, other_jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, inner = _app(_settings())
    assert await _post(app, token, **{ai.PROOF_HEADER: _proof(other_key, other_jwk, token)}) == 403
    assert await _post(app, token, **{ai.PROOF_HEADER: "garbage"}) == 403
    assert inner.calls == 0


async def test_proof_for_another_url_is_403():
    key, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, _ = _app(_settings())
    bad = _proof(key, jwk, token, url="https://carrier.example/mcp/proxy/github")
    assert await _post(app, token, **{ai.PROOF_HEADER: bad}) == 403


async def test_no_proof_rollout_passes_required_rejects(caplog):
    _, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, _ = _app(_settings())
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, token) == 200
    assert any('"identity": null' in r.getMessage() or '"unverified"' in r.getMessage()
               for r in caplog.records if r.getMessage().startswith("brain_audit "))
    app, inner = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    assert await _post(app, token) == 403
    assert inner.calls == 0


async def test_unbound_grant_rollout_passes_required_rejects():
    token = _runner_token(None)
    assert await _post(_app(_settings())[0], token) == 200
    assert await _post(_app(_settings(AGENT_IDENTITY_REQUIRED="true"))[0], token) == 403


class _FakeK8s:
    def token_review(self, token, audience):
        return {"authenticated": True, "audiences": [audience],
                "username": "system:serviceaccount:agents:default",
                "extra": {"authentication.kubernetes.io/pod-name": ["agent-a-run12345-0"],
                          "authentication.kubernetes.io/pod-uid": ["uid-1"]}}

    def read_pod(self, namespace, name):
        return {"uid": "uid-1", "labels": {ai.RELEASE_LABEL: "agent-a-run12345"}, "phase": "Running",
                "image_ids": ["ghcr.io/x/agent@sha256:good"]}


async def test_pod_token_path():
    ai.set_pod_verifier(ai.PodIdentityVerifier(_FakeK8s()))
    try:
        cnf = {"kind": "pod", "namespace": "agents", "release": "agent-a-run12345"}
        token = mint_brain_grant(BrainGrant(run_id="run-1", cnf=cnf), KEY)
        s = _settings(AGENT_IDENTITY_REQUIRED="true", AGENT_IMAGE_DIGEST_ALLOWLIST='["sha256:good"]')
        app, _ = _app(s)
        assert await _post(app, token, **{ai.POD_TOKEN_HEADER: "pod-token"}) == 200
        assert await _post(app, token) == 403
    finally:
        ai.set_pod_verifier(None)


class _Runner:
    id = "rnr-1"
    device_key_thumbprint = "thumb-1"


def test_bind_brain_grant_adds_cnf_and_keeps_expiry():
    token = mint_brain_grant(BrainGrant(run_id="run-1", access="read"), KEY)
    before = verify_brain_grant(token, KEY)
    config = {"mcp_servers": [{"name": BRAIN_MCP_NAME, "api_key": token}, {"name": "other", "url": "u"}]}
    bound = bind_brain_grant(config, settings=_settings(), cnf=runner_binding(_Runner()))
    after = verify_brain_grant(bound["mcp_servers"][0]["api_key"], KEY)
    assert after.cnf == {"kind": "runner", "runners": {"rnr-1": "thumb-1"}}
    assert after.expires_at == before.expires_at and after.access == "read"
    assert bound["mcp_servers"][1] == {"name": "other", "url": "u"}
    # No binding known: unchanged.
    assert bind_brain_grant(config, settings=_settings(), cnf=None) is config


def test_bind_brain_grant_withholds_an_invalid_grant():
    config = {"mcp_servers": [{"name": BRAIN_MCP_NAME, "api_key": "brg1.forged.sig"}]}
    bound = bind_brain_grant(config, settings=_settings(), cnf={"kind": "pod", "namespace": "n", "release": "r"})
    assert bound["mcp_servers"] == []


def test_request_url_under_mount_is_not_doubled():
    scope = {"type": "http", "scheme": "https", "root_path": "/mcp", "path": "/mcp/brain/",
             "headers": [(b"host", b"carrier.example")]}
    assert ai.request_url(scope) == URL
    legacy = {**scope, "path": "/brain/"}
    assert ai.request_url(legacy) == URL
