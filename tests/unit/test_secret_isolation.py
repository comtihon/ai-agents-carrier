"""Workflow authors cannot read the backend's secrets.

* templates walk data only -- no process env, no attribute traversal;
* child processes get an allow-listed environment;
* any known secret value that reaches a step output, a stored run, an HTTP
  response, a log line or a Slack message comes out as ``****``.
"""
from __future__ import annotations

import base64
import logging
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch
from urllib.parse import quote

import pytest
from fastapi import FastAPI
from fastapi.responses import PlainTextResponse, StreamingResponse
from httpx import ASGITransport, AsyncClient
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.api.middleware.secret_mask import SecretMaskingMiddleware
from app.domain.models.data_source_definition import DataSourceDefinition
from app.domain.models.graph_run import GraphRun
from app.infrastructure.net.secret_mask import (
    MASK,
    child_env,
    get_secret_masker,
    install_log_masking,
    is_secret_name,
    mask_secrets,
    register_datasource,
    forget_datasource,
)
from app.infrastructure.orchestration.safe_format import render_safe
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.persistence.mongo import MongoAgentTaskRepository, MongoGraphRunRepository
from app.infrastructure.tools.mcp_client import McpToolsProvider

MONGO_PASSWORD = "Pw-0f-the-db-user!"
MONGO_URI = (
    f"mongodb+srv://carrier-app:{quote(MONGO_PASSWORD, safe='')}"
    "@cluster0.ab12c.mongodb.net/carrier?retryWrites=true&w=majority"
)
API_KEY = "sk-unit-test-0123456789abcdef"
SIGNING_SECRET = "signing-secret-for-tests-42"


@pytest.fixture
def secrets_env(monkeypatch):
    """A backend environment holding known secret values; the masker reloads it."""
    monkeypatch.setenv("MONGODB_URI", MONGO_URI)
    monkeypatch.setenv("SOME_PROVIDER_API_KEY", API_KEY)
    monkeypatch.setenv("SLACK_SIGNING_SECRET", SIGNING_SECRET)
    monkeypatch.setenv("PLAIN_CONFIG", "not-a-secret-value")
    masker = get_secret_masker()
    masker.load(settings=SimpleNamespace(model_dump=lambda mode="python": {}))
    yield masker
    monkeypatch.undo()
    masker.load()


def _runner(steps: list[dict]) -> YamlGraphRunner:
    llm = FakeMessagesListChatModel(responses=[AIMessage(content="x")])
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    return YamlGraphRunner({"id": "g", "steps": steps}, llm=llm, mcp_tools_provider=mcp)


# ---------------------------------------------------------------------------
# Templates
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("template", [
    "{env.__getattr__.__globals__[os].environ}",
    "{env.__class__.__init__.__globals__}",
    "{request.__class__.__mro__}",
    "{data.__class__}",
    "{data.items.__self__}",
    "{data[_private]}",
    "{data._private}",
    "{__builtins__}",
])
def test_traversal_payloads_render_empty(secrets_env, template):
    state = {"request": "hi", "data": {"items": [1], "_private": "x"}}
    assert YamlGraphRunner._render(template, state) == ""


@pytest.mark.parametrize("template", [
    "{env.MONGODB_URI}", "{env[MONGODB_URI]}", "{env.SOME_PROVIDER_API_KEY}",
    "{env.PLAIN_CONFIG}", "{env}",
])
def test_env_is_not_reachable_from_templates(secrets_env, template):
    out = YamlGraphRunner._render(template, {"request": "x"})
    assert MONGO_PASSWORD not in out and API_KEY not in out
    assert "not-a-secret-value" not in out


def test_env_allowlist_exposes_only_listed_non_secret_names(secrets_env):
    settings = MagicMock(template_env_allowlist=["PLAIN_CONFIG", "SOME_PROVIDER_API_KEY", "MONGODB_URI"])
    with patch("app.core.config.get_settings", return_value=settings):
        assert YamlGraphRunner._render("{env.PLAIN_CONFIG}", {}) == "not-a-secret-value"
        assert YamlGraphRunner._render("{env.SOME_PROVIDER_API_KEY}", {}) == ""
        assert YamlGraphRunner._render("{env.MONGODB_URI}", {}) == ""


def test_state_key_named_env_cannot_shadow_namespace(secrets_env):
    assert YamlGraphRunner._render("{env.x}", {"env": {"x": "from-state"}}) == ""


