"""GitHub issues and issue comments: subjects, rule filters, loop protection,
per-issue dedup, the webhook path and the ``github`` workflow step."""
from __future__ import annotations

import asyncio
from unittest.mock import MagicMock

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage
from pydantic import ValidationError

from app.application.github_events import GitHubEventRouter
from app.infrastructure.github import events as ev
from app.infrastructure.github.policy import GitHubPolicy, Rule, first_match, matches
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.github_fakes import FakeClient, configured
from tests.test_github_routing import _container, _post

APP_ID = "1234"          # tests.github_fakes.configured
BOT = "carrier-test[bot]"


def _issue_payload(action="opened", *, number=12, author="alice", labels=("carrier",), body="It breaks.",
                   sender=None, pr=False, via=None, label=None, inst=42):
    issue = {
        "number": number, "title": "Login fails", "body": body, "state": "open",
        "html_url": f"https://github.com/acme/api/issues/{number}", "user": {"login": author},
        "labels": [{"name": n} for n in labels],
    }
    if pr:
        issue["pull_request"] = {"url": f"https://api.github.com/repos/acme/api/pulls/{number}"}
    if via:
        issue["performed_via_github_app"] = via
    payload = {
        "action": action, "installation": {"id": inst}, "repository": {"full_name": "acme/api"},
        "sender": {"login": sender or author}, "issue": issue,
    }
    if label:
        payload["label"] = {"name": label}
    return payload


def _comment_payload(*, author="bob", body="/carrier please fix", action="created", via=None, comment_id=501, **kw):
    payload = _issue_payload(sender=author, **kw)
    payload["action"] = action
    comment = {"id": comment_id, "body": body, "user": {"login": author},
               "html_url": "https://github.com/acme/api/issues/12#issuecomment-501"}
    if via:
        comment["performed_via_github_app"] = via
    payload["comment"] = comment
    return payload


ISSUE_RULE = Rule(name="issue", events=["issues"], actions=["opened", "labeled"], labels=["carrier"],
                  action="workflow", workflow_id="issue-to-pr")
COMMENT_RULE = Rule(name="cmd", events=["issue_comment"], authors=["bob"], action="workflow", workflow_id="issue-cmd")


# ── subjects ─────────────────────────────────────────────────────────────────

def test_issue_subject_carries_the_issue_keys_and_the_common_ones():
    [s] = ev.subjects("issues", _issue_payload(action="labeled", label="carrier"), "d-1")
    assert (s["event"], s["action"], s["repo"], s["installation_id"], s["delivery_id"]) == (
        "issues", "labeled", "acme/api", "42", "d-1")
    assert s["issue_number"] == 12 and s["issue_title"] == "Login fails" and s["issue_body"] == "It breaks."
    assert s["issue_author"] == "alice" and s["issue_labels"] == ["carrier"] == s["labels"]
    assert s["issue_state"] == "open" and s["issue_url"].endswith("/issues/12") and s["label"] == "carrier"
    assert s["issue_is_pr"] is False and s["pr_number"] is None and s["comment_body"] == ""
    assert "acme/api#12 (Login fails)" in ev.request_text(s)


def test_comment_subject_and_only_created_comments():
    [s] = ev.subjects("issue_comment", _comment_payload())
    assert (s["comment_id"], s["comment_author"], s["comment_body"]) == (501, "bob", "/carrier please fix")
    assert s["issue_number"] == 12 and s["issue_author"] == "alice"
    assert ev.subjects("issue_comment", _comment_payload(action="edited")) == []
    assert ev.subjects("issue_comment", _comment_payload(action="deleted")) == []


def test_long_bodies_are_cut():
    [s] = ev.subjects("issues", _issue_payload(body="x" * 20000))
    assert len(s["issue_body"]) < ev.MAX_TEXT + 40 and s["issue_body"].endswith("[... cut by carrier]")
    [c] = ev.subjects("issue_comment", _comment_payload(body="y" * 20000))
    assert len(c["comment_body"]) < ev.MAX_TEXT + 40


def test_issue_events_about_pull_requests_are_marked():
    [s] = ev.subjects("issue_comment", _comment_payload(pr=True))
    assert s["issue_is_pr"] and s["pr_number"] == 12 and s["pr_author"] == "alice"


# ── rules ────────────────────────────────────────────────────────────────────

def test_label_author_and_action_filters():
    opened = ev.subjects("issues", _issue_payload())[0]
    assert matches(ISSUE_RULE, opened)
    assert not matches(ISSUE_RULE, ev.subjects("issues", _issue_payload(labels=("bug",)))[0])
    assert not matches(ISSUE_RULE, ev.subjects("issues", _issue_payload(action="closed"))[0])
    assert matches(ISSUE_RULE.model_copy(update={"labels": ["CARRIER", "other"]}), opened)
    # authors: the issue's author for issues, the commenter for issue_comment
    assert matches(Rule(name="a", events=["issues"], authors=["alice"], action="workflow", workflow_id="w"), opened)
    comment = ev.subjects("issue_comment", _comment_payload())[0]
    assert matches(COMMENT_RULE, comment)
    assert not matches(COMMENT_RULE, ev.subjects("issue_comment", _comment_payload(author="mallory"))[0])
    # labels also filter pull requests
    pr_rule = Rule(name="p", events=["pull_request"], labels=["dependencies"], action="workflow", workflow_id="w")
    from tests.github_fakes import pull
    pr = ev.subjects("pull_request", {"action": "opened", "installation": {"id": 42},
                                      "repository": {"full_name": "acme/api"}, "pull_request": pull()})[0]
    assert matches(pr_rule, pr) and not matches(pr_rule.model_copy(update={"labels": ["x"]}), pr)


