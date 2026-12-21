"""Credential broker: grants, agent identity, MCP/LLM proxies, GitHub App, runner keys."""
from __future__ import annotations

import base64
import hashlib
import json
import time
import uuid

import httpx
import jwt
import pytest
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, padding, rsa
from cryptography.hazmat.primitives.asymmetric.utils import Prehashed
from mcp import types

import app.core.config as cfg
from app.api import broker
from app.application.agent_broker import (
    GRANT_PLACEHOLDER,
    materialize_grant,
    runner_binding,
    strip_raw_credentials,
)
from app.core.config import Settings
from app.domain.models.agent_addon import MCPAddon
from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.auth import agent_grant as ag
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.gcp import rest as gcp_rest
from app.infrastructure.integrations.github_app import GitHubAppTokenProvider
from app.steps.agent_executor import _build_agent_config

HMAC = "test-grant-key-0123456789abcdef-0123456789"

MCP = json.dumps([
    {"name": "github", "transport": "streamable_http", "url": "https://gh.example/mcp", "auth": "github_app",
     "allowed_tools": ["get_*", "create_pull_request"]},
    {"name": "tracker", "transport": "streamable_http", "url": "https://tr.example/mcp", "api_key_env": "TRACKER_TOKEN"},
    {"name": "jira", "transport": "stdio", "command": "uvx", "args": ["mcp-atlassian"],
     "env_from_config": {"JIRA_API_TOKEN": "JIRA_TOKEN"}},
    {"name": "public", "transport": "streamable_http", "url": "https://pub.example/mcp", "auth": "none"},
])
LLM = json.dumps([
    {"name": "anthropic", "base_url": "https://api.anthropic.com", "default_model": "claude-x",
     "allowed_models": ["claude-*"]},
])


def _settings(**kw) -> Settings:
    base = dict(
        MCP_INTEGRATIONS=MCP, LLM_INTEGRATIONS=LLM, BASE_URL="https://carrier.example",
        AGENT_CALLBACK_URL="http://carrier.svc:8000", MCP_BROKER_ENABLED="true",
        AGENT_GRANT_SIGNING_KEY=HMAC,
    )
    base.update(kw)
    return Settings(**base)


@pytest.fixture(autouse=True)
def _fresh(monkeypatch):
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-real-anthropic")
    monkeypatch.setenv("TRACKER_TOKEN", "tr-real")
    monkeypatch.setenv("JIRA_TOKEN", "jira-real")
    ag.set_revocations(ag.GrantRevocations())
    yield


def _use(monkeypatch, s):
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(broker, "get_settings", lambda: s)


# ── grants ───────────────────────────────────────────────────────────────


async def test_grant_round_trip_cap_and_revocation():
    s = _settings(AGENT_GRANT_MAX_TTL_SECONDS="60")
    g = ag.AgentGrant(run_id="r1", scope="r1_s_0", agent_id="a", mcp={"github": ["get_*"]})
    tok = await ag.mint_agent_grant(g, s, ttl_seconds=10_000)
    assert ag.looks_like_grant(tok)
    back = await ag.verify_agent_grant(tok, s)
    assert back.exp - back.iat == 60  # capped
    assert back.tool_allowed("github", "get_file") and not back.tool_allowed("github", "push")
    with pytest.raises(ag.GrantError):
        await ag.verify_agent_grant(tok, s, now=back.exp + 1)
    await ag.revoke_scope("r1_s_0")
    with pytest.raises(ag.GrantError, match="revoked"):
        await ag.verify_agent_grant(tok, s)


async def test_run_revocation_and_foreign_tokens():
    s = _settings()
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r2", scope="x"), s)
    await ag.revoke_run("r2")
    with pytest.raises(ag.GrantError):
        await ag.verify_agent_grant(tok, s)
    forged = jwt.encode({"iss": "carrier", "exp": int(time.time()) + 60, "iat": 0, "jti": "j"}, "other-key",
                        algorithm="HS256", headers={"typ": ag.GRANT_TYP})
    with pytest.raises(ag.GrantError):
        await ag.verify_agent_grant(forged, s)
    plain = jwt.encode({"iss": "carrier", "exp": int(time.time()) + 60, "iat": 0, "jti": "j"}, HMAC, algorithm="HS256")
    with pytest.raises(ag.GrantError):
        await ag.verify_agent_grant(plain, s)