def test_data_lookups_still_work():
    state = {"event": {"user": {"name": "Ada"}}, "rows": [{"id": 7}], "n": 3, "s": "abc"}
    assert YamlGraphRunner._render("{event.user.name}", state) == "Ada"
    assert YamlGraphRunner._render("{event[user][name]}", state) == "Ada"
    assert YamlGraphRunner._render("{rows[0][id]}/{rows[0].id}", state) == "7/7"
    assert YamlGraphRunner._render("{n:>3}|{s[1]}", state) == "  3|b"
    assert YamlGraphRunner._render("{missing} {event.nope.deeper}", state) == " "
    assert YamlGraphRunner._render('{"json": 1} {n}', state) == " 3"


def test_render_whole_refuses_private_and_non_dict_paths():
    state = {"rows": [{"a": 1}], "d": {"_hidden": [1]}}
    assert YamlGraphRunner._render_whole("{rows}", state) == [{"a": 1}]
    assert YamlGraphRunner._render_whole("{d._hidden}", state) is None
    assert YamlGraphRunner._render_whole("{env}", {"env": {"x": [1]}}) is None


def test_render_safe_on_arbitrary_objects():
    class Obj:
        secret = "attr-value"
    assert render_safe("{o.secret}", {"o": Obj()}) == ""
    assert render_safe("{o!r}", {"o": {"k": "v"}}) == "{'k': 'v'}"


# ---------------------------------------------------------------------------
# Notification templates: the Slack bot token
# ---------------------------------------------------------------------------

async def test_slack_bot_token_only_reaches_slack_auth(secrets_env):
    from app.infrastructure.notifications import webhook_notifier as wn

    bot = "xoxb-unit-test-bot-token-0001"
    settings = MagicMock(slack_bot_token=bot, slack_approvals_channel="C1")
    sent: dict = {}

    class _Client:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            return False

        async def request(self, method, url, json=None, headers=None, auth=None):
            sent.update(url=url, json=json, headers=headers)
            return MagicMock(raise_for_status=lambda: None, json=lambda: {"ok": True})

    notify = {
        "url": "https://slack.com/api/chat.postMessage",
        "auth": {"type": "bearer", "token": "{slack_bot_token}"},
        "payload": {"channel": "{slack_approvals_channel}", "text": "t={slack_bot_token}"},
    }
    with patch("app.core.config.get_settings", return_value=settings), \
            patch.object(wn, "guarded_client", lambda **k: _Client()):
        await wn.send_approval_notification(notify, "r1", {"slack_bot_token": "state"}, "https://b")
    assert sent["headers"]["Authorization"] == f"Bearer {bot}"
    assert sent["json"]["text"] == "t="
    assert sent["json"]["channel"] == "C1"

    # Any other host: a config asking for the token is not sent at all.
    sent.clear()
    notify["url"] = "https://hooks.example.com/x"
    with patch("app.core.config.get_settings", return_value=settings), \
            patch.object(wn, "guarded_client", lambda **k: _Client()):
        assert await wn.send_approval_notification(notify, "r1", {}, "https://b") is None
    assert sent == {}


# ---------------------------------------------------------------------------
# Child process environment
# ---------------------------------------------------------------------------

def test_child_env_is_allow_listed(secrets_env, monkeypatch):
    monkeypatch.setenv("PATH", "/usr/bin")
    env = child_env({"RUN_ID": "r1"})
    assert env["PATH"] == "/usr/bin" and env["RUN_ID"] == "r1"
    for name in ("MONGODB_URI", "SOME_PROVIDER_API_KEY", "SLACK_SIGNING_SECRET", "PLAIN_CONFIG"):
        assert name not in env


async def test_local_agent_runtime_does_not_inherit_backend_env(secrets_env, tmp_path):
    from app.runtime.local import LocalRuntime

    captured: dict = {}

    async def fake_exec(*argv, cwd=None, env=None, **kw):
        captured["env"] = env
        raise OSError("stop here")

    runtime = LocalRuntime(agent_dir=str(tmp_path), agent_command="true")
    with patch("asyncio.create_subprocess_exec", fake_exec):
        with pytest.raises(Exception):
            await runtime.spawn(
                MagicMock(health_timeout=None), {}, "run-1", "http://cb",
                extra_env={"STEP_VAR": "v"},
            )
    env = captured["env"]
    assert env["STEP_VAR"] == "v" and env["RUN_ID"] == "run-1"
    assert "MONGODB_URI" not in env and "SOME_PROVIDER_API_KEY" not in env
    assert MONGO_PASSWORD not in repr(env)


