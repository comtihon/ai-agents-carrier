"""Per-agent, narrowable MCP access levels (app.domain.models.mcp_access).

Covers the intersection rules, backward compatibility of ``servers: {x: true}``,
static step / dynamic step / pool narrowing, the grant's tool layers on the
proxy, the GitHub token minted with the narrowed permissions, git credentials,
validation on save and the preset catalogue.
"""
from __future__ import annotations

import json

import httpx
import jwt
import pytest
from httpx import ASGITransport, AsyncClient
from mcp import types
from pydantic import TypeAdapter, ValidationError

import app.core.config as cfg
from app.api import broker
from app.application.agent_broker import materialize_grant
from app.core.config import Settings
from app.domain.models.agent_addon import AnyAgentAddon, MCPAddon
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.dynamic import DynamicConfig
from app.domain.models.mcp_access import (
    McpAccessLimit,
    McpServerAccess,
    effective_access,
    intersect_permissions,
    validate_mcp_access_steps,
)
from app.infrastructure.auth import agent_grant as ag
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.integrations.github_app import GitHubAppTokenProvider, clip_permissions
from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps
from app.steps.agent_executor import _build_agent_config

HMAC = "test-grant-key-0123456789abcdef-0123456789"

MCP = json.dumps([
    {"name": "github", "transport": "streamable_http", "url": "https://gh.example/mcp", "auth": "github_app",
     "allowed_tools": ["get_*", "list_*", "search_*", "create_pull_request", "create_issue", "add_issue_comment"],
     "git_read": True},
    {"name": "tracker", "transport": "streamable_http", "url": "https://tr.example/mcp", "api_key_env": "TRACKER_TOKEN"},
    {"name": "public", "transport": "streamable_http", "url": "https://pub.example/mcp", "auth": "none"},
])
CEILING = ["get_*", "list_*", "search_*", "create_pull_request", "create_issue", "add_issue_comment"]

READ_ONLY = {
    "preset": "read_only", "tools": ["get_*", "list_*", "search_*", "*_read"],
    "permissions": {"contents": "read", "pull_requests": "read", "issues": "read", "checks": "read",
                    "statuses": "read", "actions": "read", "metadata": "read"},
}
ISSUES = {
    "preset": "issues",
    "tools": ["get_issue*", "list_issue*", "search_issues", "add_issue_comment", "create_issue",
              "update_issue", "get_me"],
    "permissions": {"issues": "write", "metadata": "read"}, "git_read": False,
}


def _settings(**kw) -> Settings:
    base = dict(
        MCP_INTEGRATIONS=MCP, LLM_INTEGRATIONS="[]", BASE_URL="https://carrier.example",
        AGENT_CALLBACK_URL="http://carrier.svc:8000", MCP_BROKER_ENABLED="true",
        AGENT_GRANT_SIGNING_KEY=HMAC,
    )
    base.update(kw)
    return Settings(**base)


@pytest.fixture(autouse=True)
def _fresh(monkeypatch):
    monkeypatch.setenv("TRACKER_TOKEN", "tr-unit-test")
    ag.set_revocations(ag.GrantRevocations())
    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(broker, "get_settings", lambda: s)
    yield s


def _agent(**servers) -> AgentDefinition:
    return AgentDefinition(id="dev", name="Dev", default_runtime="k8s", addons=[MCPAddon(servers=servers)])


def _names(conf) -> set[str]:
    return {e["name"] for e in conf["mcp_servers"]}


# ── model ─────────────────────────────────────────────────────────────────


def test_addon_accepts_bools_and_access_levels():
    addon = TypeAdapter(AnyAgentAddon).validate_python({"type": "mcp", "servers": {
        "github": READ_ONLY, "tracker": True, "public": False, "off": {"enabled": False},
    }})
    assert isinstance(addon, MCPAddon)
    assert addon.enabled_servers() == {"github", "tracker"}
    assert isinstance(addon.access_for("github"), McpServerAccess)
    assert addon.access_for("github").permissions["contents"] == "read"
    assert addon.access_for("tracker") is None and addon.access_for("missing") is None
    # Round-trips as JSON the UI can send back.
    again = MCPAddon.model_validate(addon.model_dump(mode="json"))
    assert again == addon