class FakeKms:
    def __init__(self):
        self.ec = ec.generate_private_key(ec.SECP256R1())
        self.rsa = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        self.signed: list[bytes] = []

    def asymmetric_sign_sha256(self, key_version, digest):
        self.signed.append(digest)
        if "github" in key_version:
            return self.rsa.sign(digest, padding.PKCS1v15(), Prehashed(hashes.SHA256()))
        return self.ec.sign(digest, ec.ECDSA(Prehashed(hashes.SHA256())))

    def public_key_pem(self, key_version):
        return self.ec.public_key().public_bytes(
            serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo).decode()


async def test_kms_es256_grant(monkeypatch):
    kms = FakeKms()
    monkeypatch.setattr(gcp_rest, "get_gcp_client", lambda: kms)
    s = _settings(AGENT_GRANT_SIGNING_KEY="", AGENT_GRANT_KMS_KEY_VERSION="projects/p/locations/l/keyRings/r/cryptoKeys/agent-grants/cryptoKeyVersions/1")
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r"), s)
    assert jwt.get_unverified_header(tok)["alg"] == "ES256"
    assert (await ag.verify_agent_grant(tok, s)).run_id == "r"
    # A HS256 token "signed" with the public key must not pass (alg confusion).
    bad = jwt.encode({"iss": "carrier", "exp": int(time.time()) + 60, "iat": 0, "jti": "j"}, "x",
                     algorithm="HS256", headers={"typ": ag.GRANT_TYP})
    with pytest.raises(ag.GrantError):
        await ag.verify_agent_grant(bad, s)


# ── GitHub App ───────────────────────────────────────────────────────────


async def test_github_app_jwt_is_kms_signed_and_token_cached():
    kms = FakeKms()
    calls = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.method == "GET":
            # The installation's own permissions (requested ones are clipped
            # to them); this installation does not say.
            return httpx.Response(404)
        calls.append(request)
        return httpx.Response(201, json={"token": "ghs_installation", "expires_at": "2099-01-01T00:00:00Z"})

    async def signer(key_version, digest):
        return kms.asymmetric_sign_sha256(key_version, digest)

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    p = GitHubAppTokenProvider("123", "456", "projects/x/cryptoKeys/github-app/cryptoKeyVersions/1",
                               signer=signer, http=http)
    t1 = await p.installation_token(repositories=["org/repo-a"], permissions={"contents": "read"})
    t2 = await p.installation_token(repositories=["org/repo-a"], permissions={"contents": "read"})
    assert t1 == t2 == "ghs_installation" and len(calls) == 1
    req = calls[0]
    assert req.url.path == "/app/installations/456/access_tokens"
    assert json.loads(req.content) == {"repositories": ["repo-a"], "permissions": {"contents": "read"}}
    app_jwt = req.headers["authorization"].split(" ", 1)[1]
    claims = jwt.decode(app_jwt, kms.rsa.public_key(), algorithms=["RS256"])
    assert claims["iss"] == "123" and claims["exp"] - claims["iat"] <= 600
    await p.installation_token()  # different scope: a new token
    assert len(calls) == 2


async def test_github_app_error_carries_no_body():
    async def signer(k, d):
        return b"sig"

    http = httpx.AsyncClient(transport=httpx.MockTransport(lambda r: httpx.Response(401, text="secret detail")))
    p = GitHubAppTokenProvider("1", "2", "k", signer=signer, http=http)
    with pytest.raises(Exception) as exc:
        await p.installation_token()
    assert "secret detail" not in str(exc.value)


# ── agent identity ───────────────────────────────────────────────────────


class FakeK8s:
    def __init__(self, uid="uid-1", release="agent-a-run12345", image="sha256:good", authenticated=True):
        self.uid, self.release, self.image, self.authenticated = uid, release, image, authenticated

    def token_review(self, token, audience):
        return {"authenticated": self.authenticated, "audiences": [audience],
                "username": "system:serviceaccount:agents:default",
                "extra": {"authentication.kubernetes.io/pod-name": ["agent-a-run12345-0"],
                          "authentication.kubernetes.io/pod-uid": ["uid-1"]}}

    def read_pod(self, namespace, name):
        return {"uid": self.uid, "labels": {ai.RELEASE_LABEL: self.release}, "phase": "Running",
                "image_ids": [f"ghcr.io/x/agent@{self.image}"]}


CNF_POD = {"kind": "pod", "namespace": "agents", "release": "agent-a-run12345"}


async def test_pod_identity_accepts_the_pod_carrier_created():
    s = _settings(AGENT_IMAGE_DIGEST_ALLOWLIST='["sha256:good"]')
    ident = await ai.PodIdentityVerifier(FakeK8s()).verify("tok", CNF_POD, s)
    assert ident.name == "agent-a-run12345-0"


