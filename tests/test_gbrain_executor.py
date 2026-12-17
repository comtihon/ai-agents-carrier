"""carrier as gbrain's executor: OAuth client_credentials, X-Carrier-Run-Id,
the gbrain_* steps, the gbrain_events poller, the signed wake push and the
one-replica tick — against a fake gbrain MCP server implementing the contract."""
from __future__ import annotations

import datetime as dt
import json
import time
from unittest.mock import MagicMock

import httpx
import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.application.gbrain_events import HANDLER as GBRAIN_HANDLER
from app.application.gbrain_events import (
    GbrainEventsPoller,
    WakeHeaders,
    WakeRejected,
    accept_wake,
    sign_wake,
)
from app.application.schedules import ScheduleService, workflow_schedule_specs
from app.core.config import Settings
from app.infrastructure.brain.executor import run_maintenance_until_done
from app.infrastructure.brain.gbrain_client import GbrainClient, GbrainToolError, carrier_run
from app.infrastructure.brain.integration import GbrainIntegration
from app.infrastructure.brain.oauth import ClientCredentialsTokenSource, TokenError
from app.infrastructure.integration_settings import InMemoryIntegrationSettingsStore, IntegrationConfigError
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.persistence.claims import InMemoryClaimStore
from app.infrastructure.persistence.schedule_backend import InMemoryScheduleBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.gbrain_fakes import URL, FakeGbrain

KMS = "projects/p/locations/l/keyRings/r/cryptoKeys/k"
SECRET = "unit-test-client-secret"
WAKE = "unit-test-wake-secret"


def _fake_kms():
    async def encrypt(key: str, data: bytes, aad: bytes) -> bytes:
        return json.dumps({"k": key, "aad": aad.decode(), "d": data[::-1].decode()}).encode()

    async def decrypt(key: str, data: bytes, aad: bytes) -> bytes:
        blob = json.loads(data)
        if blob["k"] != key or blob["aad"] != aad.decode():
            raise PermissionError("bad aad")
        return blob["d"][::-1].encode()

    return encrypt, decrypt


def _settings(**kw) -> Settings:
    base: dict = dict(
        mcp_datasources_enabled=False, GBRAIN_URL="", GBRAIN_API_KEY="",
        INTEGRATION_SECRET_KMS_KEY=KMS, BRAIN_GRANT_SIGNING_KEY="signing-key",
    )
    base.update(kw)
    return Settings(**base)


def _token_endpoint(tokens: list[str], seen: list[httpx.Request], status: int = 200) -> httpx.MockTransport:
    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if status != 200:
            return httpx.Response(status, json={"error": "invalid_client"})
        return httpx.Response(200, json={"access_token": tokens[min(len(seen) - 1, len(tokens) - 1)], "expires_in": 3600})

    return httpx.MockTransport(handler)


def _runner(steps: list[dict], **definition) -> YamlGraphRunner:
    llm = FakeMessagesListChatModel(responses=[AIMessage(content="done")])
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    mcp.get_tools = MagicMock(return_value=[])
    return YamlGraphRunner({"id": "wf", "steps": steps, **definition}, llm=llm, mcp_tools_provider=mcp)


def _integration_on(transport: httpx.AsyncBaseTransport, settings: Settings | None = None) -> GbrainIntegration:
    settings = settings or _settings(GBRAIN_URL=URL, GBRAIN_API_KEY="unit-test-key")
    return GbrainIntegration(
        settings, None,
        client_factory=lambda cfg: GbrainClient(cfg.url, cfg.api_key, transport=transport),
    )


# ── OAuth client_credentials ────────────────────────────────────────────────


