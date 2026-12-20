"""The trigger reconciler: self-healing of event-triggered workflows (GitHub
routing rules with ``reconcile: true``, ``sentry_trigger`` steps with
``reconcile: true``)."""
from __future__ import annotations

import asyncio
import uuid
from datetime import datetime, timedelta, timezone
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage
from pydantic import ValidationError

import app.core.container as container_module
from app.application.agent_availability import limits_from_runs, workflow_blocked_until
from app.application.github_events import GitHubEventRouter
from app.application.trigger_reconciler import TriggerReconciler, rebuild_github_event
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.graph_run import GraphRun
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.github.policy import Rule
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.mongo import DuplicateTriggerError
from app.infrastructure.persistence.reconcile_backend import InMemoryReconcileStore
from app.infrastructure.sentry.store import InMemorySentryDedupStore
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.github_fakes import FakeClient, configured, pull

RED = [{"name": "cloud-build", "status": "completed", "conclusion": "failure", "app": {"slug": "gcb"},
        "details_url": "https://ci/1"}]
GREEN = [{"name": "cloud-build", "status": "completed", "conclusion": "success"}]
PENDING = [{"name": "cloud-build", "status": "in_progress", "conclusion": None}]

RULE = {"name": "fix red deps", "events": ["check_run"], "conclusions": ["failure"], "pull_request": True,
        "branches": ["staging"], "authors": ["dependabot[bot]"], "action": "workflow",
        "workflow_id": "dependabot-fix", "reconcile": True}
WORKFLOW_STEPS = [{"id": "trigger", "type": "github_trigger"},
                  {"id": "fix", "type": "claude-agent", "agent_id": "coder"}]


class RunRepo:
    """The run repository as far as the reconciler and a triggered start look."""

    def __init__(self) -> None:
        self.runs: dict[str, GraphRun] = {}

    async def create(self, run: GraphRun) -> None:
        if run.trigger_message_id and any(
            r.graph_id == run.graph_id and r.trigger_message_id == run.trigger_message_id for r in self.runs.values()
        ):
            raise DuplicateTriggerError(run.graph_id, run.trigger_message_id)
        self.runs[run.id] = run

    async def update(self, run: GraphRun) -> None:
        self.runs[run.id] = run

    async def get(self, run_id: str) -> GraphRun | None:
        return self.runs.get(run_id)

    async def count_incomplete_by_trigger_prefix(self, graph_id: str, prefix: str) -> int:
        return sum(1 for r in self.runs.values() if r.graph_id == graph_id and r.status in ("running", "waiting_agent")
                   and (r.trigger_message_id or "").startswith(prefix))

    async def latest_triggered_run(self, graph_id: str, match: dict[str, Any]):
        found = [r for r in self.runs.values() if r.graph_id == graph_id
                 and all((r.state.get("trigger_payload") or {}).get(k) == v for k, v in match.items())]
        found.sort(key=lambda r: r.created_at)
        return (found[-1].id, found[-1].status) if found else None

    def finish(self, run_id: str, status: str, error: str | None = None) -> None:
        run = self.runs[run_id]
        run.status = status  # type: ignore[assignment]
        if error:
            run.state = {**run.state, "error": error}


class Limited:
    def __init__(self, limited: dict[str, datetime] | None = None) -> None:
        self.limited = limited or {}

    async def is_limited(self, agent_id: str) -> datetime | None:
        return self.limited.get(agent_id)


async def _github(rule=None, *, prs=None, check_runs=None, availability=None, store=None, runs=None, concurrency=1,
                  max_attempts=3):
    integ, _, client = await configured(client=FakeClient(
        prs=prs or {("acme/api", 7): pull()},
        check_runs=check_runs if check_runs is not None else {"abc123": list(RED)},
    ))
    await integ.save_policy({"rules": [rule or RULE]}, actor="t")
    runs = runs if runs is not None else RunRepo()
    store = store if store is not None else InMemoryReconcileStore()

    async def start_workflow(workflow_id, request, subject, trigger_info, message_id):
        run = GraphRun(id=str(uuid.uuid4()), graph_id=workflow_id, user_request=request, status="running",
                       state={"trigger_payload": subject, "trigger_info": trigger_info},
                       trigger_message_id=message_id)
        try:
            await runs.create(run)
        except DuplicateTriggerError:
            return None
        return run.id

    router = GitHubEventRouter(integ, start_workflow=start_workflow, reconcile_store=store)

    async def load_steps(workflow_id):
        return list(WORKFLOW_STEPS)

    async def list_workflows():
        return []

    rec = TriggerReconciler(
        store=store, run_repository=runs, load_steps=load_steps, list_workflows=list_workflows,
        github=integ, router=lambda: router, availability=availability, max_attempts=max_attempts,
        concurrency=concurrency,
    )
    return rec, router, runs, store, client, integ


