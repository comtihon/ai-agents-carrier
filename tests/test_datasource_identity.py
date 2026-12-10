"""Data source bridge (/mcp/datasources) grants are bound to the agent's identity like broker grants."""
from __future__ import annotations

import base64
import hashlib
import json
import logging
import time
import uuid

import jwt
from cryptography.hazmat.primitives.asymmetric import ec
from httpx import ASGITransport, AsyncClient
from starlette.applications import Starlette

from app.api.app import _DatasourcesAuthWrapper, _McpDispatcher
from app.application.agent_broker import bind_agent_grants, runner_binding
from app.core.config import BRAIN_MCP_NAME, DATASOURCES_MCP_NAME, Settings
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.auth.brain_grant import BrainGrant, mint_brain_grant, verify_brain_grant
from app.infrastructure.auth.datasource_grant import DatasourceGrant, mint_grant, verify_grant

KEY = "datasource-signing-key-0123456789abcdef"
BRAIN_KEY = "brain-signing-key-0123456789abcdef"
STATIC = "static-loopback-key"
URL = "https://carrier.example/mcp/datasources/"


def _settings(**kw) -> Settings:
    return Settings(DATASOURCE_GRANT_SIGNING_KEY=KEY, BRAIN_GRANT_SIGNING_KEY=BRAIN_KEY, **kw)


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


def _app(settings: Settings, *, api_key: str | None = STATIC, oauth: bool = True) -> tuple[Starlette, _Ok]:
    inner = _Ok()
    app = Starlette()
    gate = _DatasourcesAuthWrapper(inner, api_key=api_key, oauth_enabled=oauth, grant_signing_key=KEY,
                                   settings_getter=lambda: settings)
    app.mount("/mcp", _McpDispatcher({"/datasources": gate}))
    return app, inner


async def _post(app, token: str, **headers) -> int:
    async with AsyncClient(transport=ASGITransport(app=app), base_url="https://carrier.example") as c:
        r = await c.post("/mcp/datasources/", headers={"Authorization": f"Bearer {token}", **headers})
        return r.status_code


def _runner_token(thumb: str | None) -> str:
    cnf = {"kind": "runner", "runners": {"rnr-1": thumb}} if thumb else {}
    return mint_grant(DatasourceGrant(run_id="run-1", agent_id="a", grants={"crm": ["list"]}, cnf=cnf), KEY)


def _audits(caplog) -> list[dict]:
    return [json.loads(r.getMessage().split(" ", 1)[1]) for r in caplog.records
            if r.getMessage().startswith("datasource_audit ")]


async def test_valid_runner_proof_passes_and_is_logged(caplog):
    key, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, inner = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, token, **{ai.PROOF_HEADER: _proof(key, jwk, token)}) == 200
    assert inner.calls == 1
    (record,) = _audits(caplog)
    assert record["identity"] == "runner:rnr-1" and record["outcome"] == "ok"
    assert record["run_id"] == "run-1" and record["sources"] == ["crm"] and record["bound_to"] == "runner"


async def test_bad_proof_is_403_even_in_rollout(caplog):
    key, jwk = _device()
    other_key, other_jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, inner = _app(_settings())
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, token, **{ai.PROOF_HEADER: _proof(other_key, other_jwk, token)}) == 403
        assert await _post(app, token, **{ai.PROOF_HEADER: "garbage"}) == 403
        assert await _post(app, token, **{ai.PROOF_HEADER: _proof(key, jwk, token, url="https://carrier.example/mcp/brain/")}) == 403
    assert inner.calls == 0
    assert all(r["outcome"].startswith("identity:") for r in _audits(caplog))


async def test_no_proof_rollout_passes_required_rejects(caplog):
    _, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, _ = _app(_settings())
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, token) == 200
    assert _audits(caplog)[0]["identity"] == "unverified"
    app, inner = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    assert await _post(app, token) == 403
    assert inner.calls == 0


async def test_unbound_grant_rollout_passes_required_rejects():
    token = _runner_token(None)
    assert await _post(_app(_settings())[0], token) == 200
    assert await _post(_app(_settings(AGENT_IDENTITY_REQUIRED="true"))[0], token) == 403


async def test_grant_on_open_endpoint_is_still_checked():
    # No static key and OAuth off: the endpoint is open, but a presented grant
    # still binds its caller.
    key, jwk = _device()
    other_key, other_jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, inner = _app(_settings(), api_key=None, oauth=False)
    assert await _post(app, token, **{ai.PROOF_HEADER: _proof(other_key, other_jwk, token)}) == 403
    assert inner.calls == 0


async def test_static_key_is_not_subject_to_agent_identity(caplog):
    # The backend's own loopback client: no grant, no identity, no audit line,
    # even with enforcement on.
    app, inner = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    with caplog.at_level(logging.INFO, logger="app.api.app"):
        assert await _post(app, STATIC) == 200
    assert inner.calls == 1 and _audits(caplog) == []


async def test_static_key_does_not_open_a_way_around_the_check():
    # A grant is never accepted as the static key, and the static key carries
    # no grant: an agent holding only its grant is always checked.
    _, jwk = _device()
    token = _runner_token(ai.jwk_thumbprint(jwk))
    app, _ = _app(_settings(AGENT_IDENTITY_REQUIRED="true"))
    assert await _post(app, token) == 403
    assert await _post(app, f"{STATIC}x") == 401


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
        token = mint_grant(DatasourceGrant(run_id="run-1", grants={"crm": ["list"]}, cnf=cnf), KEY)
        s = _settings(AGENT_IDENTITY_REQUIRED="true", AGENT_IMAGE_DIGEST_ALLOWLIST='["sha256:good"]')
        app, _ = _app(s)
        assert await _post(app, token, **{ai.POD_TOKEN_HEADER: "pod-token"}) == 200
        assert await _post(app, token) == 403
    finally:
        ai.set_pod_verifier(None)


class _Runner:
    id = "rnr-1"
    device_key_thumbprint = "thumb-1"


def test_bind_agent_grants_binds_both_and_keeps_scope_and_expiry():
    ds = mint_grant(DatasourceGrant(run_id="run-1", agent_id="a", grants={"crm": ["list"]}), KEY)
    br = mint_brain_grant(BrainGrant(run_id="run-1", access="read"), BRAIN_KEY)
    config = {"mcp_servers": [
        {"name": DATASOURCES_MCP_NAME, "api_key": ds},
        {"name": BRAIN_MCP_NAME, "api_key": br},
        {"name": "other", "url": "u"},
    ]}
    bound = bind_agent_grants(config, settings=_settings(), cnf=runner_binding(_Runner()))
    want = {"kind": "runner", "runners": {"rnr-1": "thumb-1"}}
    before, after = verify_grant(ds, KEY), verify_grant(bound["mcp_servers"][0]["api_key"], KEY)
    assert after.cnf == want and after.grants == {"crm": ["list"]} and after.expires_at == before.expires_at
    assert verify_brain_grant(bound["mcp_servers"][1]["api_key"], BRAIN_KEY).cnf == want
    assert bound["mcp_servers"][2] == {"name": "other", "url": "u"}
    assert bind_agent_grants(config, settings=_settings(), cnf=None) is config


def test_bind_agent_grants_withholds_an_invalid_datasource_grant():
    forged = _runner_token(None)[:-4] + "AAAA"
    config = {"mcp_servers": [{"name": DATASOURCES_MCP_NAME, "api_key": forged}]}
    bound = bind_agent_grants(config, settings=_settings(), cnf={"kind": "pod", "namespace": "n", "release": "r"})
    assert bound["mcp_servers"] == []