@pytest.mark.parametrize("fake,match", [
    (FakeK8s(uid="uid-other"), "UID"),
    (FakeK8s(release="agent-other-run"), "not the one"),
    (FakeK8s(image="sha256:evil"), "allow-listed"),
    (FakeK8s(authenticated=False), "not authenticated"),
])
async def test_pod_identity_rejects_impostors(fake, match):
    s = _settings(AGENT_IMAGE_DIGEST_ALLOWLIST='["sha256:good"]')
    with pytest.raises(ai.IdentityError, match=match):
        await ai.PodIdentityVerifier(fake).verify("tok", CNF_POD, s)


async def test_pod_identity_wrong_namespace():
    with pytest.raises(ai.IdentityError, match="namespace"):
        await ai.PodIdentityVerifier(FakeK8s()).verify("tok", {**CNF_POD, "namespace": "other"}, _settings())


def _device():
    key = ec.generate_private_key(ec.SECP256R1())
    jwk = json.loads(jwt.algorithms.ECAlgorithm.to_jwk(key.public_key()))
    return key, {k: jwk[k] for k in ("kty", "crv", "x", "y")}


def _proof(key, jwk, grant, method="POST", url="https://carrier.example/mcp/proxy/github", jti=None, iat=None):
    ath = base64.urlsafe_b64encode(hashlib.sha256(grant.encode()).digest()).decode().rstrip("=")
    return jwt.encode({"htm": method, "htu": url, "iat": iat or int(time.time()), "jti": jti or uuid.uuid4().hex,
                       "ath": ath}, key, algorithm="ES256", headers={"typ": ai.PROOF_TYP, "jwk": jwk})


def test_runner_proof():
    key, jwk = _device()
    thumb = ai.jwk_thumbprint(jwk)
    replay = ai.ProofReplayCache()
    url = "https://carrier.example/mcp/proxy/github"
    p = _proof(key, jwk, "GRANT", jti="j1")
    assert ai.verify_runner_proof(p, "GRANT", {thumb}, method="POST", url=url, max_age=60, replay=replay) == thumb
    with pytest.raises(ai.IdentityError, match="replayed"):
        ai.verify_runner_proof(p, "GRANT", {thumb}, method="POST", url=url, max_age=60, replay=replay)
    with pytest.raises(ai.IdentityError, match="another grant"):
        ai.verify_runner_proof(_proof(key, jwk, "OTHER"), "GRANT", {thumb}, method="POST", url=url, max_age=60, replay=replay)
    other_key, other_jwk = _device()
    with pytest.raises(ai.IdentityError, match="bound to"):
        ai.verify_runner_proof(_proof(other_key, other_jwk, "GRANT"), "GRANT", {thumb}, method="POST", url=url,
                               max_age=60, replay=replay)
    with pytest.raises(ai.IdentityError, match="stale"):
        ai.verify_runner_proof(_proof(key, jwk, "GRANT", iat=int(time.time()) - 3600), "GRANT", {thumb},
                               method="POST", url=url, max_age=60, replay=replay)
    with pytest.raises(ai.IdentityError, match="another URL"):
        ai.verify_runner_proof(_proof(key, jwk, "GRANT"), "GRANT", {thumb}, method="POST",
                               url="https://carrier.example/llm-proxy/x", max_age=60, replay=replay)


def test_device_key_must_be_public_p256():
    key, jwk = _device()
    priv = json.loads(jwt.algorithms.ECAlgorithm.to_jwk(key))
    with pytest.raises(ai.IdentityError):
        ai.normalize_public_jwk(priv)
    with pytest.raises(ai.IdentityError):
        ai.normalize_public_jwk({"kty": "RSA", "n": "x", "e": "AQAB"})
    assert ai.normalize_public_jwk(jwk) == jwk


async def test_check_sender_rollout_and_required():
    g = ag.AgentGrant(cnf={"kind": "runner", "runners": {"rnr-1": "thumb"}})
    assert await ai.check_sender(g, "t", {}, method="POST", url="u", settings=_settings()) == "unverified"
    with pytest.raises(ai.IdentityError):
        await ai.check_sender(g, "t", {}, method="POST", url="u", settings=_settings(AGENT_IDENTITY_REQUIRED="true"))
    with pytest.raises(ai.IdentityError):
        await ai.check_sender(ag.AgentGrant(), "t", {}, method="POST", url="u",
                              settings=_settings(AGENT_IDENTITY_REQUIRED="true"))
    # A presented proof is checked even in rollout mode.
    with pytest.raises(ai.IdentityError):
        await ai.check_sender(g, "t", {ai.PROOF_HEADER: "garbage"}, method="POST", url="u", settings=_settings())