def test_issue_events_on_pull_requests_need_opt_in():
    pr_comment = ev.subjects("issue_comment", _comment_payload(pr=True))[0]
    assert not matches(COMMENT_RULE, pr_comment)
    assert matches(COMMENT_RULE.model_copy(update={"on_pull_requests": True}), pr_comment)
    assert first_match(GitHubPolicy(rules=[COMMENT_RULE]), pr_comment) is None


def test_policy_accepts_issue_events():
    policy = GitHubPolicy.model_validate({"rules": [ISSUE_RULE.model_dump(), COMMENT_RULE.model_dump()]})
    assert [r.events for r in policy.rules] == [["issues"], ["issue_comment"]]
    with pytest.raises(ValidationError, match="unknown events"):
        Rule(name="x", events=["issue"], action="workflow", workflow_id="w")


async def test_policy_route_stores_issue_rules_and_names_the_known_events():
    from httpx import ASGITransport, AsyncClient

    from app.api.app import create_app

    integ, _, _ = await configured()
    app = create_app()
    app.state.container = _container(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        resp = await c.put("/api/v1/integrations/github/policy", json={"rules": [ISSUE_RULE.model_dump()]})
    assert resp.status_code == 200
    body = resp.json()
    assert body["rules"][0]["labels"] == ["carrier"] and {"issues", "issue_comment"} <= set(body["known_events"])


# ── loop protection ──────────────────────────────────────────────────────────

def test_is_own_recognises_the_apps_bot_and_app_id():
    own_comment = ev.subjects("issue_comment", _comment_payload(author=BOT))[0]
    assert ev.is_own(own_comment, APP_ID, "carrier-test")
    via = ev.subjects("issue_comment", _comment_payload(author="someone", via={"id": 1234, "slug": "carrier-test"}))[0]
    assert ev.is_own(via, APP_ID, "") and ev.is_own(via, "", "carrier-test")
    human = ev.subjects("issue_comment", _comment_payload())[0]
    assert not ev.is_own(human, APP_ID, "carrier-test")
    other_app = ev.subjects("issue_comment", _comment_payload(author="other[bot]", via={"id": 9, "slug": "other"}))[0]
    assert not ev.is_own(other_app, APP_ID, "carrier-test")
    # A human labelling an issue carrier's App opened is a human action.
    labelled = ev.subjects("issues", _issue_payload(action="labeled", author=BOT, sender="alice",
                                                    via={"id": 1234, "slug": "carrier-test"}))[0]
    assert not ev.is_own(labelled, APP_ID, "carrier-test")
    opened = ev.subjects("issues", _issue_payload(author=BOT, via={"id": 1234, "slug": "carrier-test"}))[0]
    assert ev.is_own(opened, APP_ID, "carrier-test")


async def _router(rules):
    integ, _, client = await configured()
    await integ.save_policy({"rules": [r.model_dump() for r in rules]}, actor=None)
    started = []

    async def start_workflow(workflow_id, request, subject, info, message_id):
        started.append((workflow_id, request, subject, info, message_id))
        return f"run-{len(started)}"

    return GitHubEventRouter(integ, start_workflow=start_workflow), started


async def test_carriers_own_comments_never_start_a_rule():
    router, started = await _router([Rule(name="any", events=["issue_comment"], action="workflow", workflow_id="w")])
    own = await router.accept("issue_comment", "d-1", _comment_payload(author=BOT))
    assert own == {"status": "ignored", "reason": "caused by carrier's own GitHub App"}
    via = await router.accept("issue_comment", "d-2", _comment_payload(author="x", via={"id": 1234, "slug": "zz"}))
    assert via["status"] == "ignored" and started == []
    human = await router.accept("issue_comment", "d-3", _comment_payload())
    assert human["outcomes"][0]["run_id"] == "run-1" and len(started) == 1


async def test_issue_rule_starts_one_run_per_issue_and_one_per_comment():
    router, started = await _router([ISSUE_RULE, COMMENT_RULE])
    first = await router.accept("issues", "d-1", _issue_payload())
    assert first["outcomes"][0] == {"rule": "issue", "action": "workflow", "workflow_id": "issue-to-pr",
                                   "run_id": "run-1", "reason": None}
    wf, request, subject, info, message_id = started[0]
    assert subject["issue_number"] == 12 and info["event"] == "issues" and message_id == "github/d-1/issue/12"
    # The same new issue's "labeled" delivery: deduplicated per issue.
    second = await router.accept("issues", "d-2", _issue_payload(action="labeled", label="carrier"))
    assert second["outcomes"][0]["reason"] == "duplicate" and len(started) == 1
    # Another issue starts its own run.
    await router.accept("issues", "d-3", _issue_payload(number=13))
    assert len(started) == 2
    # Each new comment may start one run; the same comment once.
    await router.accept("issue_comment", "d-4", _comment_payload(comment_id=1))
    await router.accept("issue_comment", "d-5", _comment_payload(comment_id=2))
    again = await router.accept("issue_comment", "d-6", _comment_payload(comment_id=2))
    assert again["outcomes"][0]["reason"] == "duplicate" and [s[0] for s in started[2:]] == ["issue-cmd", "issue-cmd"]


async def test_webhook_path_routes_an_issue_with_a_valid_signature(monkeypatch):
    import app.core.container as container_module

    runs = []

    async def fake_stream(runner, run, repo, initial_state, base_url=None):
        runs.append((run, initial_state))
        run.status = "completed"

    monkeypatch.setattr(container_module, "stream_graph_to_pause", fake_stream)
    integ, _, _ = await configured()
    await integ.save_policy({"rules": [ISSUE_RULE.model_copy(update={"workflow_id": "fix-pr"}).model_dump()]}, actor=None)
    container = _container(integ)
    assert (await _post(container, _issue_payload(), event="issues", secret="wrong")).status_code == 401
    resp = await _post(container, _issue_payload(), event="issues", delivery="g-1")
    assert resp.status_code == 202 and resp.json() == {"status": "accepted", "subjects": 1}
    await asyncio.gather(*list(container.background_runs))
    await asyncio.gather(*list(container.background_runs))
    assert len(runs) == 1 and runs[0][1]["trigger_payload"]["issue_number"] == 12
    own = await _post(container, _comment_payload(author=BOT), event="issue_comment", delivery="g-2")
    assert own.json()["status"] == "ignored"


# ── the github step ──────────────────────────────────────────────────────────

def _runner(step):
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    return YamlGraphRunner(
        {"id": "wf", "steps": [{"id": "trigger", "type": "github_trigger"}, step]},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )


async def test_github_step_comments_on_the_triggering_issue():
    integ, _, client = await configured(client=FakeClient())
    step = {"id": "ack", "type": "github", "operation": "comment", "text": "Working on {github_event.issue_title}"}
    runner = _runner(step)
    runner._github = integ
    subject = ev.subjects("issues", _issue_payload())[0]
    out = await runner._github_node(step)({"github_event": subject})
    assert out["ack"]["ok"] and out["ack"]["number"] == 12
    assert client.comments == [("acme/api", 12, "Working on Login fails")]

    labels = {"id": "lbl", "type": "github", "operation": "add_labels", "labels": "triaged, carrier-busy"}
    out = await runner._github_node(labels)({"trigger_payload": subject})
    assert client.labelled == [("acme/api", 12, ["triaged", "carrier-busy"])] and out["lbl"]["ok"]

    get = {"id": "g", "type": "github", "repo": "acme/api", "number": "7"}
    out = await runner._github_node(get)({})
    assert out["g"]["result"]["number"] == 7


async def test_github_step_errors_are_clear():
    step = {"id": "c", "type": "github", "operation": "comment", "text": "hi"}
    runner = _runner(step)
    with pytest.raises(ValueError, match="not configured"):
        await runner._github_node(step)({})
    integ, _, _ = await configured()
    runner._github = integ
    with pytest.raises(ValueError, match="not started by a GitHub routing rule"):
        await runner._github_node(step)({})
    soft = await runner._github_node({**step, "ignore_errors": True})({})
    assert soft["c"]["ok"] is False
    with pytest.raises(ValueError, match="unknown github operation"):
        runner._github_node({**step, "operation": "close"})


async def test_github_step_removes_labels_and_a_missing_label_is_fine():
    client = FakeClient()
    integ, _, _ = await configured(client=client)
    step = {"id": "unclaim", "type": "github", "operation": "remove_labels", "repo": "acme/api", "number": "7",
            "labels": "carrier-fixing, {extra}"}
    runner = _runner(step)
    runner._github = integ
    out = await runner._github_node(step)({"extra": "carrier-review"})
    assert out["unclaim"]["ok"] is True
    assert out["unclaim"]["result"] == {"removed": ["carrier-fixing", "carrier-review"]}
    assert client.unlabelled == [("acme/api", 7, "carrier-fixing"), ("acme/api", 7, "carrier-review")]

    async def missing(repo, number, label):
        return False

    client.remove_label = missing
    out = await runner._github_node(step)({"extra": "x"})
    assert out["unclaim"]["ok"] is True and out["unclaim"]["result"] == {"removed": []}
    with pytest.raises(ValueError, match="remove_labels needs at least one label"):
        await runner._github_node({**step, "labels": []})({})
