"""GitHub events: normalisation, update-type detection, rule matching, the
auto-merge guards, the event router and the webhook route (real HMAC)."""
from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
from unittest.mock import AsyncMock, MagicMock

import pytest
from httpx import ASGITransport, AsyncClient, ConnectError, ConnectTimeout, MockTransport, Request, Response
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage
from pydantic import ValidationError

import app.core.container as container_module
from app.api.app import create_app
from app.application.github_events import GitHubEventRouter, auto_merge
from app.core.container import ApplicationContainer
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.github import events as ev
from app.infrastructure.github import update_type as ut
from app.infrastructure.github.client import GitHubRestClient
from app.infrastructure.github.policy import AutoMergePolicy, GitHubPolicy, Rule, first_match, matches, merge_refusal
from app.infrastructure.integrations.github_app import GitHubAppTokenProvider
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.github_fakes import GREEN, NO_STATUS, WEBHOOK_SECRET, FakeClient, configured, pull, settings

DEPENDABOT_PATCH_MSG = """Bump httpx from 0.28.0 to 0.28.1

---
updated-dependencies:
- dependency-name: httpx
  dependency-version: 0.28.1
  dependency-type: direct:production
  update-type: version-update:semver-patch
...
"""


def _check_run(conclusion="success", prs=(7,), branch="dependabot/uv/httpx-0.28.1", sha="abc123", inst=42):
    return {
        "action": "completed",
        "installation": {"id": inst},
        "repository": {"full_name": "acme/api"},
        "sender": {"login": "cloud-build[bot]"},
        "check_run": {
            "name": "cloud-build", "head_sha": sha, "status": "completed", "conclusion": conclusion,
            "details_url": "https://console.cloud.google.com/cloud-build/builds/1",
            "app": {"slug": "google-cloud-build"},
            "check_suite": {"head_branch": branch},
            "pull_requests": [{"number": n, "base": {"ref": "staging"}, "head": {"ref": branch}} for n in prs],
        },
    }


# ── normalisation ────────────────────────────────────────────────────────────

def test_check_run_becomes_one_subject_per_pull_request_or_the_branch():
    subjects = ev.subjects("check_run", _check_run(prs=(7, 8)), "d-1")
    assert [s["pr_number"] for s in subjects] == [7, 8]
    assert subjects[0]["base_branch"] == "staging" and subjects[0]["conclusion"] == "success"
    assert subjects[0]["installation_id"] == "42" and subjects[0]["delivery_id"] == "d-1"
    branch = ev.subjects("check_run", _check_run(conclusion="failure", prs=(), branch="staging"))
    assert len(branch) == 1 and branch[0]["pr_number"] is None and branch[0]["branch"] == "staging"
    assert ev.subjects("check_run", {**_check_run(), "action": "created"}) == []


def test_push_pull_request_and_dependabot_alert_subjects():
    base = {"installation": {"id": 42}, "repository": {"full_name": "acme/api"}}
    push = ev.subjects("push", {**base, "ref": "refs/heads/staging", "after": "f00"})
    assert push[0]["branch"] == "staging" and push[0]["sha"] == "f00"
    assert ev.subjects("push", {**base, "ref": "refs/tags/v1"}) == []
    pr = ev.subjects("pull_request", {**base, "action": "opened", "pull_request": pull()})
    assert pr[0]["pr_author"] == "dependabot[bot]" and pr[0]["base_branch"] == "staging"
    alert = ev.subjects("dependabot_alert", {**base, "action": "created", "alert": {
        "number": 3, "state": "open", "html_url": "u", "dependency": {"package": {"name": "jinja2"}},
        "security_advisory": {"severity": "high"}}})
    assert (alert[0]["alert_number"], alert[0]["alert_package"], alert[0]["alert_severity"]) == (3, "jinja2", "high")


# ── update type ──────────────────────────────────────────────────────────────

def test_update_type_from_dependabot_commit_metadata_takes_the_largest():
    assert ut.detect(title="x", branch="b", commit_message=DEPENDABOT_PATCH_MSG) == ut.UpdateType("patch", "metadata")
    grouped = DEPENDABOT_PATCH_MSG + "- dependency-name: ruff\n  update-type: version-update:semver-minor\n"
    assert ut.detect(title="x", branch="b", commit_message=grouped).value == "minor"
    with_major = grouped + "- dependency-name: pydantic\n  update-type: version-update:semver-major\n"
    assert ut.detect(title="x", branch="b", commit_message=with_major).value == "major"


def test_update_type_from_group_name_needs_a_configured_group():
    groups = {"minor-and-patch": "minor"}
    by_title = ut.detect(title="Bump the minor-and-patch group across 1 directory with 3 updates", branch="x", groups=groups)
    assert by_title == ut.UpdateType("minor", "group")
    by_branch = ut.detect(title="Bump deps", branch="dependabot/uv/minor-and-patch-1a2b3c4d5e", groups=groups)
    assert by_branch.value == "minor"
    # Not configured: unknown, so major.
    assert ut.detect(title="Bump the everything group", branch="x", groups=groups) == ut.UpdateType("major", "fallback")


@pytest.mark.parametrize("title,expected", [
    ("Bump httpx from 0.28.0 to 0.28.1", "minor"),    # 0.x: second component is "major"
    ("Bump requests from 2.31.0 to 2.31.1", "patch"),
    ("Bump requests from 2.31.0 to 2.32.0", "minor"),
    ("Bump requests from 2.31.0 to 3.0.0", "major"),
    ("Bump lodash from 4.17.20 to 4.17.21 in /web", "patch"),
    ("Bump websockets from 13.1 to 16.0", "major"),
    ("Bump foo from 0.4.0 to 0.5.0", "major"),
    ("chore(deps): bump actions/checkout from v4 to v5", "major"),
    ("Update rails requirement from ~> 6.0 to ~> 7.0", "major"),
    ("Some random title", "major"),
])
def test_update_type_from_title_is_conservative(title, expected):
    assert ut.detect(title=title, branch="dependabot/x").value == expected


def test_unparseable_versions_fall_back_to_major():
    result = ut.detect(title="Bump foo from abc to def", branch="dependabot/x")
    assert result == ut.UpdateType("major", "fallback")


# ── rules ────────────────────────────────────────────────────────────────────

MERGE_RULE = Rule(name="merge", events=["check_run"], conclusions=["success"], branches=["staging"],
                  authors=["dependabot[bot]", "carrier-bot[bot]"], update_types=["patch", "minor"], action="auto_merge")