async def test_check_sender_pod(monkeypatch):
    ai.set_pod_verifier(ai.PodIdentityVerifier(FakeK8s()))
    try:
        g = ag.AgentGrant(cnf=CNF_POD)
        s = _settings(AGENT_IDENTITY_REQUIRED="true")
        label = await ai.check_sender(g, "t", {ai.POD_TOKEN_HEADER: "pod-token"}, method="POST", url="u", settings=s)
        assert label.startswith("pod:agents/")
    finally:
        ai.set_pod_verifier(None)


# ── agent config in broker mode ──────────────────────────────────────────


def _agent():
    return AgentDefinition(id="dev", name="Dev", default_runtime="k8s",
                           addons=[MCPAddon(servers={"github": True, "tracker": True, "jira": True, "public": True})])


def test_broker_mode_hands_out_no_credentials(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    blob = json.dumps(conf)
    for secret in ("sk-real-anthropic", "tr-real", "jira-real"):
        assert secret not in blob
    by_name = {e["name"]: e for e in conf["mcp_servers"]}
    assert by_name["github"]["url"].endswith("/mcp/proxy/github") and by_name["github"]["brokered"]
    assert by_name["jira"]["transport"] == "streamable_http"  # carrier runs the stdio server
    assert "api_key" not in by_name["public"]                 # credential-free: direct
    spec = conf["_broker"]
    assert spec["mcp"]["github"] == ["get_*", "create_pull_request"]
    assert spec["llm"] == {"anthropic": ["claude-*"]}
    assert conf["credentials"]["ANTHROPIC_API_KEY"] == GRANT_PLACEHOLDER


def test_broker_off_keeps_previous_behaviour(monkeypatch):
    s = _settings(MCP_BROKER_ENABLED="false")
    _use(monkeypatch, s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    names = {e["name"] for e in conf["mcp_servers"]}
    assert "github" not in names  # a GitHub App server needs the broker
    tracker = next(e for e in conf["mcp_servers"] if e["name"] == "tracker")
    assert tracker["api_key"] == "tr-real"
    assert conf["credentials"]["ANTHROPIC_API_KEY"] == "sk-real-anthropic"
    assert "_broker" not in conf


async def test_materialize_binds_and_fills(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    out = await materialize_grant(conf, settings=s, agent_id="dev", run_id="run-1", scope="run-1_s_0",
                                  workflow_id="wf", base_url="http://carrier.svc:8000/",
                                  cnf={"kind": "pod", "namespace": "agents", "release": "agent-dev-run-1"})
    assert "_broker" not in out
    blob = json.dumps(out)
    assert GRANT_PLACEHOLDER not in blob and "__CARRIER_BROKER_BASE__" not in blob
    gh = next(e for e in out["mcp_servers"] if e["name"] == "github")
    assert gh["url"] == "http://carrier.svc:8000/mcp/proxy/github"
    grant = await ag.verify_agent_grant(gh["api_key"], s)
    assert grant.cnf["release"] == "agent-dev-run-1" and grant.scope == "run-1_s_0"
    assert out["credentials"]["ANTHROPIC_BASE_URL"] == "http://carrier.svc:8000/llm-proxy/anthropic"


async def test_materialize_without_key_withholds(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    s2 = _settings(AGENT_GRANT_SIGNING_KEY="")
    out = await materialize_grant(conf, settings=s2, agent_id="dev", run_id="r", scope="x", workflow_id=None,
                                  base_url="http://c", cnf=None)
    assert not [e for e in out["mcp_servers"] if e.get("brokered")]
    assert "ANTHROPIC_API_KEY" not in out["credentials"]


def test_runner_gets_no_raw_mcp_tokens():
    servers = [
        {"name": "tracker", "url": "u", "api_key": "tr-real"},
        {"name": "datasources", "url": "u", "api_key": "dsg1.x"},
        {"name": "github", "url": "u", "api_key": "grant", "brokered": True},
        {"name": "local", "transport": "stdio", "command": ["x"]},
    ]
    kept, dropped = strip_raw_credentials(servers)
    assert dropped == ["tracker"] and [s["name"] for s in kept] == ["datasources", "github", "local"]


def test_runner_binding():
    class R:
        id = "rnr-1"
        device_key_thumbprint = "th"

    assert runner_binding(R()) == {"kind": "runner", "runners": {"rnr-1": "th"}}


# ── MCP proxy ────────────────────────────────────────────────────────────


class FakePool:
    def __init__(self):
        self.calls = []

    async def list_tools(self, intg, grant, settings):
        schema = {"type": "object"}
        return [types.Tool(name=n, inputSchema=schema) for n in ("get_file", "push_files", "create_pull_request")]

    async def call_tool(self, intg, grant, settings, name, arguments):
        self.calls.append((intg.name, name, arguments))
        return types.CallToolResult(content=[types.TextContent(type="text", text="ok")])


async def test_proxy_server_filters_and_audits(monkeypatch, caplog):
    s = _settings()
    _use(monkeypatch, s)
    pool = FakePool()
    server = broker.build_proxy_server(pool)
    intg = broker._integration("github", s)
    grant = ag.AgentGrant(run_id="r", agent_id="dev", mcp={"github": ["*"]})
    token = broker._ctx.set({"grant": grant, "intg": intg, "identity": "pod:x", "settings": s})
    try:
        listed = await server.request_handlers[types.ListToolsRequest](types.ListToolsRequest(method="tools/list"))
        names = [t.name for t in listed.root.tools]
        assert names == ["get_file", "create_pull_request"]  # integration allow-list applies
        call = types.CallToolRequest(method="tools/call", params=types.CallToolRequestParams(name="push_files", arguments={}))
        denied = await server.request_handlers[types.CallToolRequest](call)
        assert denied.root.isError and pool.calls == []
        with caplog.at_level("INFO", logger="app.api.broker"):
            call = types.CallToolRequest(method="tools/call",
                                         params=types.CallToolRequestParams(name="get_file", arguments={"path": "SECRETARG"}))
            ok = await server.request_handlers[types.CallToolRequest](call)
        assert not ok.root.isError and pool.calls == [("github", "get_file", {"path": "SECRETARG"})]
        line = next(r.getMessage() for r in caplog.records if "broker_audit" in r.getMessage())
        assert '"item": "get_file"' in line and '"run_id": "r"' in line and "SECRETARG" not in line
    finally:
        broker._ctx.reset(token)


class _Manager:
    def __init__(self):
        self.seen = []

    async def handle_request(self, scope, receive, send):
        self.seen.append(broker._ctx.get())
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})


async def _asgi(app, path, headers):
    sent = []

    async def receive():
        return {"type": "http.request", "body": b"", "more_body": False}

    async def send(m):
        sent.append(m)

    scope = {"type": "http", "method": "POST", "path": f"/mcp{path}", "root_path": "/mcp", "scheme": "http",
             "headers": [(k.encode(), v.encode()) for k, v in headers.items()] + [(b"host", b"carrier.svc")]}
    await app(scope, receive, send)
    return sent[0]["status"]


async def test_proxy_gate(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    mgr = _Manager()
    app = broker.McpProxyApp(mgr, settings_getter=lambda: s)
    assert await _asgi(app, "/proxy/github", {}) == 401
    assert await _asgi(app, "/proxy/github", {"authorization": "Bearer tr-real"}) == 401
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r", mcp={"tracker": ["*"]}), s)
    assert await _asgi(app, "/proxy/github", {"authorization": f"Bearer {tok}"}) == 403  # not granted
    assert await _asgi(app, "/proxy/public", {"authorization": f"Bearer {tok}"}) == 403  # not brokered
    assert await _asgi(app, "/proxy/tracker", {"authorization": f"Bearer {tok}"}) == 200
    assert mgr.seen[-1]["intg"].name == "tracker"
    s_req = _settings(AGENT_IDENTITY_REQUIRED="true")
    app2 = broker.McpProxyApp(mgr, settings_getter=lambda: s_req)
    assert await _asgi(app2, "/proxy/tracker", {"authorization": f"Bearer {tok}"}) == 403  # unbound grant


def test_stdio_env_is_minimal(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-real-anthropic")
    env = broker.stdio_env(broker._integration("jira", s), s)
    assert env["JIRA_API_TOKEN"] == "jira-real" and "ANTHROPIC_API_KEY" not in env


# ── LLM proxy ────────────────────────────────────────────────────────────


def test_upstream_url():
    assert broker.upstream_url("https://api.anthropic.com", "v1/messages") == "https://api.anthropic.com/v1/messages"
    assert broker.upstream_url("https://openrouter.ai/api/v1", "v1/chat/completions") == "https://openrouter.ai/api/v1/chat/completions"
    assert broker.upstream_url("https://openrouter.ai/api/v1", "chat/completions") == "https://openrouter.ai/api/v1/chat/completions"


async def test_llm_proxy(monkeypatch):
    from starlette.applications import Starlette
    from starlette.routing import Route

    s = _settings()
    _use(monkeypatch, s)
    upstream = []

    def handler(request: httpx.Request) -> httpx.Response:
        upstream.append(request)
        return httpx.Response(200, json={"id": "msg", "content": []})

    real_client = httpx.AsyncClient
    monkeypatch.setattr(broker.httpx, "AsyncClient",
                        lambda **kw: real_client(transport=httpx.MockTransport(handler)))
    app = Starlette(routes=[Route("/llm-proxy/{provider}/{path:path}", broker.llm_proxy, methods=["GET", "POST"])])
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r", llm={"anthropic": ["claude-*"]}), s)
    transport = httpx.ASGITransport(app=app)
    async with real_client(transport=transport, base_url="http://carrier") as c:
        r = await c.post("/llm-proxy/anthropic/v1/messages", headers={"x-api-key": tok, "anthropic-version": "2023-06-01"},
                         json={"model": "claude-x", "messages": []})
        assert r.status_code == 200
        r = await c.post("/llm-proxy/anthropic/v1/messages", headers={"x-api-key": tok},
                         json={"model": "gpt-4o", "messages": []})
        assert r.status_code == 403
        r = await c.post("/llm-proxy/anthropic/v1/messages", headers={"x-api-key": "sk-guess"},
                         json={"model": "claude-x"})
        assert r.status_code == 401
        r = await c.post("/llm-proxy/openai/v1/chat/completions", headers={"authorization": f"Bearer {tok}"},
                         json={"model": "claude-x"})
        assert r.status_code == 403
    assert len(upstream) == 1
    sent = upstream[0]
    assert str(sent.url) == "https://api.anthropic.com/v1/messages"
    assert sent.headers["x-api-key"] == "sk-real-anthropic"
    assert tok not in json.dumps(dict(sent.headers))


# ── runners: device key, enrollment gate ─────────────────────────────────


class _Backend:
    def __init__(self):
        self.updates = []

    async def update_runner(self, rid, fields):
        self.updates.append((rid, fields))


async def test_device_key_rotation_needs_old_key():
    from app.application.runners import EnrollmentError, set_device_key
    from app.domain.models.runner import Runner

    backend = _Backend()
    key1, jwk1 = _device()
    key2, jwk2 = _device()
    r = Runner(id="rnr-1")
    thumb1 = await set_device_key(backend, r, jwk1, proof=None, url="https://c/api/runners/self/device-key",
                                  runner_token="rnr-1.secret", max_age=60)
    r.device_key_thumbprint = thumb1
    with pytest.raises(EnrollmentError):
        await set_device_key(backend, r, jwk2, proof=None, url="https://c/api/runners/self/device-key",
                             runner_token="rnr-1.secret", max_age=60)
    url = "https://c/api/runners/self/device-key"
    proof = _proof(key1, jwk1, "rnr-1.secret", method="PUT", url=url)
    thumb2 = await set_device_key(backend, r, jwk2, proof=proof, url=url, runner_token="rnr-1.secret", max_age=60)
    assert thumb2 == ai.jwk_thumbprint(jwk2) and len(backend.updates) == 2


def test_enroll_defaults_to_admin(monkeypatch):
    from fastapi import HTTPException

    from app.api.routes import runners as routes
    from app.infrastructure.auth.authorization import (
        Permission,
        reset_current_permissions,
        set_current_permissions,
    )

    monkeypatch.setattr(routes, "get_settings", lambda: _settings(AUTH_ENFORCE_PERMISSIONS="true"))
    t = set_current_permissions(frozenset({Permission.READ, Permission.WRITE}))
    try:
        with pytest.raises(HTTPException):
            routes._require_enroller()
    finally:
        reset_current_permissions(t)
    monkeypatch.setattr(routes, "get_settings", lambda: _settings(ACP_RUNNER_ENROLL_ROLES=["*"]))
    t = set_current_permissions(frozenset({Permission.READ, Permission.WRITE}))
    try:
        routes._require_enroller()
    finally:
        reset_current_permissions(t)


# ── read-only git credentials ────────────────────────────────────────────

MCP_GIT = json.dumps([
    {"name": "github", "transport": "streamable_http", "url": "https://gh.example/mcp", "auth": "github_app",
     "allowed_tools": ["get_*"], "git_read": True},
    {"name": "github-nogit", "transport": "streamable_http", "url": "https://gh2.example/mcp", "auth": "github_app"},
])
GIT_URL = "http://carrier.svc/mcp/proxy/github/git-credentials"


class FakeAppTokens:
    def __init__(self, fail: bool = False):
        self.calls = []
        self.fail = fail

    async def installation_token(self, repositories=None, permissions=None):
        self.calls.append((repositories, permissions))
        if self.fail:
            raise RuntimeError("github said no: secret detail")
        return "ghs_readonly_unit_test_token"


async def _asgi_full(app, path, headers, method="POST"):
    sent = []

    async def receive():
        return {"type": "http.request", "body": b"", "more_body": False}

    async def send(m):
        sent.append(m)

    scope = {"type": "http", "method": method, "path": f"/mcp{path}", "root_path": "/mcp", "scheme": "http",
             "headers": [(k.encode(), v.encode()) for k, v in headers.items()] + [(b"host", b"carrier.svc")]}
    await app(scope, receive, send)
    start = sent[0]
    body = b"".join(m.get("body", b"") for m in sent[1:])
    return start["status"], dict(start.get("headers") or []), body


async def _git_setup(monkeypatch, *, required="false", fail=False, repos=("acme/backend",), server="github"):
    from app.infrastructure.integrations import github_app

    s = _settings(MCP_INTEGRATIONS=MCP_GIT, AGENT_IDENTITY_REQUIRED=required)
    _use(monkeypatch, s)
    tokens = FakeAppTokens(fail=fail)
    monkeypatch.setattr(github_app, "github_app_tokens", lambda settings: tokens)
    key, jwk = _device()
    opts = {server: {"repositories": list(repos)}} if repos else {}
    grant = await ag.mint_agent_grant(ag.AgentGrant(
        run_id="r", scope="r_s_0", agent_id="dev", mcp={server: ["get_*"]}, mcp_opts=opts,
        cnf={"kind": "runner", "runners": {"rnr-1": ai.jwk_thumbprint(jwk)}}), s)
    app = broker.McpProxyApp(_Manager(), settings_getter=lambda: s)
    return app, tokens, key, jwk, grant


async def test_git_credentials_read_only_for_listed_repos(monkeypatch, caplog):
    app, tokens, key, jwk, grant = await _git_setup(monkeypatch)
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=GIT_URL)}
    with caplog.at_level("INFO", logger="app.api.broker"):
        status, resp_headers, body = await _asgi_full(app, "/proxy/github/git-credentials", headers)
    assert status == 200
    assert body == b"username=x-access-token\npassword=ghs_readonly_unit_test_token\n"
    # Not a textual type, so the secret-masking middleware leaves it alone; never cached.
    assert resp_headers[b"content-type"] == b"application/x-git-credentials"
    assert resp_headers[b"cache-control"] == b"no-store"
    assert tokens.calls == [(["acme/backend"], {"contents": "read"})]
    line = next(r.getMessage() for r in caplog.records if '"kind": "git"' in r.getMessage())
    assert '"outcome": "ok"' in line and "runner:rnr-1" in line and "ghs_" not in line


async def test_git_credentials_need_a_proven_sender(monkeypatch):
    # Even with AGENT_IDENTITY_REQUIRED off, a bare grant gets no token.
    app, tokens, key, jwk, grant = await _git_setup(monkeypatch)
    status, _, body = await _asgi_full(app, "/proxy/github/git-credentials", {"authorization": f"Bearer {grant}"})
    assert status == 403 and b"ghs_" not in body and tokens.calls == []
    # A proof made with another key, or for another URL, is refused.
    other_key, other_jwk = _device()
    for proof in (_proof(other_key, other_jwk, grant, url=GIT_URL),
                  _proof(key, jwk, grant, url="http://carrier.svc/mcp/proxy/github")):
        status, _, _ = await _asgi_full(app, "/proxy/github/git-credentials",
                                        {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: proof})
        assert status == 403
    assert tokens.calls == []


async def test_git_credentials_refusals(monkeypatch):
    # No grant at all, or something that is not a grant.
    app, tokens, key, jwk, grant = await _git_setup(monkeypatch)
    assert (await _asgi_full(app, "/proxy/github/git-credentials", {}))[0] == 401
    assert (await _asgi_full(app, "/proxy/github/git-credentials", {"authorization": "Bearer ghp_x"}))[0] == 401
    # GET is not served (no caching proxies, no links).
    assert (await _asgi_full(app, "/proxy/github/git-credentials", {"authorization": f"Bearer {grant}"},
                             method="GET"))[0] == 405
    # A revoked grant (the step ended).
    await ag.revoke_scope("r_s_0")
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=GIT_URL)}
    assert (await _asgi_full(app, "/proxy/github/git-credentials", headers))[0] == 401
    assert tokens.calls == []