async def test_token_is_fetched_once_and_cached():
    seen: list[httpx.Request] = []
    src = ClientCredentialsTokenSource(
        "https://idp.example.com/oauth/v2/token", "carrier-executor", SECRET,
        scope="read executor", transport=_token_endpoint(["tok-1"], seen),
    )
    assert await src.token() == "tok-1"
    assert await src.token() == "tok-1"
    assert len(seen) == 1
    body = seen[0].content.decode()
    assert "grant_type=client_credentials" in body and "scope=read+executor" in body
    assert SECRET not in body  # client_secret_basic: in the Authorization header
    assert seen[0].headers["authorization"].startswith("Basic ")
    src.invalidate()
    await src.token()
    assert len(seen) == 2


async def test_token_errors_never_carry_the_secret():
    seen: list[httpx.Request] = []
    src = ClientCredentialsTokenSource(
        "https://idp.example.com/token", "c", SECRET, auth_method="client_secret_post",
        transport=_token_endpoint([], seen, status=401),
    )
    with pytest.raises(TokenError) as err:
        await src.token()
    assert "HTTP 401" in str(err.value) and SECRET not in str(err.value)
    assert f"client_secret={SECRET}" in seen[0].content.decode()


async def test_client_sends_token_and_run_id_and_retries_a_refused_token():
    fake = FakeGbrain(accepted_tokens={"tok-2"})
    seen: list[httpx.Request] = []
    src = ClientCredentialsTokenSource(
        "https://idp.example.com/token", "c", SECRET, transport=_token_endpoint(["tok-1", "tok-2"], seen),
    )
    async with fake.serve() as transport:
        client = GbrainClient(URL, None, transport=transport, token_source=src)
        with carrier_run("run-42"):
            assert (await client.call_tool("get_brain_health")) == {"ok": True}
    # tok-1 was refused (401), dropped, and the call retried with tok-2.
    assert len(seen) == 2
    ok = [h for h in fake.headers if h.get("authorization") == "Bearer tok-2"]
    assert ok and all(h.get("x-carrier-run-id") == "run-42" for h in ok)


async def test_no_run_id_header_outside_a_run():
    fake = FakeGbrain()
    async with fake.serve() as transport:
        await GbrainClient(URL, "unit-test-key", transport=transport).call_tool("get_brain_health")
    assert all("x-carrier-run-id" not in h for h in fake.headers)


async def test_structured_tool_error_is_typed():
    fake = FakeGbrain()
    async with fake.serve() as transport:
        with pytest.raises(GbrainToolError) as err:
            await GbrainClient(URL, "k", transport=transport).call_tool("run_maintenance", {"phase": "nope"})
    assert err.value.code == "unknown_phase" and err.value.data["fix"] == "list_maintenance_phases"


async def test_ui_client_credentials_round_trip_never_reveals_the_secret():
    enc, dec = _fake_kms()
    store = InMemoryIntegrationSettingsStore()
    integ = GbrainIntegration(_settings(), store, encrypt=enc, decrypt=dec)
    await integ.save({
        "url": "https://brain.example.com/mcp",
        "auth": {
            "type": "client_credentials", "token_url": "https://brain.example.com/oauth/token",
            "client_id": "carrier-executor", "scope": "read executor",
            "client_secret": {"value": SECRET},
        },
        "wake_secret": {"value": WAKE},
    }, actor="admin")
    assert SECRET not in json.dumps(store.doc, default=str) and WAKE not in json.dumps(store.doc, default=str)
    view = await integ.describe()
    assert SECRET not in json.dumps(view, default=str)
    assert view["auth"] == {
        "type": "client_credentials", "token_url": "https://brain.example.com/oauth/token",
        "client_id": "carrier-executor", "scope": "read executor", "auth_method": "client_secret_basic",
        "client_secret": "encrypted",
    }
    assert view["wake_secret"] == "encrypted"
    cfg = await integ.config()
    assert cfg.auth_type == "client_credentials" and cfg.client_secret == SECRET and cfg.wake_secret == WAKE
    client = await integ.client()
    assert client._token_source is not None and client._api_key is None
    # Changing only the client id keeps the stored secret...
    await integ.save({"auth": {"type": "client_credentials", "token_url": "https://brain.example.com/oauth/token",
                               "client_id": "other"}}, actor="admin")
    assert (await integ.config()).client_secret == SECRET
    # ...a new token host needs it again (the ciphertext is bound to the host).
    with pytest.raises(IntegrationConfigError, match="re-enter the client secret"):
        await integ.save({"auth": {"type": "client_credentials", "token_url": "https://idp.example.org/token",
                                   "client_id": "other"}}, actor="admin")
    # Back to a static key drops it.
    await integ.save({"auth": {"type": "api_key"}, "api_key": {"value": "unit-test-key"}}, actor="admin")
    assert "client_secret" not in store.doc and (await integ.config()).auth_type == "api_key"