FIX_RULE = Rule(name="fix", events=["check_run"], conclusions=["failure"], pull_request=True, action="workflow",
                workflow_id="fix-pr")
STAGING_RULE = Rule(name="staging", events=["check_run"], conclusions=["failure"], pull_request=False,
                    branches=["staging"], action="workflow", workflow_id="fix-staging")
MAJOR_RULE = Rule(name="major", events=["check_run"], conclusions=["success"], update_types=["major"],
                  authors=["dependabot[bot]"], action="workflow", workflow_id="review-major")


def _subject(**kw):
    s = ev.subjects("check_run", _check_run())[0]
    s.update(pr_author="dependabot[bot]", update_type="patch")
    s.update(kw)
    return s


def test_rule_matching_filters():
    assert matches(MERGE_RULE, _subject())
    assert not matches(MERGE_RULE, _subject(conclusion="failure"))
    assert not matches(MERGE_RULE, _subject(base_branch="main"))
    assert not matches(MERGE_RULE, _subject(pr_author="mallory"))
    assert not matches(MERGE_RULE, _subject(update_type="major"))
    assert not matches(MERGE_RULE.model_copy(update={"enabled": False}), _subject())
    assert matches(Rule(name="r", repos=["acme/*"], action="auto_merge"), _subject())
    assert not matches(Rule(name="r", repos=["other/*"], action="auto_merge"), _subject())
    # Rules on a pull request's branch look at its base; otherwise at the branch.
    branch = ev.subjects("check_run", _check_run(conclusion="failure", prs=(), branch="staging"))[0]
    assert matches(STAGING_RULE, branch) and not matches(FIX_RULE, branch)
    assert matches(FIX_RULE, _subject(conclusion="failure")) and not matches(STAGING_RULE, _subject(conclusion="failure"))


def test_first_matching_rule_wins():
    policy = GitHubPolicy(rules=[MERGE_RULE, FIX_RULE, MAJOR_RULE, STAGING_RULE])
    assert first_match(policy, _subject()).name == "merge"
    assert first_match(policy, _subject(update_type="major")).name == "major"
    assert first_match(policy, _subject(conclusion="failure")).name == "fix"
    assert first_match(policy, _subject(conclusion="cancelled")) is None


def test_policy_refuses_unsafe_or_incomplete_configuration():
    with pytest.raises(ValidationError, match="never allowed"):
        AutoMergePolicy(base_branches=["staging", "main"])
    with pytest.raises(ValidationError, match="only"):
        AutoMergePolicy(base_branches=["staging"], update_types=["patch", "major"])
    with pytest.raises(ValidationError, match="exact names"):
        AutoMergePolicy(base_branches=["*"])
    with pytest.raises(ValidationError, match="workflow_id"):
        Rule(name="x", action="workflow")
    with pytest.raises(ValidationError, match="unknown events"):
        Rule(name="x", events=["release"], action="auto_merge")
    with pytest.raises(ValidationError, match="unique"):
        GitHubPolicy(rules=[MERGE_RULE, MERGE_RULE])


# ── auto-merge guards ────────────────────────────────────────────────────────

AM = AutoMergePolicy(base_branches=["staging"], authors=["dependabot[bot]", "carrier-bot[bot]"])


def test_merge_allowed_only_when_every_guard_holds():
    assert merge_refusal(AM, pull(), "patch", GREEN, NO_STATUS) is None
    assert merge_refusal(AM, pull(author="carrier-bot[bot]"), "minor", GREEN, {"state": "success", "total_count": 1}) is None


@pytest.mark.parametrize("pr,update,checks,status,reason", [
    (pull(base="develop"), "patch", GREEN, NO_STATUS, "not in the auto-merge allowlist"),
    (pull(author="octocat"), "patch", GREEN, NO_STATUS, "author 'octocat'"),
    (pull(), "major", GREEN, NO_STATUS, "major update"),
    (pull(), "", GREEN, NO_STATUS, "unknown update"),
    (pull(), "patch", [{"name": "cloud-build", "status": "completed", "conclusion": "failure"}], NO_STATUS, "concluded failure"),
    (pull(), "patch", [{"name": "cloud-build", "status": "in_progress"}], NO_STATUS, "still in_progress"),
    (pull(), "patch", GREEN + [{"name": "lint", "status": "completed", "conclusion": "timed_out"}], NO_STATUS, "timed_out"),
    (pull(), "patch", [], NO_STATUS, "no checks"),
    (pull(), "patch", GREEN, {"state": "failure", "total_count": 1}, "commit status is failure"),
    (pull(), "patch", GREEN, {"state": "pending", "total_count": 2}, "commit status is pending"),
    (pull(draft=True), "patch", GREEN, NO_STATUS, "draft"),
    (pull(state="closed"), "patch", GREEN, NO_STATUS, "not open"),
    (pull(mergeable=False), "patch", GREEN, NO_STATUS, "not mergeable"),
])
def test_merge_refused(pr, update, checks, status, reason):
    assert reason in (merge_refusal(AM, pr, update, checks, status) or "")


def test_main_is_refused_even_if_the_policy_was_tampered_with():
    tampered = AutoMergePolicy.model_construct(base_branches=["main", "master"], authors=["dependabot[bot]"],
                                               update_types=["patch"], merge_method="squash")
    for base in ("main", "Master"):
        assert "never allowed" in merge_refusal(tampered, pull(base=base), "patch", GREEN, NO_STATUS)


async def test_auto_merge_reads_github_fresh_and_pins_the_head_sha():
    client = FakeClient(commits={"abc123": DEPENDABOT_PATCH_MSG})
    out = await auto_merge(client, "acme/api", 7, GitHubPolicy(auto_merge=AM))
    assert out["merged"] and out["update_type"] == "patch" and out["update_type_source"] == "metadata"
    assert client.merged == [("acme/api", 7, "abc123", "squash")]


async def test_auto_merge_refuses_major_from_metadata_although_the_title_says_patch():
    msg = DEPENDABOT_PATCH_MSG.replace("semver-patch", "semver-major")
    client = FakeClient(commits={"abc123": msg})
    out = await auto_merge(client, "acme/api", 7, GitHubPolicy(auto_merge=AM))
    assert not out["merged"] and "major" in out["reason"] and client.merged == []


# ── router ───────────────────────────────────────────────────────────────────

async def _router(rules, client=None, start=None):
    integ, _, client = await configured(client=client)
    await integ.save_policy({"rules": [r.model_dump() for r in rules], "auto_merge": AM.model_dump()}, actor=None)
    started = []

    async def start_workflow(workflow_id, request, subject, info, message_id):
        started.append((workflow_id, request, subject, info, message_id))
        return f"run-{len(started)}"

    return GitHubEventRouter(integ, start_workflow=start or start_workflow), integ, client, started