# ── GitHub ───────────────────────────────────────────────────────────────────

def test_reconcile_rule_validation():
    assert Rule.model_validate(RULE).reconcile is True
    assert Rule.model_validate({k: v for k, v in RULE.items() if k != "reconcile"}).reconcile is False
    with pytest.raises(ValidationError, match="reconcile can replay only"):
        Rule.model_validate({**RULE, "events": ["push"]})
    with pytest.raises(ValidationError, match="pull requests only"):
        Rule.model_validate({**RULE, "pull_request": False})
    with pytest.raises(ValidationError, match="needs action workflow"):
        Rule.model_validate({**RULE, "action": "auto_merge", "workflow_id": ""})


async def test_starts_a_run_for_a_stale_red_pull_request_as_the_webhook_would():
    rec, router, runs, store, _, _ = await _github()
    status = await rec.reconcile_github()
    assert len(status.last_started) == 1
    run = runs.runs[status.last_started[0]]
    subject, info = run.state["trigger_payload"], run.state["trigger_info"]
    # the same subject shape a check_run delivery produces, enriched like one
    assert subject["event"] == "check_run" and subject["conclusion"] == "failure"
    assert subject["pr_number"] == 7 and subject["repo"] == "acme/api" and subject["sha"] == "abc123"
    assert subject["pr_author"] == "dependabot[bot]" and subject["check_name"] == "cloud-build"
    assert info["reconciled"] is True and info["rule"] == "fix red deps"
    assert run.trigger_message_id.startswith("reconcile/github/")
    item = await store.get("github:fix red deps:acme/api#7")
    assert item.attempts == 1 and item.last_run_id == run.id and item.version == "abc123"
    assert (await store.get_status("github")).total_started == 1


async def test_no_start_while_a_run_is_active_or_after_a_settled_run():
    rec, router, runs, store, _, _ = await _github(rule={**RULE, "dedup_window_seconds": 0})
    first = (await rec.reconcile_github()).last_started[0]
    status = await rec.reconcile_github()
    assert status.last_started == [] and status.last_skipped.get("active run") == 1
    runs.finish(first, "completed")
    status = await rec.reconcile_github()
    assert status.last_started == [] and status.last_skipped.get("last run completed") == 1
    # a success resets the count
    assert (await store.get("github:fix red deps:acme/api#7")).attempts == 0


async def test_runs_started_before_the_reconciler_existed_are_found():
    rec, router, runs, store, _, _ = await _github(rule={**RULE, "dedup_window_seconds": 0})
    old = GraphRun(id="old", graph_id="dependabot-fix", status="completed",
                   state={"trigger_payload": {"repo": "acme/api", "pr_number": 7, "sha": "abc123"}})
    runs.runs["old"] = old
    assert (await rec.reconcile_github()).last_started == []


async def test_respects_the_rule_dedup_window():
    rec, router, runs, store, _, _ = await _github()  # default window: 1 h
    first = (await rec.reconcile_github()).last_started[0]
    runs.finish(first, "failed", "agent crashed")
    status = await rec.reconcile_github()
    assert status.last_started == [] and status.last_skipped.get("duplicate") == 1