@pytest.mark.parametrize("bad", [
    {"permissions": {"contents": "admin"}},
    {"permissions": {"contents": "rw"}},
    {"permissions": {"Contents!": "read"}},
    {"preset": "everything"},
])
def test_unknown_levels_are_rejected(bad):
    with pytest.raises(ValidationError):
        MCPAddon(servers={"github": bad})


# ── intersection ──────────────────────────────────────────────────────────


def test_permissions_take_the_lower_level_and_drop_missing_keys():
    a = {"contents": "write", "issues": "write", "pull_requests": "read"}
    b = {"contents": "read", "issues": "write", "checks": "read"}
    assert intersect_permissions(a, b) == {"contents": "read", "issues": "write"}
    assert intersect_permissions(None, b) == b and intersect_permissions(a, None) == a
    assert intersect_permissions(None, None) is None


def test_effective_access_layers():
    agent = McpServerAccess(tools=["get_*", "create_*"], permissions={"contents": "write", "issues": "write"})
    step = McpAccessLimit(tools=["get_*", "list_*"], permissions={"contents": "read", "metadata": "read"})
    eff = effective_access([agent, step])
    assert eff.granted and eff.tool_layers == [["get_*", "create_*"], ["get_*", "list_*"]]
    assert eff.permissions == {"contents": "read"} and eff.git_read


def test_effective_access_denies_and_empties():
    assert not effective_access([McpServerAccess(), None]).granted          # a layer says null
    eff = effective_access([McpAccessLimit(permissions={"issues": "write"}),
                            McpAccessLimit(permissions={"contents": "read"})])
    assert not eff.granted                                                     # nothing left in common
    assert not effective_access([McpAccessLimit(tools=[])]).granted          # no tool left
    assert effective_access([]).granted and effective_access([]).permissions is None


def test_git_read_is_and_of_layers_and_needs_contents():
    assert not effective_access([McpAccessLimit(), McpAccessLimit(git_read=False)]).git_read
    assert not effective_access([McpAccessLimit(permissions={"issues": "write"})]).git_read
    assert effective_access([McpAccessLimit(permissions={"contents": "read"})]).git_read


# ── backward compatibility ────────────────────────────────────────────────


async def test_plain_true_gives_exactly_todays_grant(_fresh):
    s = _fresh
    conf = _build_agent_config(_agent(github=True, tracker=True), s, run_id="r1",
                               step={"github_repositories": ["acme/api"]})
    spec = conf["_broker"]
    assert spec["mcp"] == {"github": CEILING, "tracker": ["*"]}
    assert spec["mcp_opts"] == {"github": {"repositories": ["acme/api"]}}
    assert "mcp_layers" not in spec
    gh = next(e for e in conf["mcp_servers"] if e["name"] == "github")
    assert gh["git_credentials"] == {"host": "github.com"}
    out = await materialize_grant(conf, settings=s, agent_id="dev", run_id="r1", scope="r1_s_0",
                                  workflow_id="wf", base_url="http://c", cnf=None)
    token = next(e for e in out["mcp_servers"] if e["name"] == "github")["api_key"]
    claims = jwt.decode(token, HMAC, algorithms=["HS256"], options={"verify_exp": False})
    assert claims["v"] == 1 and "mcp_layers" not in claims
    grant = await ag.verify_agent_grant(token, s)
    assert grant.tool_allowed("github", "create_pull_request")


def test_full_preset_is_the_same_as_true(_fresh):
    conf_true = _build_agent_config(_agent(github=True), _fresh, run_id="r", step={})
    conf_full = _build_agent_config(_agent(github={"preset": "full"}), _fresh, run_id="r", step={})
    assert conf_true["_broker"] == conf_full["_broker"]


# ── agent level ───────────────────────────────────────────────────────────


def test_read_only_agent_gets_tool_layers_and_narrowed_token(_fresh):
    conf = _build_agent_config(_agent(github=READ_ONLY), _fresh, run_id="r",
                               step={"github_repositories": ["acme/api"]})
    spec = conf["_broker"]
    assert spec["mcp"]["github"] == CEILING
    assert spec["mcp_layers"] == {"github": [READ_ONLY["tools"]]}
    assert spec["mcp_opts"]["github"] == {"repositories": ["acme/api"], "permissions": READ_ONLY["permissions"]}
    gh = next(e for e in conf["mcp_servers"] if e["name"] == "github")
    assert gh["git_credentials"] == {"host": "github.com"}  # contents: read