async def test_sandboxed_python_gets_empty_env(secrets_env):
    runner = _runner([{"id": "peek", "type": "python", "code": "import os\noutput = dict(os.environ)",
                       "output_key": "env"}])
    state = await runner.graph.ainvoke({"request": "x"}, {"configurable": {"thread_id": "t1"}})
    assert state["env"] == {}


# ---------------------------------------------------------------------------
# Masking
# ---------------------------------------------------------------------------

def test_secret_names():
    for name in ("MONGODB_URI", "ANTHROPIC_API_KEY", "SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET",
                 "SERVICE_AUTH_PRIVATE_KEY", "DOCKER_REGISTRY_PASSWORD", "MCP_JIRA_API_TOKEN"):
        assert is_secret_name(name), name
    for name in ("SERVICE_AUTH_TOKEN_URL", "AGENT_FORWARDED_CONFIG_KEYS", "SECRET_HOST_BINDINGS",
                 "MONGODB_DATABASE", "AUTH_ADMIN_ROLES"):
        assert not is_secret_name(name), name


def test_mongo_uri_and_password_are_masked(secrets_env):
    text = (
        f"uri={MONGO_URI} pw={MONGO_PASSWORD} enc={quote(MONGO_PASSWORD, safe='')} "
        "host=cluster0-shard-00-01.ab12c.mongodb.net:27017"
    )
    out = mask_secrets(text)
    assert MONGO_PASSWORD not in out
    assert quote(MONGO_PASSWORD, safe="") not in out
    assert "carrier-app:" not in out
    assert "ab12c.mongodb.net" not in out
    assert MASK in out


def test_encodings_are_masked(secrets_env):
    b64 = base64.b64encode(API_KEY.encode()).decode()
    out = mask_secrets({"a": f"key {API_KEY}", "b": [b64], "c": quote(SIGNING_SECRET), API_KEY: 1})
    assert API_KEY not in repr(out) and b64 not in repr(out) and SIGNING_SECRET not in repr(out)
    assert out["a"] == f"key {MASK}"


def test_short_and_config_values_are_not_masked(monkeypatch):
    monkeypatch.setenv("TINY_TOKEN", "abc123")
    monkeypatch.setenv("FLAG_SECRET", "true")
    monkeypatch.setenv("SOME_TOKEN_URL", "https://auth.example.com/oauth/token")
    masker = get_secret_masker()
    masker.load(settings=SimpleNamespace(model_dump=lambda mode="python": {}))
    try:
        text = "abc123 true https://auth.example.com/oauth/token"
        assert mask_secrets(text) == text
    finally:
        monkeypatch.undo()
        masker.load()


def test_mask_returns_same_object_when_clean(secrets_env):
    value = {"a": [1, "clean"], "b": {"c": "text"}}
    assert mask_secrets(value) is value


def test_datasource_credentials_are_masked_and_forgotten(secrets_env):
    token = "ds-bearer-token-value-123456"
    defn = DataSourceDefinition(id="crm", name="CRM", base_url="https://api.example",
                                auth={"type": "bearer", "token": token})
    register_datasource(defn)
    assert mask_secrets(f"got {token}") == f"got {MASK}"
    forget_datasource("crm")
    assert mask_secrets(f"got {token}") == f"got {token}"


async def test_python_step_output_is_masked_in_state(secrets_env):
    """An in-process script that reads the env and prints a secret gets ****."""
    runner = _runner([{
        "id": "leak", "type": "python", "sandbox": False, "output_key": "out",
        "code": (
            "import os\n"
            "output = {'uri': os.environ['MONGODB_URI'], 'k': os.environ['SOME_PROVIDER_API_KEY'],"
            " 'all': dict(os.environ)}"
        ),
    }])
    state = await runner.graph.ainvoke({"request": "x"}, {"configurable": {"thread_id": "t2"}})
    dumped = repr(state["out"])
    assert MONGO_PASSWORD not in dumped and API_KEY not in dumped and SIGNING_SECRET not in dumped
    assert state["out"]["uri"] == MASK and state["out"]["k"] == MASK
    # Not a blanket wipe: ordinary config still reads through.
    assert state["out"]["all"]["PLAIN_CONFIG"] == "not-a-secret-value"