async def test_gives_up_after_max_attempts_and_comments_once():
    rec, router, runs, store, client, _ = await _github(rule={**RULE, "dedup_window_seconds": 0})
    for n in range(3):
        status = await rec.reconcile_github()
        assert len(status.last_started) == 1, n
        runs.finish(status.last_started[0], "failed", f"usage limit {n}")
    status = await rec.reconcile_github()
    assert status.last_started == [] and client.comments
    assert client.comments == [("acme/api", 7, client.comments[0][2])]
    assert client.comments[0][2].startswith("carrier gave up after 3 attempts: usage limit 2, needs a human")
    status = await rec.reconcile_github()
    assert status.last_started == [] and len(client.comments) == 1
    item = await store.get("github:fix red deps:acme/api#7")
    assert item.gave_up and item.last_error == "usage limit 2"
    assert [i.key for i in await store.list_gave_up()] == ["github:fix red deps:acme/api#7"]
    assert (await store.get_status("github")).total_given_up == 1


async def test_a_new_event_or_commit_resets_the_count():
    rec, router, runs, store, client, integ = await _github(rule={**RULE, "dedup_window_seconds": 0}, max_attempts=1)
    first = (await rec.reconcile_github()).last_started[0]
    runs.finish(first, "failed", "boom")
    await rec.reconcile_github()
    assert (await store.get("github:fix red deps:acme/api#7")).gave_up
    # A real check_run delivery for the same PR starts a run and resets the item.
    payload = {"action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
               "sender": {"login": "gcb[bot]"},
               "check_run": {**RED[0], "head_sha": "abc123", "check_suite": {"head_branch": "x"},
                             "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "x"}}]}}
    out = await router.accept("check_run", "real-1", payload)
    assert out["status"] == "processed" and out["outcomes"][0]["run_id"]
    item = await store.get("github:fix red deps:acme/api#7")
    assert item.attempts == 0 and not item.gave_up and item.last_started_by == "event"
    runs.finish(item.last_run_id, "failed", "again")
    assert len((await rec.reconcile_github()).last_started) == 1
    # A new commit resets too.
    run_id = (await store.get("github:fix red deps:acme/api#7")).last_run_id
    runs.finish(run_id, "failed", "again")
    await rec.reconcile_github()
    assert (await store.get("github:fix red deps:acme/api#7")).gave_up
    client.prs[("acme/api", 7)] = pull(sha="def456")
    client.check_runs["def456"] = list(RED)
    assert len((await rec.reconcile_github()).last_started) == 1
    item = await store.get("github:fix red deps:acme/api#7")
    assert item.version == "def456" and item.attempts == 1 and not item.gave_up


async def test_skips_while_the_agent_is_usage_limited():
    until = datetime.now(timezone.utc) + timedelta(hours=2)
    rec, *_ = await _github(availability=Limited({"coder": until}))
    status = await rec.reconcile_github()
    assert status.last_started == [] and status.last_skipped == {"agent usage-limited": 1}


async def test_only_matching_rebuilt_events_start():
    rec, *_ = await _github(check_runs={"abc123": list(GREEN)})
    assert (await rec.reconcile_github()).last_skipped == {"rule does not match": 1}
    rec, *_ = await _github(check_runs={"abc123": list(PENDING)})
    assert (await rec.reconcile_github()).last_skipped == {"checks still running": 1}
    rec, *_ = await _github(prs={("acme/api", 7): pull(author="someone")})
    assert (await rec.reconcile_github()).last_candidates == 0
    rec, *_ = await _github(rule={k: v for k, v in RULE.items() if k != "reconcile"})
    assert (await rec.reconcile_github()).last_candidates == 0


async def test_one_pull_request_at_a_time_per_workflow():
    prs = {("acme/api", 7): pull(7), ("acme/api", 8): pull(8)}
    rec, router, runs, *_ = await _github(prs=prs)
    status = await rec.reconcile_github()
    assert len(status.last_started) == 1 and status.last_skipped == {"concurrency": 1}
    assert runs.runs[status.last_started[0]].state["trigger_payload"]["pr_number"] == 7
    # still running: the next pass starts nothing
    assert (await rec.reconcile_github()).last_started == []
    runs.finish(status.last_started[0], "completed")
    status = await rec.reconcile_github()
    assert [runs.runs[r].state["trigger_payload"]["pr_number"] for r in status.last_started] == [8]


async def test_concurrent_passes_never_start_twice():
    store, runs = InMemoryReconcileStore(), RunRepo()
    rec_a, router_a, *_ , integ = await _github(store=store, runs=runs)
    # A second replica sharing the stores and the claims (GitHub's claim store
    # is what makes the start idempotent across replicas).
    rec_b, router_b, *_ = await _github(store=store, runs=runs)
    router_b._github = integ
    rec_b._github = integ
    a, b = await asyncio.gather(rec_a.reconcile_github(), rec_b.reconcile_github())
    assert len(a.last_started) + len(b.last_started) == 1
    assert len(runs.runs) == 1


def test_rebuilt_pull_request_event():
    rule = Rule.model_validate({**RULE, "events": ["pull_request"], "conclusions": [], "actions": ["opened"]})
    event, payload = rebuild_github_event(rule, "acme/api", 42, pull(), [])
    assert event == "pull_request" and payload["action"] == "opened" and payload["installation"]["id"] == 42
    suite_rule = Rule.model_validate({**RULE, "events": ["check_suite"]})
    event, payload = rebuild_github_event(suite_rule, "acme/api", 42, pull(), list(RED))
    assert event == "check_suite" and payload["check_suite"]["conclusion"] == "failure"
    assert rebuild_github_event(Rule.model_validate(RULE), "acme/api", 42, pull(), []) == (
        "no checks reported for the head commit"
    )


# ── agent availability ───────────────────────────────────────────────────────

async def test_limits_from_running_runs():
    now = datetime.now(timezone.utc)
    later = now + timedelta(hours=1)
    limits = limits_from_runs([
        {"pause": {"agent_id": "coder", "resume_at": later}, "limited": [], "quota": []},
        {"pause": None, "limited": [{"agent:qa": later.isoformat(), "pool:p1": now - timedelta(minutes=1)}],
         "quota": [{"agent_id": "acp", "resume_at": None, "since": now.isoformat()}]},
    ], now)
    assert limits["agent:coder"] == later and limits["agent:qa"] == later
    assert "pool:p1" not in limits and limits["agent:acp"] > now

    class Avail:
        async def is_limited(self, agent_id):
            return limits.get(f"agent:{agent_id}")

    steps = [{"id": "d", "type": "dynamic", "agent_pool": [{"agent_id": "qa"}, {"agent_id": "free"}]}]
    assert await workflow_blocked_until(Avail(), steps) is None
    steps = [{"id": "d", "type": "dynamic", "agent_pool": [{"agent_id": "qa"}, {"agent_id": "coder"}]}]
    assert (await workflow_blocked_until(Avail(), steps))[0] == later


async def test_run_state_availability_reads_pause_and_runner_limits():
    from app.application.agent_availability import RunStateAgentAvailability
    from app.domain.models.runner import AgentLimit

    later = datetime.now(timezone.utc) + timedelta(hours=1)
    repo = MagicMock()
    repo.running_usage_limits = AsyncMock(return_value=[
        {"pause": {"agent_id": "coder", "resume_at": later}, "limited": [], "quota": []},
    ])
    agents = MagicMock()
    agents.get = AsyncMock(side_effect=lambda aid: MagicMock(
        default_runtime="runner", runner_id="r1", acp_agent="codex", pool_id=None,
    ) if aid == "codex-agent" else None)
    hub = MagicMock()
    hub.active_limit = AsyncMock(return_value=AgentLimit(until=later, kind="usage_limit", message="m",
                                                         updated_at=datetime.now(timezone.utc)))
    avail = RunStateAgentAvailability(repo, agents, hub)
    assert await avail.is_limited("coder") == later
    assert await avail.is_limited("codex-agent") == later
    hub.active_limit = AsyncMock(return_value=None)
    assert await avail.is_limited("codex-agent") is None
    assert await avail.is_limited("free") is None


# ── Sentry ───────────────────────────────────────────────────────────────────

SENTRY_STEPS = [
    {"id": "trigger", "type": "sentry_trigger", "actions": ["created"], "projects": ["backend"],
     "levels": ["error"], "reconcile": True},
    {"id": "fix", "type": "claude-agent", "agent_id": "coder"},
]


def _issue(issue_id="4711", project="backend", level="error", first_seen="2026-12-01T00:00:00Z"):
    return {"id": issue_id, "shortId": f"BACKEND-{issue_id}", "title": "KeyError", "level": level,
            "status": "unresolved", "project": {"slug": project, "id": "9"}, "permalink": "https://s/1",
            "firstSeen": first_seen}


class FakeSentryClient:
    def __init__(self, issues) -> None:
        self.issues = issues
        self.comments: list[tuple[str, str]] = []
        self.queries: list[str] = []

    async def list_issues(self, query="is:unresolved", *, limit=100, stats_period=""):
        self.queries.append(query)
        return list(self.issues)

    async def comment(self, issue_id, text):
        self.comments.append((issue_id, text))
        return {}


def _sentry_container(client: FakeSentryClient, steps=None, *, limited=None) -> tuple[ApplicationContainer, RunRepo]:
    steps = steps or SENTRY_STEPS
    runs = RunRepo()
    backend = MagicMock()
    backend.get = AsyncMock(return_value=WorkflowDefinition(id="sentry-fix", name="sentry-fix", steps=list(steps)))
    registered = MagicMock()
    registered.steps = steps
    registered.enabled = True
    sentry = MagicMock()
    sentry.client = AsyncMock(return_value=client)
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    c = ApplicationContainer(
        settings=Settings(mcp_datasources_enabled=False, SENTRY_DEDUP_WINDOW_SECONDS=0),
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({"sentry-fix": registered}),
        mongo_provider=MagicMock(),
        run_repository=runs,
        openhands=MagicMock(spec=OpenHandsAdapter),
        workflow_backend=backend,
        sentry=sentry,
        sentry_dedup=InMemorySentryDedupStore(),
        trigger_reconcile_store=InMemoryReconcileStore(),
        agent_availability=Limited(limited),
    )
    return c, runs


@pytest.fixture
def no_execution(monkeypatch):
    async def fake_stream(runner, run, repo, initial_state, base_url=None):
        return None

    monkeypatch.setattr(container_module, "stream_graph_to_pause", fake_stream)


async def test_sentry_reconcile_starts_unhandled_issues_with_the_webhook_shape(no_execution):
    client = FakeSentryClient([_issue("2", first_seen="2026-12-02T00:00:00Z"), _issue("1"),
                               _issue("3", project="frontend"), _issue("4", level="warning")])
    c, runs = _sentry_container(client)
    status = await c.trigger_reconciler().reconcile_sentry()
    assert len(status.last_started) == 1 and status.last_candidates == 2
    run = runs.runs[status.last_started[0]]
    issue = run.state["trigger_payload"]
    assert issue["issue_id"] == "1" and issue["action"] == "created" and issue["project"] == "backend"
    assert run.state["trigger_info"]["reconciled"] is True
    assert client.queries == ["is:unresolved"]


async def test_sentry_reconcile_caps_attempts_comments_once_and_resets_on_webhook(no_execution):
    client = FakeSentryClient([_issue("1")])
    c, runs = _sentry_container(client)
    c.settings.reconcile_max_attempts = 2
    rec = c.trigger_reconciler()
    for _ in range(2):
        started = (await rec.reconcile_sentry()).last_started
        assert len(started) == 1
        runs.finish(started[0], "failed", "quota")
    assert (await rec.reconcile_sentry()).last_started == []
    assert client.comments == [("1", client.comments[0][1])]
    assert client.comments[0][1].startswith("carrier gave up after 2 attempts: quota, needs a human")
    await rec.reconcile_sentry()
    assert len(client.comments) == 1
    # A real webhook for the issue starts a run and resets the item.
    payload = {"action": "unresolved", "data": {"issue": _issue("1")}}
    from app.infrastructure.sentry import trigger as st

    steps = [{**SENTRY_STEPS[0], "actions": ["created", "unresolved"]}, SENTRY_STEPS[1]]
    c.yaml_graph_registry.get("sentry-fix").steps = steps
    assert st.normalize("issue", payload) is not None
    assert (await c.dispatch_sentry_webhook("issue", payload))["runs"] == 1
    item = await c.trigger_reconcile_store.get("sentry:sentry-fix:trigger:1")
    assert item.attempts == 0 and not item.gave_up and item.last_started_by == "event"


async def test_sentry_reconcile_skips_active_runs_and_limited_agents(no_execution):
    client = FakeSentryClient([_issue("1")])
    c, runs = _sentry_container(client)
    rec = c.trigger_reconciler()
    assert len((await rec.reconcile_sentry()).last_started) == 1
    status = await rec.reconcile_sentry()
    assert status.last_started == [] and status.last_skipped == {"active run": 1}
    c2, _ = _sentry_container(client, limited={"coder": datetime.now(timezone.utc) + timedelta(hours=1)})
    status = await c2.trigger_reconciler().reconcile_sentry()
    assert status.last_started == [] and status.last_skipped == {"agent usage-limited": 1}


async def test_sentry_reconcile_respects_the_dedup_window(no_execution):
    client = FakeSentryClient([_issue("1")])
    c, runs = _sentry_container(client, steps=[{**SENTRY_STEPS[0], "dedup_window_seconds": 3600}, SENTRY_STEPS[1]])
    rec = c.trigger_reconciler()
    first = (await rec.reconcile_sentry()).last_started[0]
    runs.finish(first, "failed", "x")
    status = await rec.reconcile_sentry()
    assert status.last_started == [] and status.last_skipped == {"duplicate": 1}


async def test_reconcile_status_endpoint_shape(no_execution):
    client = FakeSentryClient([_issue("1")])
    c, _ = _sentry_container(client)
    await c.trigger_reconciler().reconcile_sentry()
    out = await c.trigger_reconciler().describe(settings=c.settings)
    assert out["sentry"]["total_started"] == 1 and out["sentry"]["last_reconcile_at"]
    assert out["github"]["last_reconcile_at"] is None and out["gave_up"] == []
    assert out["settings"]["max_attempts"] == 3 and out["settings"]["concurrency"] == 1


def test_system_schedules_are_registered():
    client = FakeSentryClient([])
    c, _ = _sentry_container(client)
    c._build_schedules()
    assert "sys.sentry_reconcile" in c.schedules.handlers()
    assert "sys.github_reconcile" not in c.schedules.handlers()  # no GitHub integration


# ── REST calls the reconciler and on_finish use ──────────────────────────────

async def test_rest_remove_label_and_list_pulls():
    import httpx

    from app.infrastructure.github.client import GitHubRestClient

    seen: list[tuple[str, str, dict]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append((request.method, request.url.path, dict(request.url.params)))
        if request.method == "DELETE" and request.url.path.endswith("/labels/carrier fixing"):
            return httpx.Response(404, json={"message": "Label does not exist"})
        if request.method == "DELETE":
            return httpx.Response(200, json=[])
        return httpx.Response(200, json=[pull(7)])

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))

    class Provider:
        api_url = "https://api.github.test"

        def http_client(self):
            return http, False

        async def installation_token(self, installation_id=None):
            return "ghs_unit-test-token"

        def invalidate(self, installation_id=None):
            return None

    client = GitHubRestClient(Provider(), 42)  # type: ignore[arg-type]
    assert await client.remove_label("acme/api", 7, "carrier-fixing") is True
    assert await client.remove_label("acme/api", 7, "carrier fixing") is False
    pulls = await client.list_pulls("acme/api", base="staging")
    assert [p["number"] for p in pulls] == [7]
    assert seen[0][:2] == ("DELETE", "/repos/acme/api/issues/7/labels/carrier-fixing")
    assert seen[-1][1] == "/repos/acme/api/pulls" and seen[-1][2]["state"] == "open"
    assert seen[-1][2]["base"] == "staging"
    await http.aclose()


async def test_sentry_list_issues():
    import httpx

    from app.infrastructure.sentry.client import SentryClient

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/api/0/organizations/acme/issues/"
        assert request.url.params["query"] == "is:unresolved" and request.url.params["limit"] == "100"
        return httpx.Response(200, json=[_issue("1"), "junk"])

    client = SentryClient("https://sentry.test", "acme", "sntrys_unit-test", transport=httpx.MockTransport(handler))
    assert [i["id"] for i in await client.list_issues(limit=500)] == ["1"]