async def test_ui_token_url_obeys_the_egress_rules():
    enc, dec = _fake_kms()
    integ = GbrainIntegration(_settings(), InMemoryIntegrationSettingsStore(), encrypt=enc, decrypt=dec)
    with pytest.raises(IntegrationConfigError, match="token_url"):
        await integ.save({"url": "https://brain.example.com/mcp", "auth": {
            "type": "client_credentials", "token_url": "http://169.254.169.254/token", "client_id": "c",
            "client_secret": {"value": SECRET}}}, actor=None)


async def test_deployment_and_team_client_credentials():
    settings = _settings(
        GBRAIN_URL=URL, GBRAIN_TOKEN_URL="https://idp.example.com/token", GBRAIN_CLIENT_ID="carrier-executor",
        GBRAIN_CLIENT_SECRET=SECRET, GBRAIN_WAKE_SECRET=WAKE,
        GBRAIN_TEAMS=json.dumps({"t1": {"url": URL, "auth": {
            "type": "client_credentials", "token_url": "https://idp.example.com/token",
            "client_id": "team-exec", "client_secret": "team-secret"}}}),
    )
    integ = GbrainIntegration(settings, None)
    cfg = await integ.config()
    assert (cfg.auth_type, cfg.client_id, cfg.client_secret, cfg.wake_secret) == (
        "client_credentials", "carrier-executor", SECRET, WAKE,
    )
    view = await integ.describe()
    assert view["auth"]["client_secret"] == "deployment" and SECRET not in json.dumps(view, default=str)
    team = await integ.for_team("t1").config()
    assert team.client_id == "team-exec" and team.client_secret == "team-secret"


# ── gbrain_maintenance loop ─────────────────────────────────────────────────


async def test_maintenance_loops_until_done_and_waits_out_busy():
    fake = FakeGbrain(busy=2)
    sleeps: list[float] = []

    async def sleep(s: float) -> None:
        sleeps.append(s)

    async with fake.serve() as transport:
        client = GbrainClient(URL, "k", transport=transport)
        out = await run_maintenance_until_done(client.call_tool, phase="sync", key_prefix="run-1:s", sleep=sleep)
    assert out.done and out.batches == 3 and out.busy_waits == 2 and sleeps == [0.5, 0.5]
    assert out.stats["processed"] == 30 and out.spent_usd == pytest.approx(0.3)
    keys = [a["idempotency_key"] for n, a in fake.calls if n == "run_maintenance"]
    # A busy retry repeats the same key; each new cursor gets a new one.
    assert keys[0] == keys[1] == keys[2] and len(set(keys)) == 3


async def test_maintenance_stops_at_its_cost_cap():
    fake = FakeGbrain(batches={"embed": 10}, spent_per_batch=0.4)
    async with fake.serve() as transport:
        client = GbrainClient(URL, "k", transport=transport)
        out = await run_maintenance_until_done(
            client.call_tool, phase="embed", key_prefix="r", max_usd=1.0, max_usd_per_batch=0.5,
        )
    assert not out.done and out.stopped == "max_usd" and out.batches == 3
    budgets = [a["max_usd"] for n, a in fake.calls if n == "run_maintenance"]
    assert budgets[0] == 0.5 and budgets[2] == pytest.approx(0.2)