async def test_git_credentials_need_repositories_and_opt_in(monkeypatch):
    app, tokens, key, jwk, grant = await _git_setup(monkeypatch, repos=())
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=GIT_URL)}
    assert (await _asgi_full(app, "/proxy/github/git-credentials", headers))[0] == 403  # installation-wide: never
    app, tokens2, key, jwk, grant = await _git_setup(monkeypatch, server="github-nogit")
    url = "http://carrier.svc/mcp/proxy/github-nogit/git-credentials"
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=url)}
    assert (await _asgi_full(app, "/proxy/github-nogit/git-credentials", headers))[0] == 404  # git_read off
    assert tokens.calls == [] and tokens2.calls == []


async def test_git_credentials_upstream_error_says_nothing(monkeypatch):
    app, tokens, key, jwk, grant = await _git_setup(monkeypatch, fail=True)
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=GIT_URL)}
    status, _, body = await _asgi_full(app, "/proxy/github/git-credentials", headers)
    assert status == 502 and b"secret detail" not in body


def test_git_read_marks_the_entry_only_with_repositories(monkeypatch):
    s = _settings(MCP_INTEGRATIONS=MCP_GIT)
    _use(monkeypatch, s)
    agent = AgentDefinition(id="dev", name="Dev", default_runtime="k8s",
                            addons=[MCPAddon(servers={"github": True, "github-nogit": True})])
    conf = _build_agent_config(agent, s, run_id="run-1", step={"github_repositories": ["acme/backend"]})
    by_name = {e["name"]: e for e in conf["mcp_servers"]}
    assert by_name["github"]["git_credentials"] == {"host": "github.com"}
    assert "git_credentials" not in by_name["github-nogit"]
    assert "acme/backend" in conf["system_prompt"] and "credential helper" in conf["system_prompt"]
    assert conf["_broker"]["mcp_opts"]["github"] == {"repositories": ["acme/backend"]}
    # No repositories listed: no git credentials, and no hint.
    conf = _build_agent_config(agent, s, run_id="run-1", step={})
    by_name = {e["name"]: e for e in conf["mcp_servers"]}
    assert "git_credentials" not in by_name["github"]
    assert "Git access" not in (conf["system_prompt"] or "")