async def test_green_dependabot_patch_is_auto_merged():
    router, _, client, started = await _router([MERGE_RULE, FIX_RULE], FakeClient(commits={"abc123": DEPENDABOT_PATCH_MSG}))
    result = await router.accept("check_run", "d-1", _check_run())
    assert result["status"] == "processed"
    assert result["outcomes"][0]["rule"] == "merge" and result["outcomes"][0]["merged"]
    assert client.merged == [("acme/api", 7, "abc123", "squash")] and started == []


async def test_red_check_on_pr_starts_the_fix_workflow_with_the_subject():
    router, _, client, started = await _router([MERGE_RULE, FIX_RULE])
    result = await router.accept("check_run", "d-2", _check_run(conclusion="failure"))
    assert result["outcomes"][0] == {"rule": "fix", "action": "workflow", "workflow_id": "fix-pr", "run_id": "run-1", "reason": None}
    wf, request, subject, info, message_id = started[0]
    assert wf == "fix-pr" and subject["pr_author"] == "dependabot[bot]" and subject["pr_number"] == 7
    assert info["source"] == "github" and info["rule"] == "fix" and message_id == "github/d-2/fix/7"
    assert "acme/api#7" in request and client.merged == []


async def test_major_update_is_escalated_not_merged():
    msg = DEPENDABOT_PATCH_MSG.replace("semver-patch", "semver-major")
    router, _, client, started = await _router([MERGE_RULE, MAJOR_RULE], FakeClient(commits={"abc123": msg}))
    result = await router.accept("check_run", "d-3", _check_run())
    assert result["outcomes"][0]["rule"] == "major" and started[0][0] == "review-major"
    assert client.merged == []


async def test_red_build_on_staging_starts_a_workflow():
    router, _, _, started = await _router([FIX_RULE, STAGING_RULE])
    await router.accept("check_run", "d-4", _check_run(conclusion="failure", prs=(), branch="staging"))
    assert [s[0] for s in started] == ["fix-staging"]


async def test_redelivered_delivery_is_processed_once():
    router, _, client, _ = await _router([MERGE_RULE], FakeClient(commits={"abc123": DEPENDABOT_PATCH_MSG}))
    assert (await router.accept("check_run", "same-guid", _check_run()))["status"] == "processed"
    assert await router.accept("check_run", "same-guid", _check_run()) == {"status": "duplicate"}
    assert len(client.merged) == 1


async def test_a_rule_starts_one_run_per_pr_and_commit_and_gives_the_claim_back_on_failure():
    router, _, _, started = await _router([FIX_RULE])
    await router.accept("check_run", "d-a", _check_run(conclusion="failure"))
    second = await router.accept("check_run", "d-b", _check_run(conclusion="failure"))
    assert second["outcomes"][0]["reason"] == "duplicate" and len(started) == 1
    await router.accept("check_run", "d-c", _check_run(conclusion="failure", sha="new-sha"))
    assert len(started) == 2

    failing = AsyncMock(side_effect=[None, "run-x"])
    router2, _, _, _ = await _router([FIX_RULE], start=failing)
    assert (await router2.accept("check_run", "d-1", _check_run(conclusion="failure")))["outcomes"][0]["reason"] == "not started"
    assert (await router2.accept("check_run", "d-2", _check_run(conclusion="failure")))["outcomes"][0]["run_id"] == "run-x"


async def test_events_of_unknown_or_suspended_installations_are_ignored():
    router, integ, client, started = await _router([FIX_RULE])
    result = await router.accept("check_run", "d-1", _check_run(conclusion="failure", inst=999))
    assert result["status"] == "ignored" and started == []
    await integ.installations.upsert(42, {"suspended": True})
    assert (await router.accept("check_run", "d-2", _check_run(conclusion="failure")))["status"] == "ignored"


async def test_installation_events_sync_through_the_router():
    router, integ, _, _ = await _router([])
    result = await router.accept("installation_repositories", "d-1", {
        "action": "added", "installation": {"id": 42}, "repositories_added": [{"full_name": "acme/web"}],
    })
    assert result == {"status": "synced", "result": "repositories_added"}
    assert (await integ.installations.get(42)).repositories == ["acme/api", "acme/web"]


# ── webhook route (real HMAC) ────────────────────────────────────────────────

def _container(integ) -> ApplicationContainer:
    repo = AsyncMock(spec=MongoGraphRunRepository)
    backend = MagicMock()
    backend.get = AsyncMock(return_value=WorkflowDefinition(id="fix-pr", name="fix-pr", steps=[
        {"id": "trigger", "type": "github_trigger"},
        {"id": "fix", "type": "llm", "output_key": "answer", "user_template": "{github_event.pr_title}"},
    ]))
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    return ApplicationContainer(
        settings=settings(BASE_URL="https://carrier.example.com", UI_BASE_URL="https://ui.example.com"),
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({}),
        mongo_provider=MagicMock(),
        run_repository=repo,
        openhands=MagicMock(spec=OpenHandsAdapter),
        workflow_backend=backend,
        github=integ,
    )


async def _post(container, payload, *, event="check_run", delivery="d-1", secret=WEBHOOK_SECRET):
    body = json.dumps(payload).encode()
    headers = {
        "Content-Type": "application/json",
        "X-GitHub-Event": event,
        "X-GitHub-Delivery": delivery,
        "X-Hub-Signature-256": "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest(),
    }
    app = create_app()
    app.state.container = container
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        return await c.post("/api/v1/integrations/github/events", content=body, headers=headers)


@pytest.fixture
def no_execution(monkeypatch):
    started = []

    async def fake_stream(runner, run, repo, initial_state, base_url=None):
        started.append((run, initial_state))
        run.status = "completed"

    monkeypatch.setattr(container_module, "stream_graph_to_pause", fake_stream)
    return started