# ── steps ────────────────────────────────────────────────────────────────────


async def test_maintenance_and_call_steps_reach_the_brain_with_the_run_id():
    fake = FakeGbrain()
    steps = [
        {"id": "sync", "type": "gbrain_maintenance", "phase": "sync", "source_id": "{src}", "next": "phases"},
        {"id": "phases", "type": "gbrain_call", "operation": "list_maintenance_phases", "output_key": "ph"},
    ]
    async with fake.serve() as transport:
        runner = _runner(steps)
        runner._brain = _integration_on(transport)
        runner._current_run = MagicMock(id="run-7")
        out = await runner._make_node(steps[0])({"src": "repo-1"})
        assert out["sync"]["ok"] and out["sync"]["done"] and out["sync"]["brain"] == "global"
        out2 = await runner._make_node(steps[1])({})
        assert out2["ph"]["result"]["phases"][0]["phase"] == "sync"
    assert {n for n, _ in fake.calls} == {"run_maintenance", "list_maintenance_phases"}
    assert [a["source_id"] for n, a in fake.calls if n == "run_maintenance"] == ["repo-1"] * 3
    assert all(h.get("x-carrier-run-id") == "run-7" for h in fake.headers)


async def test_call_step_refuses_operations_outside_the_allowlist():
    with pytest.raises(ValueError, match="not allowed"):
        _runner([{"id": "x", "type": "gbrain_call", "operation": "delete_page"}])._make_node(
            {"id": "x", "type": "gbrain_call", "operation": "delete_page"},
        )


async def test_step_fails_clearly_without_a_configured_brain():
    step = {"id": "s", "type": "gbrain_maintenance", "phase": "sync"}
    runner = _runner([step])
    runner._brain = GbrainIntegration(_settings(), None)
    with pytest.raises(ValueError, match="not configured"):
        await runner._make_node(step)({})
    soft = {**step, "ignore_errors": True}
    soft_runner = _runner([soft])
    soft_runner._brain = runner._brain
    out = await soft_runner._make_node(soft)({})
    assert out["s"]["ok"] is False and "not configured" in out["s"]["error"]
    assert out["__step_error__"]["step"] == "s"


async def test_a_step_cannot_reach_another_teams_brain():
    step = {"id": "s", "type": "gbrain_call", "operation": "get_brain_health", "brain": "team-b", "ignore_errors": True}
    runner = _runner([step], team_id="team-a", visibility="team")
    runner._brain = GbrainIntegration(_settings(GBRAIN_URL=URL), None)
    out = await runner._make_node(step)({})
    assert out["s"]["ok"] is False and "not this workflow's" in out["s"]["error"]


async def test_agentic_loop_submits_each_item_once_within_budget():
    fake = FakeGbrain(plan_items=[
        {"item_id": f"i{n}", "instructions": "do", "context": {}, "slug_prefixes": [f"wiki/people/p{n}/"],
         "allowed_operations": [], "max_usd": 0.6}
        for n in range(4)
    ])
    plan = {"id": "plan", "type": "gbrain_call", "operation": "plan_maintenance",
            "arguments": {"phase": "synthesize", "max_items": 10}, "output_key": "plan"}
    nxt = {"id": "next", "type": "gbrain_next_item", "items": "{plan.result.items}", "max_usd": 1.5, "output_key": "item"}
    submit = {"id": "submit", "type": "gbrain_call", "operation": "submit_maintenance_result",
              "arguments": {"phase": "synthesize", "item_id": "{item.item_id}", "result": "{item_result}"}}
    async with fake.serve() as transport:
        runner = _runner([plan, nxt, submit])
        runner._brain = _integration_on(transport)
        runner._current_run = MagicMock(id="run-9")
        state: dict = dict(await runner._make_node(plan)({}))
        taken = []
        for _ in range(5):
            state.update(await runner._make_node(nxt)(state))
            if state["item"] is None:
                break
            taken.append(state["item"]["item_id"])
            state["item_result"] = {"summary": state["item"]["item_id"]}
            state.update(await runner._make_node(submit)(state))
    # 0.6 + 0.6 fits 1.5, a third would not.
    assert taken == ["i0", "i1"] and state["_gbrain_items_next"]["stopped"] == "max_usd"
    assert [s["item_id"] for s in fake.submitted] == ["i0", "i1"]
    assert fake.submitted[0]["result"] == {"summary": "i0"}
    assert len({s["idempotency_key"] for s in fake.submitted}) == 2