async def test_persisted_run_and_agent_task_are_masked(secrets_env):
    run = GraphRun(id="r1", graph_id="g", status="completed",
                   state={"out": f"leaked {API_KEY}"},
                   step_outputs={"s": {"x": MONGO_URI}},
                   workflow_definition={"id": "g", "steps": []})
    doc = MongoGraphRunRepository._to_doc(run)
    assert API_KEY not in repr(doc) and MONGO_PASSWORD not in repr(doc)
    assert doc["state"]["out"] == f"leaked {MASK}"
    assert doc["workflow_definition"] == {"id": "g", "steps": []}

    col = MagicMock()
    col.update_one = AsyncMock()
    repo = MongoAgentTaskRepository(col)
    await repo.save_task({"_id": "t", "status": "x", "agent_config": {"credentials": {"K": API_KEY}}})
    await repo.append_outputs("t", [{"text": API_KEY}])
    await repo.update_task("t", {"result": SIGNING_SECRET})
    for call in col.update_one.await_args_list:
        assert API_KEY not in repr(call) and SIGNING_SECRET not in repr(call)


async def test_api_responses_are_masked(secrets_env):
    app = FastAPI()

    @app.get("/run")
    async def run():
        return {"state": {"out": f"value {API_KEY}"}, "error": f"connect failed: {MONGO_URI}"}

    @app.get("/text")
    async def text():
        return PlainTextResponse(f"pw={MONGO_PASSWORD}")

    @app.get("/stream")
    async def stream():
        async def gen():
            yield b"data: first\n\n"
            yield f"data: {API_KEY}\n\n".encode()
        return StreamingResponse(gen(), media_type="text/event-stream")

    @app.get("/bin")
    async def binary():
        return PlainTextResponse(API_KEY, media_type="application/octet-stream")

    app.add_middleware(SecretMaskingMiddleware)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as client:
        r = await client.get("/run")
        assert r.status_code == 200
        body = r.json()
        assert body["state"]["out"] == f"value {MASK}"
        assert MONGO_PASSWORD not in r.text and "carrier-app" not in r.text
        assert int(r.headers["content-length"]) == len(r.content)
        r = await client.get("/text")
        assert r.text == f"pw={MASK}"
        r = await client.get("/stream")
        assert API_KEY not in r.text and MASK in r.text
        # Binary downloads are left alone.
        r = await client.get("/bin")
        assert r.text == API_KEY


def test_log_records_are_masked(secrets_env, caplog):
    install_log_masking()
    log = logging.getLogger("test.secret_isolation")
    with caplog.at_level(logging.INFO, logger="test.secret_isolation"):
        log.info("connecting to %s", MONGO_URI)
        try:
            raise RuntimeError(f"bad key {API_KEY}")
        except RuntimeError:
            log.exception("failed")
    text = "\n".join(r.getMessage() + (r.exc_text or "") for r in caplog.records)
    assert MONGO_PASSWORD not in text and API_KEY not in text
    assert MASK in text


async def test_slack_messages_are_masked(secrets_env):
    from app.infrastructure.messaging.slack import SlackProvider

    posted: dict = {}

    class _Client:
        def __init__(self, *a, **k):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            return False

        async def post(self, url, headers=None, json=None, data=None):
            posted["json"] = json
            return MagicMock(json=lambda: {"ok": True, "ts": "1", "channel": "C"})

    with patch("app.infrastructure.messaging.slack.httpx.AsyncClient", _Client):
        await SlackProvider("xoxb-test-token-abcdefgh").post_message("C", f"here: {API_KEY}")
    assert API_KEY not in repr(posted["json"])


async def test_streamed_download_with_length_keeps_its_length(secrets_env):
    app = FastAPI()
    payload = f'{{"k": "{API_KEY}"}}\n'.encode() * 3

    @app.get("/dl")
    async def dl():
        async def gen():
            for i in range(0, len(payload), len(payload) // 3):
                yield payload[i:i + len(payload) // 3]
        return StreamingResponse(
            gen(), media_type="application/x-ndjson",
            headers={"content-length": str(len(payload))},
        )

    app.add_middleware(SecretMaskingMiddleware)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as client:
        r = await client.get("/dl")
    assert r.headers["content-length"] == str(len(payload)) == str(len(r.content))
    assert API_KEY.encode() not in r.content