async def test_webhook_route_verifies_hmac_dedupes_and_starts_the_workflow(no_execution):
    integ, _, _ = await configured()
    await integ.save_policy({"rules": [FIX_RULE.model_dump()]}, actor=None)
    container = _container(integ)

    bad = await _post(container, _check_run(conclusion="failure"), secret="wrong")
    assert bad.status_code == 401

    resp = await _post(container, _check_run(conclusion="failure"), delivery="guid-1")
    assert resp.status_code == 202 and resp.json() == {"status": "accepted", "subjects": 1}
    await asyncio.gather(*list(container.background_runs))
    await asyncio.gather(*list(container.background_runs))
    assert len(no_execution) == 1
    run, initial = no_execution[0]
    assert run.graph_id == "fix-pr" and initial["trigger_payload"]["pr_number"] == 7
    assert initial["trigger_info"]["source"] == "github" and run.trigger_message_id == "github/guid-1/fix/7"

    again = await _post(container, _check_run(conclusion="failure"), delivery="guid-1")
    assert again.status_code == 202 and again.json() == {"status": "duplicate"}
    pong = await _post(container, {"zen": "hi", "hook_id": 1}, event="ping", delivery="guid-2")
    assert pong.json() == {"status": "pong"}


async def test_setup_callback_route_redirects_to_the_ui():
    integ, _, _ = await configured()
    container = _container(integ)
    app = create_app()
    app.state.container = container
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        url = (await c.get("/api/v1/integrations/github/install-url")).json()["url"]
        state = url.split("state=", 1)[1]
        ok = await c.get(f"/api/v1/integrations/github/setup?installation_id=42&setup_action=install&state={state}")
        bad = await c.get("/api/v1/integrations/github/setup?installation_id=42&setup_action=install&state=forged.sig")
    # 42 was connected already, so "updated".
    assert ok.status_code == 302 and ok.headers["location"] == "https://ui.example.com/#github-setup-updated"
    assert bad.status_code == 302 and bad.headers["location"] == "https://ui.example.com/#github-setup-error"