async def test_agent_step_narrows_brain_write_prefixes_to_the_item():
    from app.domain.models.agent_definition import AgentDefinition
    from app.steps.agent_executor import _brain_mcp_entry
    from app.infrastructure.auth.brain_grant import verify_brain_grant

    runner = _runner([{"id": "w", "type": "langgraph-agent", "agent_id": "a",
                       "brain_write_prefixes": "{item.slug_prefixes}", "output_key": "r"}])
    prefixes = runner._step_brain_write_prefixes(
        runner.steps[0], {"item": {"slug_prefixes": ["wiki/people/alice/", "other/x/"]}},
    )
    assert prefixes == ["wiki/people/alice/", "other/x/"]
    settings = _settings(GBRAIN_URL=URL, GBRAIN_WRITE_PREFIXES_ALLOWED="wiki/people/")
    entry, _ = _brain_mcp_entry(
        AgentDefinition(id="a", brain_access="write"), settings, run_id="r1", workflow_id="wf",
        workflow_brain_access="write", workflow_brain_write_prefixes=prefixes, brain_namespace="carrier",
    )
    grant = verify_brain_grant(entry["api_key"], "signing-key")
    # Inside the allowlisted prefix: kept. Outside: dropped.
    assert grant.write_prefixes == ["wiki/people/alice/"]


async def test_resolve_write_slug_accepts_a_prefix_inside_the_allowlist():
    from app.api.mcp.brain_server import resolve_write_slug

    assert resolve_write_slug("wiki/people/alice/bio", "carrier", ["wiki/people/alice/"], ["wiki/people/"]) == (
        "wiki/people/alice/bio", "wiki/people/alice/",
    )
    # The grant's prefix no longer under the allowlist: namespaced.
    assert resolve_write_slug("wiki/people/alice/bio", "carrier", ["wiki/people/alice/"], ["kb/x/"])[1] is None


# ── gbrain_events poller ────────────────────────────────────────────────────


class _Starter:
    def __init__(self) -> None:
        self.runs: list[tuple] = []
        self.seen: set[str] = set()

    async def __call__(self, wf, request, payload, info, message_id):
        if message_id in self.seen:
            return None
        self.seen.add(message_id)
        self.runs.append((wf, payload["type"], message_id, info))
        return f"run-{len(self.runs)}"


T0 = dt.datetime(2026, 12, 17, tzinfo=dt.timezone.utc)


async def _scheduled(transport, starter, step, *, enabled: bool = True, replicas: int = 1):
    """Workflow *step* on carrier's schedules, polled by *replicas* services sharing one backend."""
    from app.domain.models.workflow_definition import WorkflowDefinition

    workflow = WorkflowDefinition(id="wf", steps=[step], enabled=enabled)

    async def load(workflow_id: str):
        return workflow if workflow_id == "wf" else None

    backend = InMemoryScheduleBackend()
    services = []
    for n in range(replicas):
        svc = ScheduleService(backend, owner_id=f"replica-{n}")
        svc.register_handler(GBRAIN_HANDLER, GbrainEventsPoller(
            load_workflow=load, integration=_integration_on(transport), start_run=starter,
        ))
        services.append(svc)
    for spec in workflow_schedule_specs("wf", [step], True):
        await services[0].ensure(spec, now=T0)
    return workflow, backend, services