def test_issues_agent_gets_no_git(_fresh):
    conf = _build_agent_config(_agent(github=ISSUES), _fresh, run_id="r",
                               step={"github_repositories": ["acme/api"]})
    gh = next(e for e in conf["mcp_servers"] if e["name"] == "github")
    assert "git_credentials" not in gh
    assert conf["_broker"]["mcp_opts"]["github"]["git_read"] is False
    assert "Git access" not in (conf["system_prompt"] or "")


def test_empty_permissions_withhold_the_server(_fresh):
    conf = _build_agent_config(_agent(github={"permissions": {}}, tracker=True), _fresh, run_id="r", step={})
    assert _names(conf) == {"tracker"} and "github" not in conf["_broker"]["mcp"]


def test_narrowing_a_direct_server_fails_closed(_fresh):
    conf = _build_agent_config(_agent(public={"tools": ["get_*"]}), _fresh, run_id="r", step={})
    assert "public" not in _names(conf)
    conf = _build_agent_config(_agent(public={"preset": "full"}), _fresh, run_id="r", step={})
    assert "public" in _names(conf)


# ── static step ───────────────────────────────────────────────────────────


def test_static_step_narrows_and_denies(_fresh, caplog):
    step = {"github_repositories": ["acme/api"], "mcp_access": {
        "github": {"tools": ["get_*", "list_*"], "permissions": {"contents": "read", "issues": "read"}},
        "tracker": None,
        "jira": {"tools": ["x"]},  # the agent has no jira: a no-op, logged
    }}
    agent = _agent(github={"permissions": {"contents": "write", "issues": "write", "pull_requests": "write"}},
                   tracker=True)
    with caplog.at_level("INFO", logger="app.steps.agent_executor"):
        conf = _build_agent_config(agent, _fresh, run_id="r", step=step)
    assert _names(conf) == {"github"}
    spec = conf["_broker"]
    assert spec["mcp_layers"] == {"github": [["get_*", "list_*"]]}
    assert spec["mcp_opts"]["github"]["permissions"] == {"contents": "read", "issues": "read"}
    assert any("'jira'" in r.getMessage() and "no effect" in r.getMessage() for r in caplog.records)


def test_static_step_cannot_widen(_fresh):
    step = {"mcp_access": {"github": {"tools": ["*"], "permissions": {"contents": "write", "issues": "write"}}}}
    conf = _build_agent_config(_agent(github=ISSUES), _fresh, run_id="r", step=step)
    spec = conf["_broker"]
    assert spec["mcp_layers"]["github"] == [ISSUES["tools"], ["*"]]
    assert spec["mcp_opts"]["github"]["permissions"] == {"issues": "write"}  # contents dropped, metadata dropped


def test_validate_static_steps():
    ok = [{"id": "a", "type": "langgraph-agent", "agent_id": "x", "mcp_access": {"github": READ_ONLY, "t": None}}]
    assert validate_mcp_access_steps(ok) == []
    bad = [{"id": "a", "type": "claude-agent", "agent_id": "x",
            "mcp_access": {"github": {"permissions": {"contents": "owner"}}}}]
    errors = validate_mcp_access_steps(bad)
    assert errors and "step 'a'" in errors[0] and "mcp_access.github.permissions.contents" in errors[0]
    assert validate_mcp_access_steps([{"id": "a", "type": "claude-agent", "mcp_access": ["github"]}])


# ── dynamic step + pool ───────────────────────────────────────────────────


def test_dynamic_config_carries_limits_and_validates():
    config = DynamicConfig.from_step({
        "id": "d", "type": "dynamic", "mcp_access": {"github": READ_ONLY},
        "agent_pool": [{"agent_id": "qa", "mcp_access": {"github": {"tools": ["get_*"]}}},
                       {"agent_id": "coder"}],
    })
    assert config.mcp_access["github"].permissions["contents"] == "read"
    assert config.pool_entry("qa").mcp_access["github"].tools == ["get_*"]
    errors = validate_dynamic_steps([{"id": "d", "type": "dynamic", "agent_pool": [
        {"agent_id": "qa", "mcp_access": {"github": {"permissions": {"issues": "delete"}}}}]}])
    assert errors and "mcp_access" in errors[0]


