"""GitHub App installation tokens for AGENT_TOOLS env vars and the backend MCP client."""
from __future__ import annotations

import json
import logging

import httpx
import httpx2
import pytest

import app.core.config as cfg
from app.application.agent_github_env import PENDING_KEY, materialize_github_app_env
from app.core.config import Settings
from app.domain.models.agent_addon import ToolsAddon
from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.integrations import github_app as gha
from app.infrastructure.integrations.github_app import (
    GitHubAppAuth,
    GitHubAppTokenProvider,
)
from app.infrastructure.net.secret_mask import get_secret_masker
from app.infrastructure.tools.mcp_client import McpToolsProvider
from app.steps.agent_executor import _build_agent_config

TOOLS = json.dumps({
    "github": {
        "command": "gh",
        "bash_match": "^\\s*(git|gh)\\b",
        "env": {
            "GITHUB_TOKEN": {"github_app": True},
            "GIT_TOKEN_GITHUB_COM": {"github_app": True},
            "GH_READONLY_TOKEN": {"github_app": True, "permissions": {"contents": "read"}},
            "GH_HOST": {"value": "github.com"},
        },
    },
    "jira": {"env": {"JIRA_TOKEN": {"from_config": "JIRA_SECRET"}}},
})
APP = {"GITHUB_APP_ID": "123", "GITHUB_APP_INSTALLATION_ID": "456",
       "GITHUB_APP_KMS_KEY_VERSION": "projects/x/cryptoKeyVersions/1"}


class FakeProvider:
    def __init__(self, fail: bool = False) -> None:
        self.calls: list[tuple[list[str] | None, dict[str, str] | None]] = []
        self.invalidated: list[tuple] = []
        self.fail = fail

    async def installation_token(self, repositories=None, permissions=None) -> str:
        self.calls.append((repositories, permissions))
        if self.fail:
            raise gha.GitHubAppError("installation token request failed: HTTP 422")
        n = len(self.calls)
        return f"ghs_fake_token_{n}_{'-'.join(sorted(permissions or {})) or 'all'}"

    def invalidate(self, repositories=None, permissions=None) -> None:
        self.invalidated.append((repositories, permissions))


@pytest.fixture
def provider():
    p = FakeProvider()
    gha.set_github_app_provider(p)  # type: ignore[arg-type]
    yield p
    gha.set_github_app_provider(None)


def _settings(**kw) -> Settings:
    base = {"AGENT_TOOLS": TOOLS, "MCP_BROKER_ENABLED": "false", "MCP_INTEGRATIONS": "[]"}
    base.update(kw)
    return Settings(**base)


def _agent(**tools: bool) -> AgentDefinition:
    return AgentDefinition(id="dev", name="Dev", default_runtime="k8s",
                           addons=[ToolsAddon(tools=tools or {"github": True})])


def _tool(conf: dict, name: str) -> dict:
    return next(t for t in conf["tools"] if t["name"] == name)


def test_env_spec_parses_github_app():
    spec = _settings().get_agent_tools()["github"]
    assert spec.env["GITHUB_TOKEN"].github_app is True
    assert spec.env["GH_READONLY_TOKEN"].permissions == {"contents": "read"}
    # Not resolvable synchronously: left out, never sent empty.
    assert _settings().resolve_tool_env(spec) == {"GH_HOST": "github.com"}
    # Still claimed by the tool, so the generic sweep never forwards them.
    assert {"GITHUB_TOKEN", "GIT_TOKEN_GITHUB_COM"} <= _settings().tool_env_keys()


def test_build_agent_config_lists_pending_github_app_env(monkeypatch):
    s = _settings(**APP)
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    assert _tool(conf, "github")["env"] == {"GH_HOST": "github.com"}
    assert conf[PENDING_KEY] == [
        {"tool": "github", "env": "GITHUB_TOKEN", "permissions": None},
        {"tool": "github", "env": "GIT_TOKEN_GITHUB_COM", "permissions": None},
        {"tool": "github", "env": "GH_READONLY_TOKEN", "permissions": {"contents": "read"}},
    ]


def test_ungranted_tool_gets_no_pending_entry(monkeypatch):
    s = _settings(**APP)
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(_agent(jira=True), s, run_id="run-1")
    assert PENDING_KEY not in conf


async def test_materialize_mints_narrowed_tokens_and_masks(monkeypatch, provider):
    s = _settings(**APP)
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    step = {"github_repositories": ["acme/repo-a", "repo-b", " "]}
    out = await materialize_github_app_env(conf, settings=s, step=step, agent_id="dev")

    assert PENDING_KEY not in out and PENDING_KEY in conf  # input untouched
    env = _tool(out, "github")["env"]
    # One mint per distinct permission set, both narrowed to the step's repos.
    assert provider.calls == [
        (["acme/repo-a", "repo-b"], None),
        (["acme/repo-a", "repo-b"], {"contents": "read"}),
    ]
    assert env["GITHUB_TOKEN"] == env["GIT_TOKEN_GITHUB_COM"] == "ghs_fake_token_1_all"
    assert env["GH_READONLY_TOKEN"] == "ghs_fake_token_2_contents"
    assert env["GH_HOST"] == "github.com"
    masked = get_secret_masker().mask_text("token ghs_fake_token_1_all and ghs_fake_token_2_contents")
    assert "ghs_fake_token" not in masked