async def test_a_gbrain_events_step_owns_an_interval_schedule():
    specs = workflow_schedule_specs("wf", [{"id": "t", "type": "gbrain_events", "poll_interval_s": 1}], True)
    assert len(specs) == 1
    spec = specs[0]
    assert (spec.id, spec.kind, spec.handler, spec.interval_s) == ("gbrain_events:wf:t", "interval", "gbrain_events", 5.0)
    assert spec.max_pending == 0 and spec.misfire == "catch_up_once"


async def test_poller_starts_one_run_per_new_event_and_keeps_its_cursor():
    fake = FakeGbrain()
    fake.add_event("source_changed")  # before the trigger existed
    starter = _Starter()
    step = {"id": "on_change", "type": "gbrain_events", "types": ["source_changed"], "poll_interval_s": 60}
    async with fake.serve() as transport:
        _, backend, (svc,) = await _scheduled(transport, starter, step)
        assert await svc.tick(T0, wait=True) == []  # not due yet
        await svc.tick(T0 + dt.timedelta(seconds=60), wait=True)  # start_from latest: old event skipped
        assert starter.runs == []
        fake.add_event("source_changed", source_id="s2")
        fake.add_event("embed_backlog")
        fake.add_event("source_changed", source_id="s3")
        await svc.tick(T0 + dt.timedelta(seconds=120), wait=True)
        await svc.tick(T0 + dt.timedelta(seconds=180), wait=True)
    assert [r[2] for r in starter.runs] == ["gbrain:key-2", "gbrain:key-4"]
    assert starter.runs[0][3]["source"] == "gbrain" and starter.runs[0][3]["brain"] == "global"
    stored = await backend.get("gbrain_events:wf:on_change")
    assert stored.state == {"cursor": "c0004", "initialized": True, "brain_id": "global"}
    assert stored.last_result == "0 run(s) started"


async def test_poller_earliest_replays_and_wake_brings_it_forward():
    fake = FakeGbrain()
    fake.add_event("facts_pending")
    starter = _Starter()
    step = {"id": "t", "type": "gbrain_events", "start_from": "earliest", "poll_interval_s": 600}
    async with fake.serve() as transport:
        _, backend, (svc,) = await _scheduled(transport, starter, step)
        await svc.tick(T0 + dt.timedelta(seconds=600), wait=True)
        assert len(starter.runs) == 1
        fake.add_event("facts_pending")
        later = T0 + dt.timedelta(seconds=605)
        assert await svc.tick(later, wait=True) == []
        assert await svc.fire_soon(GBRAIN_HANDLER, state_match={"brain_id": "team-x"}, now=later) == 0
        assert await svc.fire_soon(GBRAIN_HANDLER, state_match={"brain_id": "global"}, now=later) == 1
        await svc.tick(later, wait=True)
        assert len(starter.runs) == 2
        # The fire after a wake keeps its usual spacing.
        assert (await backend.get("gbrain_events:wf:t")).next_fire_at == later + dt.timedelta(seconds=600)


async def test_disabled_workflows_are_not_polled():
    fake = FakeGbrain()
    starter = _Starter()
    step = {"id": "t", "type": "gbrain_events", "start_from": "earliest"}
    async with fake.serve() as transport:
        _, backend, (svc,) = await _scheduled(transport, starter, step, enabled=False)
        fake.add_event("source_changed")
        await svc.tick(T0 + dt.timedelta(seconds=60), wait=True)
    assert (await backend.get("gbrain_events:wf:t")).last_result.startswith("skipped: workflow 'wf' is disabled")
    assert not any(n == "list_events" for n, _ in fake.calls)


async def test_each_poll_runs_on_one_replica():
    fake = FakeGbrain()
    fake.add_event("source_changed")
    starter = _Starter()
    step = {"id": "t", "type": "gbrain_events", "start_from": "earliest"}
    async with fake.serve() as transport:
        _, _, (a, b) = await _scheduled(transport, starter, step, replicas=2)
        due = T0 + dt.timedelta(seconds=60)
        fired = await a.tick(due, wait=True) + await b.tick(due, wait=True)
    assert len(fired) == 1 and len(starter.runs) == 1
    assert sum(1 for n, _ in fake.calls if n == "list_events") == 1