async def test_settings_routes_never_return_secrets():
    integ, _, _ = await configured()
    app = create_app()
    app.state.container = _container(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        view = (await c.get("/api/v1/integrations/github")).json()
        policy = await c.put("/api/v1/integrations/github/policy", json={"auto_merge": {"base_branches": ["main"]}})
    assert WEBHOOK_SECRET not in json.dumps(view)
    assert view["webhook_url"] == "https://carrier.example.com/api/v1/integrations/github/events"
    assert view["setup_url"] == "https://carrier.example.com/api/v1/integrations/github/setup"
    assert policy.status_code == 422 and "never allowed" in policy.json()["detail"]


async def test_github_trigger_step_republishes_the_subject():
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    step = {"id": "trigger", "type": "github_trigger"}
    runner = YamlGraphRunner(
        {"id": "wf", "steps": [step, {"id": "x", "type": "llm", "output_key": "a", "user_template": "{github_event.repo}"}]},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )
    subject = _subject()
    out = await runner._github_trigger_node(step)({"trigger_payload": subject})
    assert out["github_event"] == subject and json.loads(out["request"])["pr_number"] == 7
    custom = await runner._github_trigger_node({**step, "output_key": "gh"})({"trigger_payload": subject, "request": "r"})
    assert custom == {"gh": subject}


# ── dedupe: pr_head ───────────────────────────────────────────────────────────

DEDUP_RULE = Rule(
    name="dedup-fix",
    events=["check_run"],
    conclusions=["success"],
    pull_request=True,
    action="workflow",
    workflow_id="dependabot-fix",
    dedupe="pr_head",
)


async def _dedup_router(rule=DEDUP_RULE, *, start=None):
    """Router with a pr_head dedup rule; start is overrideable."""
    integ, _, client = await configured()
    await integ.save_policy({"rules": [rule.model_dump()]}, actor=None)
    started = []

    async def default_start(workflow_id, request, subject, info, message_id):
        started.append((workflow_id, subject.get("sha"), info.get("_pr_head_dedup_key")))
        return f"run-{len(started)}"

    return GitHubEventRouter(integ, start_workflow=start or default_start), client, started


async def test_pr_head_dedup_second_event_same_sha_starts_no_second_run():
    """With a run-repository-like backend behind start_workflow and the
    short-circuit lookup, two events for one PR+SHA start exactly one run."""
    keys: set[str] = set()
    started = []

    async def start(workflow_id, request, subject, info, message_id):
        key = info["_pr_head_dedup_key"]
        if key in keys:  # the unique index
            return None
        keys.add(key)
        started.append(key)
        return "run-1"

    async def find(graph_id, key):
        return key in keys

    router, _, _ = await _dedup_router(start=start)
    router._find_pr_head_run = find
    out1 = await router.accept("check_run", "d-1", _check_run())
    assert out1["outcomes"][0]["run_id"] == "run-1"
    out2 = await router.accept("check_run", "d-2", _check_run())
    assert out2["outcomes"][0]["run_id"] is None
    assert out2["outcomes"][0]["reason"] == "duplicate"
    assert started == ["acme/api:7:abc123"]


async def test_pr_head_dedup_unique_index_race_gives_not_started():
    """Both events pass the lookup (race); the index rejects the second start."""
    calls = 0

    async def start(*args):
        nonlocal calls
        calls += 1
        return "run-1" if calls == 1 else None

    router, _, _ = await _dedup_router(start=start)
    out1 = await router.accept("check_run", "d-1", _check_run())
    out2 = await router.accept("check_run", "d-2", _check_run())
    assert out1["outcomes"][0]["run_id"] == "run-1"
    assert (out2["outcomes"][0]["run_id"], out2["outcomes"][0]["reason"]) == (None, "not started")


async def test_pr_head_dedup_new_sha_starts_new_run():
    """A new head SHA (Dependabot rebased or coder pushed a fix) is eligible."""
    router, _, started = await _dedup_router()
    await router.accept("check_run", "d-1", _check_run(sha="sha-v1"))
    await router.accept("check_run", "d-2", _check_run(sha="sha-v2"))
    shas = [s[1] for s in started]
    assert shas == ["sha-v1", "sha-v2"]


async def test_pr_head_dedup_key_format_in_trigger_info():
    """The dedup key is passed as _pr_head_dedup_key in trigger_info."""
    router, _, started = await _dedup_router()
    await router.accept("check_run", "d-1", _check_run(sha="mysha"))
    # started contains (workflow_id, sha, _pr_head_dedup_key)
    assert started[0][2] == "acme/api:7:mysha"


async def test_pr_head_dedup_no_key_when_no_pr_or_sha():
    """Without a PR number or SHA the dedup key is empty and no key is passed."""
    # Branch-only event (no pr_number): _pr_head_dedup_key should not be set.
    branch_rule = DEDUP_RULE.model_copy(update={"pull_request": None, "conclusions": ["failure"]})
    keys_seen = []

    async def spy_start(workflow_id, request, subject, info, message_id):
        keys_seen.append(info.get("_pr_head_dedup_key"))
        return "run-1"

    router, _, _ = await _dedup_router(rule=branch_rule, start=spy_start)
    await router.accept("check_run", "d-1", _check_run(conclusion="failure", prs=(), branch="staging"))
    assert keys_seen == [None]


# ── wait_for_all_checks ───────────────────────────────────────────────────────

WAIT_RULE = Rule(
    name="wait-fix",
    events=["check_run"],
    conclusions=["success", "failure", "timed_out", "cancelled"],
    pull_request=True,
    action="workflow",
    workflow_id="dependabot-fix",
    dedupe="pr_head",
    wait_for_all_checks=True,
    wait_exclude_checks=["carrier-bot"],
)


def _mixed_checks(*, still_running=1):
    """A list of check_run objects with *still_running* in-progress entries."""
    runs = [{"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]
    for i in range(still_running):
        runs.append({"name": f"test-{i}", "status": "in_progress", "conclusion": None, "app": {"slug": "github-actions"}})
    return runs


async def _wait_router(check_runs_by_sha=None, statuses=None, rule=WAIT_RULE):
    """Router with a wait_for_all_checks rule and a customisable FakeClient."""
    client = FakeClient(check_runs=check_runs_by_sha or {}, statuses=statuses or {})
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [rule.model_dump()]}, actor=None)
    started = []

    async def start_wf(workflow_id, request, subject, info, message_id):
        started.append((workflow_id, subject.get("all_check_runs")))
        return f"run-{len(started)}"

    router = GitHubEventRouter(integ, start_workflow=start_wf)
    return router, started


async def test_wait_for_all_checks_skips_when_checks_still_in_progress():
    """Event arrives while other checks are still running: skip."""
    runs_by_sha = {"abc123": _mixed_checks(still_running=2)}
    router, started = await _wait_router(runs_by_sha)
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "checks still in progress"
    assert started == []


async def test_wait_for_all_checks_triggers_when_all_done():
    """All checks completed: run starts and all_check_runs are attached to subject."""
    all_done = [
        {"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
        {"name": "tests", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
    ]
    runs_by_sha = {"abc123": all_done}
    router, started = await _wait_router(runs_by_sha)
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] is None
    assert len(started) == 1
    assert started[0][1] == all_done  # all_check_runs passed to agent


async def test_wait_for_all_checks_excludes_carrier_own_check():
    """Carrier's own in-progress check (carrier-bot slug) is ignored."""
    runs = [
        {"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
        {"name": "carrier", "status": "in_progress", "conclusion": None, "app": {"slug": "carrier-bot"}},
    ]
    runs_by_sha = {"abc123": runs}
    router, started = await _wait_router(runs_by_sha)
    out = await router.accept("check_run", "d-1", _check_run())
    # carrier-bot is in wait_exclude_checks → not counted as in-progress
    assert out["outcomes"][0]["reason"] is None
    assert len(started) == 1


async def test_wait_for_all_checks_excludes_carrier_app_slug_automatically():
    """Carrier's configured App slug (from integration config) is excluded automatically
    even when not listed in wait_exclude_checks."""
    # configured() sets app_slug = "carrier-test"
    runs = [
        {"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
        {"name": "carrier-check", "status": "in_progress", "conclusion": None, "app": {"slug": "carrier-test"}},
    ]
    # Rule without explicit wait_exclude_checks (empty list).
    rule_no_exclude = WAIT_RULE.model_copy(update={"wait_exclude_checks": []})
    router, started = await _wait_router({"abc123": runs}, rule=rule_no_exclude)
    out = await router.accept("check_run", "d-1", _check_run())
    # carrier-test matches the configured app slug → excluded automatically
    assert out["outcomes"][0]["reason"] is None
    assert len(started) == 1


async def test_wait_for_all_checks_no_checks_skips():
    """No check runs reported for the SHA: conservative skip."""
    router, started = await _wait_router({"abc123": []})
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "no checks reported"
    assert started == []


async def test_wait_for_all_checks_api_error_skips_fail_closed():
    """GitHub API error listing check runs → fail closed (skip, not proceed)."""
    from app.infrastructure.github.client import GitHubApiError

    async def fail_list_check_runs(repo, sha):
        raise GitHubApiError("HTTP 503 from GitHub", 503)

    client = FakeClient()
    client.list_check_runs = fail_list_check_runs  # type: ignore[method-assign]
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)
    started = []

    async def start_wf(*args):
        started.append(True)
        return "run-1"

    router = GitHubEventRouter(integ, start_workflow=start_wf)
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "api error listing checks"
    assert started == []


async def test_wait_for_all_checks_commit_status_pending_skips():
    """Combined commit status is pending → gate blocks even when all check runs done."""
    all_done = [{"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]
    pending_status = {"state": "pending", "total_count": 1, "statuses": [{"state": "pending"}]}
    router, started = await _wait_router({"abc123": all_done}, statuses={"abc123": pending_status})
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "commit status pending"
    assert started == []


async def test_wait_for_all_checks_skipped_last_finisher_triggers_when_failure_present():
    """Last completing check is 'skipped' but a failure exists → rule with
    conclusions=[failure] still triggers (aggregate conclusion check)."""
    runs = [
        {"name": "lint", "status": "completed", "conclusion": "failure", "app": {"slug": "github-actions"}},
        {"name": "optional", "status": "completed", "conclusion": "skipped", "app": {"slug": "github-actions"}},
    ]
    # Rule that only matches failure.
    failure_rule = WAIT_RULE.model_copy(update={"name": "fail-only", "conclusions": ["failure"]})
    router, started = await _wait_router({"abc123": runs}, rule=failure_rule)
    # Event is a "skipped" last finisher — without the aggregate check the rule
    # would not trigger; with it, the "failure" on lint qualifies the aggregate.
    out = await router.accept("check_run", "d-1", _check_run(conclusion="skipped"))
    assert out["outcomes"][0]["reason"] is None
    assert len(started) == 1


async def test_pr_head_dedup_fallback_to_claim_when_no_sha():
    """dedupe: pr_head on a branch event (no pr_number) falls back to claim-based dedup."""
    no_pr_rule = DEDUP_RULE.model_copy(update={"pull_request": None, "conclusions": ["failure"]})
    started = []

    async def start_wf(workflow_id, request, subject, info, message_id):
        started.append(True)
        return "run-1"

    router, _, _ = await _dedup_router(rule=no_pr_rule, start=start_wf)
    # Branch-only event: no pr_number, so pr_head_key cannot be built
    out1 = await router.accept("check_run", "d-1", _check_run(conclusion="failure", prs=(), branch="staging"))
    assert out1["outcomes"][0]["run_id"] == "run-1"
    # Same event (same sha "abc123", same branch): claim-based dedup blocks it
    out2 = await router.accept("check_run", "d-2", _check_run(conclusion="failure", prs=(), branch="staging"))
    assert out2["outcomes"][0]["reason"] == "duplicate"
    assert len(started) == 1


RED_WAIT_RULE = WAIT_RULE.model_copy(update={"name": "fix red", "conclusions": ["failure", "timed_out"],
                                             "workflow_id": "fix-red"})
GREEN_WAIT_RULE = WAIT_RULE.model_copy(update={"name": "adapt green", "conclusions": ["success"],
                                               "workflow_id": "adapt-green"})
_ALL_GREEN = [
    {"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
    {"name": "tests", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
]


async def _two_wait_rules_router(runs):
    client = FakeClient(check_runs={"abc123": runs}, statuses={})
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [RED_WAIT_RULE.model_dump(), GREEN_WAIT_RULE.model_dump()]}, actor=None)
    started = []

    async def start_wf(workflow_id, request, subject, info, message_id):
        started.append(workflow_id)
        return f"run-{len(started)}"

    return GitHubEventRouter(integ, start_workflow=start_wf), started


async def test_green_pr_falls_through_a_red_wait_rule_to_the_next_matching_rule():
    """A wait rule's conclusions apply to all checks, which matching cannot see:
    a red-PR rule listed first must not hide the green-PR rule after it."""
    router, started = await _two_wait_rules_router(_ALL_GREEN)
    out = await router.accept("check_run", "d-1", _check_run())
    assert started == ["adapt-green"]
    assert out["outcomes"][0]["rule"] == "adapt green"


async def test_red_pr_still_goes_to_the_first_wait_rule():
    red = [_ALL_GREEN[0], {**_ALL_GREEN[1], "conclusion": "failure"}]
    router, started = await _two_wait_rules_router(red)
    await router.accept("check_run", "d-1", _check_run(conclusion="failure"))
    assert started == ["fix-red"]


async def test_pending_checks_do_not_fall_through_to_the_next_rule():
    router, started = await _two_wait_rules_router(_mixed_checks(still_running=1))
    out = await router.accept("check_run", "d-1", _check_run())
    assert started == []
    assert out["outcomes"][0]["reason"] == "checks still in progress"


# ── sweep_wait_for_all_checks ─────────────────────────────────────────────────

_SWEEP_INST_ID = 42
_SWEEP_REPO = "acme/api"
_SWEEP_SHA = "abc123"
_SWEEP_PR_NUMBER = 7


async def _sweep_router(
    *,
    check_runs_by_sha=None,
    statuses=None,
    pr_head_exists: bool = False,
):
    """Router wired for sweeper tests with one installation covering acme/api."""
    all_done = [
        {"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
        {"name": "tests", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}},
    ]
    client = FakeClient(
        check_runs=check_runs_by_sha if check_runs_by_sha is not None else {_SWEEP_SHA: all_done},
        statuses=statuses or {},
    )
    integ, _, _ = await configured(client=client)
    # Register one installation with the target repo.
    await integ.installations.upsert(_SWEEP_INST_ID, {
        "account": "acme", "repository_selection": "selected",
        "suspended": False, "repositories": [_SWEEP_REPO],
    })
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)

    started = []

    async def start_wf(workflow_id, request, subject, info, message_id):
        started.append((workflow_id, subject.get("pr_number"), subject.get("sha")))
        return f"run-{len(started)}"

    # Simulate find_pr_head_run returning True (run exists) or False.
    async def find_pr_head(graph_id: str, key: str) -> bool:
        return pr_head_exists

    router = GitHubEventRouter(
        integ,
        start_workflow=start_wf,
        find_pr_head_run=find_pr_head,
    )
    return router, started


async def test_sweeper_missed_webhook_starts_run():
    """Sweeper triggers a run for a PR whose last check webhook was lost."""
    router, started = await _sweep_router()
    summary = await router.sweep_wait_for_all_checks()
    assert len(started) == 1
    assert started[0][1] == _SWEEP_PR_NUMBER
    assert started[0][2] == _SWEEP_SHA
    assert "started=1" in summary


@pytest.mark.parametrize("error_type", [ConnectError, ConnectTimeout])
async def test_sweeper_continues_after_pr_enrichment_connect_error(
    error_type: type[ConnectError] | type[ConnectTimeout],
) -> None:
    first = pull(number=7, sha="first")
    second = pull(number=8, sha="second")
    responses = {
        "/app/installations/42/access_tokens": Response(
            201, json={"token": "unit-test-token", "expires_at": "2099-01-01T00:00:00Z"},
        ),
        "/repos/acme/api/pulls": Response(200, json=[first, second]),
        "/repos/acme/api/pulls/8": Response(200, json=second),
        "/repos/acme/api/commits/second": Response(200, json={"commit": {"message": DEPENDABOT_PATCH_MSG}}),
        "/repos/acme/api/commits/second/check-runs": Response(200, json={"check_runs": GREEN}),
        "/repos/acme/api/commits/second/status": Response(200, json=NO_STATUS),
    }

    requested_paths: list[str] = []

    def handle(request: Request) -> Response:
        path = request.url.path
        requested_paths.append(path)
        if path == "/repos/acme/api/pulls/7":
            raise error_type("", request=request)
        return responses[path]

    async def sign(_key_version: str, _digest: bytes) -> bytes:
        return b"unit-test-signature"

    async with AsyncClient(transport=MockTransport(handle)) as http:
        provider = GitHubAppTokenProvider("1", "42", None, signer=sign, http=http)
        integ, _, _ = await configured(client=GitHubRestClient(provider, 42))
        rule = WAIT_RULE.model_copy(update={"update_types": ["patch"]})
        await integ.save_policy({"rules": [rule.model_dump()]}, actor=None)
        start = AsyncMock(spec=ApplicationContainer.start_triggered_run, return_value="run-1")
        router = GitHubEventRouter(integ, start_workflow=start)

        summary = await router.sweep_wait_for_all_checks()

    assert "started=1" in summary
    assert "/repos/acme/api/pulls/7" in requested_paths
    start.assert_awaited_once()
    assert start.await_args.args[2]["pr_number"] == 8


async def test_sweeper_skips_pr_with_existing_run():
    """Sweeper skips a PR that already has a run for the (repo, PR, SHA) key."""
    router, started = await _sweep_router(pr_head_exists=True)
    summary = await router.sweep_wait_for_all_checks()
    assert started == []
    assert "skipped_existing=1" in summary


async def test_sweeper_skips_pr_with_checks_still_running():
    """Sweeper skips a PR where not all check runs have completed."""
    router, started = await _sweep_router(
        check_runs_by_sha={_SWEEP_SHA: _mixed_checks(still_running=1)},
    )
    summary = await router.sweep_wait_for_all_checks()
    assert started == []
    assert "skipped_pending=1" in summary


async def test_sweeper_skips_non_matching_pr_without_api_calls():
    """Non-matching PR (author filter mismatch) is skipped before any gate API calls."""
    all_done = [{"name": "lint", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]
    # Rule that only matches a specific author.
    author_rule = WAIT_RULE.model_copy(update={"name": "author-only", "authors": ["specific-bot[bot]"]})
    client = FakeClient(check_runs={_SWEEP_SHA: all_done})
    integ, _, _ = await configured(client=client)
    await integ.installations.upsert(_SWEEP_INST_ID, {
        "account": "acme", "repository_selection": "selected",
        "suspended": False, "repositories": [_SWEEP_REPO],
    })
    await integ.save_policy({"rules": [author_rule.model_dump()]}, actor=None)

    gate_calls = []

    async def spy_list_check_runs(repo, sha):
        gate_calls.append((repo, sha))
        return list(client.check_runs.get(sha, []))

    client.list_check_runs = spy_list_check_runs  # type: ignore[method-assign]

    started = []

    async def start_wf(*args):
        started.append(True)
        return "run-1"

    router = GitHubEventRouter(integ, start_workflow=start_wf)
    summary = await router.sweep_wait_for_all_checks()
    # The PR author is "dependabot[bot]" (default from pull()), not "specific-bot[bot]".
    # matches() should reject it before any check-run API calls.
    assert gate_calls == [], "list_check_runs should not be called for non-matching PR"
    assert started == []


async def test_rule_validation_wait_for_all_checks_requires_dedupe_pr_head():
    """wait_for_all_checks: true without dedupe: pr_head raises a validation error."""
    with pytest.raises(ValidationError, match="wait_for_all_checks requires dedupe: pr_head"):
        Rule(
            name="bad-rule",
            events=["check_run"],
            conclusions=["success"],
            pull_request=True,
            action="workflow",
            workflow_id="some-workflow",
            wait_for_all_checks=True,
            dedupe="",  # missing pr_head
        )


async def test_event_path_short_circuits_on_existing_key():
    """An existing run for the key skips before any gate API call or start."""
    integ, _, client = await configured(client=FakeClient(check_runs={"abc123": list(GREEN)}))
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)
    gate_calls, started = [], []

    async def spy(repo, sha):
        gate_calls.append(sha)
        return list(GREEN)

    client.list_check_runs = spy  # type: ignore[method-assign]

    async def find(graph_id, key):
        assert (graph_id, key) == ("dependabot-fix", "acme/api:7:abc123")
        return True

    async def start(*args):
        started.append(args)
        return "run-1"

    router = GitHubEventRouter(integ, start_workflow=start, find_pr_head_run=find)
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "duplicate"
    assert gate_calls == [] and started == []


# ── rule validation ───────────────────────────────────────────────────────────

def _rule_kwargs(**kw):
    base = dict(name="r", events=["check_run"], pull_request=True, action="workflow", workflow_id="wf")
    return {**base, **kw}


def test_rule_dedupe_and_wait_require_workflow_action():
    with pytest.raises(ValidationError, match="only to action: workflow"):
        Rule(**_rule_kwargs(action="auto_merge", dedupe="pr_head"))
    with pytest.raises(ValidationError, match="only to action: workflow"):
        Rule(**_rule_kwargs(action="auto_merge", wait_for_all_checks=True, dedupe="pr_head"))


def test_rule_dedupe_pr_head_requires_pull_request_target():
    with pytest.raises(ValidationError, match="targets pull requests"):
        Rule(**_rule_kwargs(events=["push"], pull_request=None, dedupe="pr_head"))
    with pytest.raises(ValidationError, match="targets pull requests"):
        Rule(**_rule_kwargs(events=[], pull_request=None, dedupe="pr_head"))
    Rule(**_rule_kwargs(events=["check_run"], pull_request=None, dedupe="pr_head"))
    Rule(**_rule_kwargs(events=["push"], pull_request=True, dedupe="pr_head"))


# ── commit-status paging ──────────────────────────────────────────────────────

def _status_client(statuses, total=None):
    ctx = [{"context": f"c{i}", "state": "success"} for i in range(statuses)]
    return FakeClient(
        check_runs={"abc123": list(GREEN)},
        statuses={"abc123": {"state": "success", "total_count": total if total is not None else statuses,
                             "statuses": ctx}},
    )


async def test_status_paging_reads_every_page_and_sees_late_pending():
    client = _status_client(150)
    client.statuses["abc123"]["statuses"][140]["state"] = "pending"  # on page 2
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)
    router = GitHubEventRouter(integ, start_workflow=AsyncMock(return_value="run-1"))
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "commit status pending"


async def test_status_paging_complete_listing_proceeds_and_error_state_counts_complete():
    client = _status_client(150)
    client.statuses["abc123"]["statuses"][5]["state"] = "error"
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)
    router = GitHubEventRouter(integ, start_workflow=AsyncMock(return_value="run-1"))
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["run_id"] == "run-1"


async def test_status_paging_incomplete_listing_fails_closed():
    client = _status_client(100, total=150)  # total says 150 but only 100 are ever served
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"rules": [WAIT_RULE.model_dump()]}, actor=None)
    start = AsyncMock(return_value="run-1")
    router = GitHubEventRouter(integ, start_workflow=start)
    out = await router.accept("check_run", "d-1", _check_run())
    assert out["outcomes"][0]["reason"] == "commit status incomplete"
    start.assert_not_called()