async def test_materialize_without_repositories_is_installation_wide(monkeypatch, provider):
    s = _settings(**APP)
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    await materialize_github_app_env(conf, settings=s, step={}, agent_id="dev")
    assert provider.calls[0] == (None, None)


async def test_materialize_skips_when_app_not_configured(monkeypatch, provider, caplog):
    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(_agent(), s, run_id="run-1")
    with caplog.at_level(logging.WARNING):
        out = await materialize_github_app_env(conf, settings=s, step=None, agent_id="dev")
    assert provider.calls == []
    assert _tool(out, "github")["env"] == {"GH_HOST": "github.com"}
    assert PENDING_KEY not in out
    assert "GITHUB_APP_ID" in caplog.text


async def test_materialize_mint_failure_does_not_fail_step(monkeypatch, caplog):
    gha.set_github_app_provider(FakeProvider(fail=True))  # type: ignore[arg-type]
    try:
        s = _settings(**APP)
        monkeypatch.setattr(cfg, "get_settings", lambda: s)
        conf = _build_agent_config(_agent(), s, run_id="run-1")
        with caplog.at_level(logging.WARNING):
            out = await materialize_github_app_env(conf, settings=s, step=None, agent_id="dev")
    finally:
        gha.set_github_app_provider(None)
    assert _tool(out, "github")["env"] == {"GH_HOST": "github.com"}
    assert "could not mint" in caplog.text


async def test_materialize_noop_without_pending():
    conf = {"tools": [{"name": "x", "env": {"A": "b"}}]}
    assert await materialize_github_app_env(conf, settings=_settings(), step=None) == conf


async def test_tools_route_reports_github_app_env_configured(monkeypatch):
    from app.api.routes import agents as agents_route

    for s, expected in ((_settings(**APP), True), (_settings(), False)):
        monkeypatch.setattr(agents_route, "get_settings", lambda s=s: s)
        body = await agents_route.list_agent_tools()
        tools = body["tools"] if isinstance(body, dict) else body
        github = next(t for t in tools if t["name"] == "github")
        assert github["configured"] is expected


# ── backend MCP client ────────────────────────────────────────────────────


GH_MCP = json.dumps([
    {"name": "github", "transport": "streamable_http", "url": "https://gh.example/mcp/", "auth": "github_app"},
    {"name": "tracker", "transport": "streamable_http", "url": "https://tr.example/mcp", "api_key": "tr-key"},
])


def test_mcp_client_uses_github_app_auth(provider):
    p = McpToolsProvider(_settings(MCP_INTEGRATIONS=GH_MCP, **APP))
    gh = p._config_for("github")
    assert isinstance(gh["auth"], GitHubAppAuth) and "headers" not in gh
    assert p._config_for("tracker")["headers"] == {"Authorization": "Bearer tr-key"}


def test_mcp_client_skips_github_app_server_without_settings(caplog):
    p = McpToolsProvider(_settings(MCP_INTEGRATIONS=GH_MCP))
    with caplog.at_level(logging.WARNING):
        assert p._config_for("github") is None
    assert set(p._build_server_configs()) == {"tracker"}
    assert "auth 'github_app'" in caplog.text


async def test_github_app_auth_sends_current_token_and_retries_on_401(provider):
    seen: list[str] = []

    def handler(request: httpx2.Request) -> httpx2.Response:
        seen.append(request.headers["authorization"])
        return httpx2.Response(401 if len(seen) == 1 else 200, json={})

    auth = GitHubAppAuth(lambda: gha._provider)
    async with httpx2.AsyncClient(transport=httpx2.MockTransport(handler), auth=auth) as client:
        resp = await client.post("https://gh.example/mcp/", json={"jsonrpc": "2.0"})
    assert resp.status_code == 200
    assert seen == ["Bearer ghs_fake_token_1_all", "Bearer ghs_fake_token_2_all"]
    assert provider.invalidated == [(None, None)]


async def test_provider_refreshes_before_expiry_and_invalidate():
    now = [1_000_000.0]
    minted: list[int] = []

    def handler(request: httpx.Request) -> httpx.Response:
        minted.append(1)
        return httpx.Response(201, json={"token": f"ghs_t{len(minted)}", "expires_at": None})

    async def signer(key_version, digest):
        return b"sig"

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    p = GitHubAppTokenProvider("1", "2", "kv", signer=signer, http=http, clock=lambda: now[0])
    assert await p.installation_token() == "ghs_t1"
    now[0] += 3000  # still more than five minutes left
    assert await p.installation_token() == "ghs_t1"
    now[0] += 400   # inside the refresh window
    assert await p.installation_token() == "ghs_t2"
    p.invalidate()
    assert await p.installation_token() == "ghs_t3"