def test_dynamic_job_layers_intersect(_fresh):
    step = {"github_repositories": ["acme/api"], "_mcp_access_layers": [
        {"github": {"permissions": {"contents": "write", "pull_requests": "write", "issues": "write"}}},
        {"github": {"tools": ["get_*"], "permissions": {"contents": "read"}, "git_read": True}},
    ]}
    conf = _build_agent_config(_agent(github=True), _fresh, run_id="r", step=step)
    spec = conf["_broker"]
    assert spec["mcp_layers"] == {"github": [["get_*"]]}
    assert spec["mcp_opts"]["github"]["permissions"] == {"contents": "read"}
    step["_mcp_access_layers"].append({"github": None})
    assert "github" not in _names(_build_agent_config(_agent(github=True), _fresh, run_id="r", step=step))


async def test_dynamic_jobs_receive_step_and_pool_limits():
    from tests.test_dynamic_graph import FINISH, STEPS, _job, _meta_llm, _patched, _setup, add
    from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause

    dyn = dict(STEPS[0], automation="auto", mcp_access={"github": READ_ONLY})
    dyn["agent_pool"] = [dict(a) for a in dyn["agent_pool"]]
    dyn["agent_pool"][1]["mcp_access"] = {"github": {"tools": ["get_file_contents"]}, "tracker": None}
    steps = [dyn, STEPS[1]]
    meta = _meta_llm(add(_job("code", "execution", "coder"), _job("research", "planning", "researcher")), FINISH)
    seen: dict[str, object] = {}

    async def fake_execute(step, state, backend, run_id, cb, **kw):
        seen[step["agent_id"]] = step.get("_mcp_access_layers")
        return {"summary": "done", "branch": "b", "findings": "f"}

    runner, run, repo = await _setup(steps)
    p1, p2, p3 = _patched(meta, fake_execute)
    with p1, p2, p3:
        await stream_graph_to_pause(runner, run, repo, {"request": "x"})
    step_layer = {"github": {**McpAccessLimit.model_validate(READ_ONLY).model_dump(mode="json")}}
    assert seen["researcher"] == [step_layer]
    coder = seen["coder"]
    assert coder[0] == step_layer
    assert coder[1]["github"]["tools"] == ["get_file_contents"] and coder[1]["tracker"] is None


# ── grant + proxy ─────────────────────────────────────────────────────────


async def test_grant_layers_round_trip_and_versions(_fresh):
    s = _fresh
    g = ag.AgentGrant(run_id="r", mcp={"github": ["*"]}, mcp_layers={"github": [["get_*", "list_*"], ["get_*"]]})
    tok = await ag.mint_agent_grant(g, s)
    claims = jwt.decode(tok, HMAC, algorithms=["HS256"], options={"verify_exp": False})
    assert claims["v"] == 2
    back = await ag.verify_agent_grant(tok, s)
    assert back.tool_allowed("github", "get_file") and not back.tool_allowed("github", "list_issues")
    # Permissions alone also make it v2 (an old carrier must not ignore them).
    g2 = ag.AgentGrant(mcp={"github": ["*"]}, mcp_opts={"github": {"permissions": {"issues": "read"}}})
    assert g2.with_version().v == 2
    assert ag.AgentGrant(mcp={"github": ["*"]}, mcp_opts={"github": {"repositories": ["a/b"]}}).with_version().v == 1
    # A grant version this carrier does not know is refused.
    forged = jwt.encode({**claims, "v": 3}, HMAC, algorithm="HS256", headers={"typ": ag.GRANT_TYP})
    with pytest.raises(ag.GrantError, match="version"):
        await ag.verify_agent_grant(forged, s)


class FakePool:
    def __init__(self):
        self.calls = []

    async def list_tools(self, intg, grant, settings):
        schema = {"type": "object"}
        return [types.Tool(name=n, inputSchema=schema)
                for n in ("get_file_contents", "list_issues", "create_issue", "create_pull_request", "push_files")]

    async def call_tool(self, intg, grant, settings, name, arguments):
        self.calls.append(name)
        return types.CallToolResult(content=[types.TextContent(type="text", text="ok")])