async def test_git_credentials_body_passes_the_masking_middleware():
    from app.api.middleware.secret_mask import SecretMaskingMiddleware
    from app.infrastructure.net.secret_mask import get_secret_masker

    token = "ghs_readonly_unit_test_token_masked"
    get_secret_masker().add(token)
    body = f"username=x-access-token\npassword={token}\n".encode()

    async def inner(scope, receive, send):
        for ctype in (broker.GIT_CREDENTIALS_TYPE, b"application/json"):
            await send({"type": "http.response.start", "status": 200,
                        "headers": [(b"content-type", ctype), (b"content-length", str(len(body)).encode())]})
            await send({"type": "http.response.body", "body": body})

    sent = []

    async def send(m):
        sent.append(m)

    await SecretMaskingMiddleware(inner)({"type": "http", "method": "POST", "path": "/"}, None, send)
    bodies = [m["body"] for m in sent if m["type"] == "http.response.body"]
    assert token.encode() in bodies[0]       # the helper's body is left alone
    assert token.encode() not in bodies[1]   # a JSON body with the same token would be masked


def test_a_resumed_attempt_keeps_the_first_attempts_archive_but_its_own_grants(monkeypatch):
    from app.domain.models.agent_addon import S3Addon

    s = _settings()
    _use(monkeypatch, s)
    agent = AgentDefinition(id="dev", name="Dev", default_runtime="k8s",
                            addons=[S3Addon(bucket="b", path="runs/{workflow_id}")])
    conf = _build_agent_config(agent, s, run_id="run-2", workspace_run_id="run-1")
    assert conf["extra"]["s3_path"] == "runs/run-1"
    assert "run-1" not in json.dumps({k: v for k, v in conf.items() if k != "extra"})
    assert _build_agent_config(agent, s, run_id="run-2")["extra"]["s3_path"] == "runs/run-2"


def test_the_output_protocol_marks_only_required_fields_as_mandatory(monkeypatch):
    s = _settings()
    _use(monkeypatch, s)
    step = {"id": "code", "output_mapping": {"summary": "summary", "head_sha": "head_sha", "delegate": "delegate"},
            "success_criteria": {"required": []}}
    prompt = _build_agent_config(_agent(), s, step=step, run_id="run-1")["system_prompt"]
    assert "MUST include" not in prompt and "- delegate" in prompt and "never fill a field with a placeholder" in prompt
    step["success_criteria"] = {"required": ["summary"]}
    prompt = _build_agent_config(_agent(), s, step=step, run_id="run-1")["system_prompt"]
    assert "MUST include these fields:\n\n- summary" in prompt and "only when they apply" in prompt
    del step["success_criteria"]
    prompt = _build_agent_config(_agent(), s, step=step, run_id="run-1")["system_prompt"]
    assert "MUST include these fields:\n\n- summary\n- head_sha\n- delegate" in prompt