# ── sweeper: cap, rotation, suspended, first-match ───────────────────────────

async def _multi_pr_sweeper(n_prs, *, suspended=False, rules=None):
    prs = {("acme/api", i): pull(i, sha=f"sha{i}", author="someone") for i in range(1, n_prs + 1)}
    done = [{"name": "t", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]
    client = FakeClient(prs=prs, check_runs={f"sha{i}": list(done) for i in range(1, n_prs + 1)})
    integ, _, _ = await configured(client=client)
    await integ.installations.upsert(_SWEEP_INST_ID, {
        "account": "acme", "repository_selection": "selected", "suspended": suspended, "repositories": [_SWEEP_REPO],
    })
    await integ.save_policy({"rules": [r.model_dump() for r in (rules or [WAIT_RULE])]}, actor=None)
    started = []

    async def start(workflow_id, request, subject, info, message_id):
        started.append(subject["pr_number"])
        return f"run-{len(started)}"

    async def find(graph_id, key):
        return any(key == f"acme/api:{n}:sha{n}" for n in started)

    return GitHubEventRouter(integ, start_workflow=start, find_pr_head_run=find), started


async def test_sweeper_cap_and_rotation_reach_every_pr():
    router, started = await _multi_pr_sweeper(5)
    s1 = await router.sweep_wait_for_all_checks(max_gate_evaluations=2)
    assert "rate_limited=true" in s1 and len(started) == 2
    await router.sweep_wait_for_all_checks(max_gate_evaluations=2)
    await router.sweep_wait_for_all_checks(max_gate_evaluations=2)
    assert sorted(started) == [1, 2, 3, 4, 5]


async def test_sweeper_spends_no_gate_calls_on_prs_no_rule_can_match():
    """An App installed on every repository of an organisation lists many pull
    requests the rules are not about. They must not use up the gate budget:
    in prod 232 open PRs across the org starved the 19 in the rule's repos."""
    done = [{"name": "t", "status": "completed", "conclusion": "success", "app": {"slug": "github-actions"}}]
    prs = {("acme/other", i): pull(i, sha=f"other{i}", author="dependabot[bot]") for i in range(1, 6)}
    prs[("acme/api", 7)] = pull(7, sha="target", author="dependabot[bot]")
    checks = {f"other{i}": list(done) for i in range(1, 6)}
    checks["target"] = list(done)
    client = FakeClient(prs=prs, check_runs=checks)
    integ, _, _ = await configured(client=client)
    await integ.installations.upsert(_SWEEP_INST_ID, {
        "account": "acme", "repository_selection": "all", "suspended": False,
        "repositories": ["acme/other", "acme/api"],
    })
    rule = WAIT_RULE.model_copy(update={"repos": ["acme/api"], "authors": ["dependabot[bot]"]})
    await integ.save_policy({"rules": [rule.model_dump()]}, actor=None)
    started = []

    async def start(workflow_id, request, subject, info, message_id):
        started.append((subject["repo"], subject["pr_number"]))
        return "run-1"

    async def find(graph_id, key):
        return False

    router = GitHubEventRouter(integ, start_workflow=start, find_pr_head_run=find)
    summary = await router.sweep_wait_for_all_checks(max_gate_evaluations=2)
    assert started == [("acme/api", 7)], summary
    assert "skipped_unmatched=5" in summary and "rate_limited" not in summary


def test_could_match_leaves_out_only_what_a_listed_pr_cannot_answer():
    from app.infrastructure.github.policy import could_match

    rule = WAIT_RULE.model_copy(update={"repos": ["acme/api"], "update_types": ["major"], "labels": ["dependencies"]})
    listed = {"repo": "acme/api", "pr_number": 7, "event": "check_run", "action": "completed",
              "base_branch": "staging", "pr_author": "dependabot[bot]", "labels": ["dependencies"]}
    assert could_match(rule, listed)  # update type unknown until fetched
    assert not could_match(rule, {**listed, "repo": "acme/other"})
    assert not could_match(rule, {**listed, "labels": []})
    assert not could_match(rule.model_copy(update={"branches": ["main"]}), listed)


async def test_sweeper_skips_suspended_installation():
    router, started = await _multi_pr_sweeper(2, suspended=True)
    await router.sweep_wait_for_all_checks()
    assert started == []


async def test_sweeper_proceeds_only_when_first_match_is_a_wait_rule():
    blocker = Rule(name="blocker", events=["check_run"], pull_request=True, action="workflow",
                   workflow_id="other-wf")
    router, started = await _multi_pr_sweeper(1, rules=[blocker, WAIT_RULE])
    await router.sweep_wait_for_all_checks()
    assert started == []  # event path would hit "blocker" first


async def test_sweeper_starts_a_green_pr_through_the_second_wait_rule():
    router, started = await _sweep_router()
    await router._github.save_policy(
        {"rules": [RED_WAIT_RULE.model_dump(), GREEN_WAIT_RULE.model_dump()]}, actor=None,
    )
    summary = await router.sweep_wait_for_all_checks()
    assert [s[0] for s in started] == ["adapt-green"]
    assert "started=1" in summary and "gate_calls=2" in summary


async def test_sweeper_separates_api_errors_from_pending():
    from app.infrastructure.github.client import GitHubApiError

    router, _ = await _multi_pr_sweeper(1)
    client = await router._github.client(_SWEEP_INST_ID)

    async def boom(repo, sha):
        raise GitHubApiError("HTTP 503 from GitHub", 503)

    client.list_check_runs = boom  # type: ignore[method-assign]
    summary = await router.sweep_wait_for_all_checks()
    assert "api_errors=1" in summary and "skipped_pending=0" in summary


def test_cleanup_script_plan_group_keeps_active_else_newest_and_spares_running():
    import importlib.util
    from pathlib import Path

    path = Path(__file__).resolve().parents[1] / "scripts" / "cancel_duplicate_dependabot_runs.py"
    spec = importlib.util.spec_from_file_location("cancel_dupes_script", path)
    script = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(script)
    w_new, w_old = {"_id": "w1", "status": "waiting_quota"}, {"_id": "w0", "status": "pending"}
    run_a, run_b = {"_id": "r1", "status": "running"}, {"_id": "r0", "status": "running"}
    assert script.plan_group([w_new, w_old]) == (w_new, [w_old], [])
    keep, cancel, running = script.plan_group([w_new, run_a, w_old, run_b])
    assert keep is run_a and cancel == [w_new, w_old] and running == [run_b]


def test_exclude_labels_skip_a_pr_handed_to_a_person():
    from app.infrastructure.github.policy import needs_pull_request

    rule = Rule(name="dependabot red", events=["check_run"], authors=["dependabot[bot]"],
                exclude_labels=["Needs_Human"], action="workflow", workflow_id="fix")
    pr = {"repo": "acme/api", "pr_number": 7, "event": "check_run", "action": "completed",
          "base_branch": "staging", "pr_author": "dependabot[bot]", "labels": ["dependencies"]}
    assert matches(rule, pr)
    assert not matches(rule, {**pr, "labels": ["dependencies", "needs_human"]})
    # A check event carries no labels, so the PR must be fetched to apply the filter.
    assert needs_pull_request(GitHubPolicy(rules=[rule.model_copy(update={"authors": []})]))