async def test_proxy_lists_and_calls_only_tools_every_layer_allows(_fresh):
    s = _fresh
    pool = FakePool()
    server = broker.build_proxy_server(pool)
    intg = broker._integration("github", s)
    grant = ag.AgentGrant(run_id="r", mcp={"github": CEILING},
                          mcp_layers={"github": [READ_ONLY["tools"], ["get_*", "list_issues"]]})
    token = broker._ctx.set({"grant": grant, "intg": intg, "identity": "pod:x", "settings": s})
    try:
        listed = await server.request_handlers[types.ListToolsRequest](types.ListToolsRequest(method="tools/list"))
        assert [t.name for t in listed.root.tools] == ["get_file_contents", "list_issues"]
        for name, allowed in (("create_issue", False), ("list_issues", True)):
            call = types.CallToolRequest(method="tools/call",
                                         params=types.CallToolRequestParams(name=name, arguments={}))
            res = await server.request_handlers[types.CallToolRequest](call)
            assert res.root.isError is (not allowed)
        assert pool.calls == ["list_issues"]
    finally:
        broker._ctx.reset(token)


class FakeAppTokens:
    def __init__(self):
        self.calls = []

    async def installation_token(self, repositories=None, permissions=None):
        self.calls.append((repositories, permissions))
        return "ghs_unit_test_token"


async def test_upstream_token_is_minted_with_the_narrowed_permissions(_fresh, monkeypatch):
    from app.infrastructure.integrations import github_app

    tokens = FakeAppTokens()
    monkeypatch.setattr(github_app, "github_app_tokens", lambda settings: tokens)
    conf = _build_agent_config(_agent(github=READ_ONLY), _fresh, run_id="r",
                               step={"github_repositories": ["acme/api"]})
    spec = conf["_broker"]
    grant = ag.AgentGrant(mcp=spec["mcp"], mcp_layers=spec["mcp_layers"], mcp_opts=spec["mcp_opts"])
    headers = await broker.UpstreamPool()._http_headers(broker._integration("github", _fresh), grant, _fresh)
    assert headers == {"Authorization": "Bearer ghs_unit_test_token"}
    assert tokens.calls == [(["acme/api"], READ_ONLY["permissions"])]


def test_clip_permissions_never_widens():
    granted = {"contents": "write", "issues": "read", "metadata": "read"}
    assert clip_permissions({"contents": "read", "issues": "write", "actions": "read"}, granted) == {
        "contents": "read", "issues": "read"}


async def test_provider_clips_to_the_installation_permissions():
    posts = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.method == "GET":
            assert request.url.path == "/app/installations/456"
            return httpx.Response(200, json={"permissions": {"contents": "write", "issues": "write",
                                                             "metadata": "read"}})
        posts.append(json.loads(request.content))
        return httpx.Response(201, json={"token": "ghs_clipped", "expires_at": "2099-01-01T00:00:00Z"})

    async def signer(key_version, digest):
        return b"sig"

    p = GitHubAppTokenProvider("1", "456", "k", signer=signer,
                               http=httpx.AsyncClient(transport=httpx.MockTransport(handler)))
    await p.installation_token(["acme/api"], {"contents": "read", "actions": "read", "issues": "write"})
    assert posts == [{"repositories": ["api"], "permissions": {"contents": "read", "issues": "write"}}]
    from app.infrastructure.integrations.github_app import GitHubAppError

    with pytest.raises(GitHubAppError, match="none of the requested"):
        await p.installation_token(["acme/api"], {"actions": "read"})


# ── git credentials ───────────────────────────────────────────────────────