# ── wake ─────────────────────────────────────────────────────────────────────


def _wake_integration():
    return GbrainIntegration(_settings(GBRAIN_URL=URL, GBRAIN_WAKE_SECRET=WAKE), None)


def _headers(body: bytes, *, ts: float | None = None, nonce: str = "n-1", secret: str = WAKE) -> WakeHeaders:
    stamp = str(int(ts if ts is not None else time.time()))
    return WakeHeaders(stamp, nonce, sign_wake(secret, stamp, nonce, body))


class _Wake:
    def __init__(self) -> None:
        self.brains: list[str] = []

    async def __call__(self, brain_id: str) -> int:
        self.brains.append(brain_id)
        return 1


async def test_wake_accepts_a_signed_push_once():
    wake = _Wake()
    nonces = InMemoryClaimStore()
    body = json.dumps({"brain_id": "global", "cursor_hint": "c9"}).encode()
    out = await accept_wake(integration=_wake_integration(), wake=wake, nonce_store=nonces,
                            headers=_headers(body), body=body)
    assert out == {"accepted": True, "brain_id": "global", "triggers": 1}
    assert wake.brains == ["global"]
    with pytest.raises(WakeRejected, match="already used"):
        await accept_wake(integration=_wake_integration(), wake=wake, nonce_store=nonces,
                          headers=_headers(body), body=body)
    assert wake.brains == ["global"]


@pytest.mark.parametrize("change", ["stale", "signature", "body", "missing"])
async def test_wake_refuses_forged_or_stale_pushes(change):
    body = b'{"brain_id": "global"}'
    headers = _headers(body)
    if change == "stale":
        headers = _headers(body, ts=time.time() - 301)
    elif change == "signature":
        headers = _headers(body, secret="unit-test-wrong-secret")
    elif change == "missing":
        headers = WakeHeaders(headers.timestamp, None, headers.signature)
    sent = b'{"brain_id": "global", "x": 1}' if change == "body" else body
    with pytest.raises(WakeRejected):
        await accept_wake(integration=_wake_integration(), wake=_Wake(),
                          nonce_store=InMemoryClaimStore(), headers=headers, body=sent)


async def test_wake_without_a_secret_is_refused():
    body = b'{"brain_id": "global"}'
    with pytest.raises(WakeRejected, match="invalid wake signature"):
        await accept_wake(integration=GbrainIntegration(_settings(GBRAIN_URL=URL), None),
                          wake=None, nonce_store=None, headers=_headers(body), body=body)


async def test_wake_route_is_unauthenticated_but_signed(monkeypatch):
    from types import SimpleNamespace

    from httpx import ASGITransport, AsyncClient

    from app.api.app import create_app
    from app.core.config import get_settings

    get_settings.cache_clear()
    app = create_app()
    wake = _Wake()
    app.state.container = SimpleNamespace(
        brain=_wake_integration(), settings=get_settings(), wake_gbrain_triggers=wake,
        gbrain_wake_nonces=InMemoryClaimStore(),
    )
    body = b'{"brain_id": "global"}'
    h = _headers(body)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as c:
        r = await c.post("/api/v1/integrations/gbrain/wake", content=body, headers={
            "X-Gbrain-Timestamp": h.timestamp, "X-Gbrain-Nonce": h.nonce, "X-Gbrain-Signature": h.signature,
        })
        assert r.status_code == 202, r.text
        assert wake.brains == ["global"]
        bad = await c.post("/api/v1/integrations/gbrain/wake", content=body)
        assert bad.status_code == 401
    from app.api.middleware.auth import _UNPROTECTED_PATHS

    assert "/api/v1/integrations/gbrain/wake" in _UNPROTECTED_PATHS