async def _git(monkeypatch, s, opts):
    from cryptography.hazmat.primitives.asymmetric import ec

    from app.infrastructure.integrations import github_app
    from tests.test_agent_broker import _Manager, _asgi_full, _proof

    tokens = FakeAppTokens()
    monkeypatch.setattr(github_app, "github_app_tokens", lambda settings: tokens)
    key = ec.generate_private_key(ec.SECP256R1())
    jwk_full = json.loads(jwt.algorithms.ECAlgorithm.to_jwk(key.public_key()))
    jwk = {k: jwk_full[k] for k in ("kty", "crv", "x", "y")}
    grant = await ag.mint_agent_grant(ag.AgentGrant(
        run_id="r", scope="r_s_0", agent_id="dev", mcp={"github": ["get_*"]}, mcp_opts={"github": opts},
        cnf={"kind": "runner", "runners": {"rnr-1": ai.jwk_thumbprint(jwk)}}), s)
    app = broker.McpProxyApp(_Manager(), settings_getter=lambda: s)
    url = "http://carrier.svc/mcp/proxy/github/git-credentials"
    headers = {"authorization": f"Bearer {grant}", ai.PROOF_HEADER: _proof(key, jwk, grant, url=url)}
    status, _, _ = await _asgi_full(app, "/proxy/github/git-credentials", headers)
    return status, tokens.calls


@pytest.mark.parametrize("opts,expected", [
    ({"repositories": ["acme/api"]}, 200),
    ({"repositories": ["acme/api"], "permissions": {"contents": "read"}}, 200),
    ({"repositories": ["acme/api"], "git_read": False}, 403),
    ({"repositories": ["acme/api"], "permissions": {"issues": "write"}}, 403),
])
async def test_git_credentials_follow_the_access_level(_fresh, monkeypatch, opts, expected):
    status, calls = await _git(monkeypatch, _fresh, opts)
    assert status == expected
    assert bool(calls) is (expected == 200)


# ── API ───────────────────────────────────────────────────────────────────


@pytest.fixture
async def api(_fresh):
    from app.api.app import create_app
    from tests.test_agents_api import InMemoryAgentBackend, _build_container

    backend = InMemoryAgentBackend()
    await backend.create(AgentDefinition(id="qa", name="QA", addons=[{"type": "mcp", "servers": {"github": True}}]))
    app = create_app()
    app.state.container = _build_container(backend)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        yield c, backend


async def test_agent_save_rejects_unknown_levels_and_keeps_good_ones(api):
    c, backend = api
    bad = await c.put("/api/v1/agents/qa/addons",
                      json={"addons": [{"type": "mcp", "servers": {"github": {"permissions": {"contents": "all"}}}}]})
    assert bad.status_code == 422 and "invalid addons" in bad.json()["detail"]
    ok = await c.put("/api/v1/agents/qa/addons",
                     json={"addons": [{"type": "mcp", "servers": {"github": READ_ONLY}}]})
    assert ok.status_code == 200, ok.text
    stored = await backend.get("qa")
    assert stored.mcp_addon.access_for("github").preset == "read_only"


async def test_access_presets_endpoint(api, monkeypatch):
    c, _ = api

    class Tokens:
        async def tokens_configured(self):
            return True

        async def installation_permissions(self):
            return {"contents": "write", "issues": "write", "metadata": "read"}

    from app.infrastructure.integrations import github_app

    monkeypatch.setattr(github_app, "github_app_tokens", lambda settings: Tokens())
    resp = await c.get("/api/v1/integrations/mcp/access-presets")
    assert resp.status_code == 200, resp.text
    body = resp.json()
    by_name = {i["name"]: i for i in body["integrations"]}
    gh = by_name["github"]
    assert gh["auth"] == "github_app" and gh["brokered"] and gh["allowed_tools"] == CEILING
    assert set(gh["presets"]) == {"full", "read_write", "read_only", "issues"}
    assert gh["presets"]["read_write"]["tools"] == CEILING
    assert gh["presets"]["read_only"]["permissions"]["contents"] == "read"
    assert gh["presets"]["issues"]["permissions"] == {"issues": "write", "metadata": "read"}
    assert set(by_name["public"]["presets"]) == {"full"}
    assert body["preset_names"] == ["full", "read_write", "read_only", "issues", "custom"]
    assert body["permission_levels"] == ["read", "write"]
    assert body["github_app_permissions"] == {
        "source": "installation", "permissions": {"contents": "write", "issues": "write", "metadata": "read"},
        "names": ["contents", "issues", "metadata"]}
    assert "tr-unit-test" not in resp.text
