"""GitHub webhook deliveries as flat internal events ("subjects").

One delivery becomes zero or more subjects, each about one thing a routing
rule can act on:

* ``check_run`` / ``check_suite`` (``completed`` only): one subject per pull
  request the check ran for, or one for the branch when it ran for none
  (e.g. a red build on ``staging``);
* ``pull_request``: the pull request;
* ``push``: the branch (tags are ignored);
* ``dependabot_alert``: the alert.

Every subject carries the same keys (empty when they do not apply), so rules
and workflow templates can name them without checking the event type first::

    event, action, delivery_id, installation_id, repo, sender,
    branch, sha,                                   # the branch/commit concerned
    conclusion, check_name, check_url, check_app,  # check_run / check_suite
    pr_number, pr_title, pr_url, pr_author, base_branch, head_branch,
    pr_state, pr_draft, pr_merged, labels,         # when about a pull request
    update_type, update_type_source,               # filled in by enrichment
    alert_number, alert_severity, alert_package, alert_url, alert_state

``installation`` and ``installation_repositories`` deliveries yield no
subjects: they only keep the stored installations in sync.
"""
from __future__ import annotations

from typing import Any

ROUTED_EVENTS = ("check_run", "check_suite", "pull_request", "push", "dependabot_alert")
SYNC_EVENTS = ("installation", "installation_repositories")
GREEN_CONCLUSIONS = ("success", "neutral", "skipped")


def _s(value: Any) -> str:
    return "" if value is None else str(value)


def _blank(event: str, action: str, payload: dict[str, Any], delivery_id: str | None) -> dict[str, Any]:
    repo = payload.get("repository") or {}
    return {
        "event": event,
        "action": action,
        "delivery_id": delivery_id or "",
        "installation_id": _s((payload.get("installation") or {}).get("id")),
        "repo": _s(repo.get("full_name")),
        "sender": _s((payload.get("sender") or {}).get("login")),
        "branch": "", "sha": "",
        "conclusion": "", "check_name": "", "check_url": "", "check_app": "",
        "pr_number": None, "pr_title": "", "pr_url": "", "pr_author": "",
        "base_branch": "", "head_branch": "", "pr_state": "", "pr_draft": False, "pr_merged": False,
        "labels": [],
        "update_type": "", "update_type_source": "",
        "alert_number": None, "alert_severity": "", "alert_package": "", "alert_url": "", "alert_state": "",
    }


def pr_fields(pr: dict[str, Any]) -> dict[str, Any]:
    """The ``pr_*`` keys of a subject from a pull request object (webhook or REST)."""
    base, head = pr.get("base") or {}, pr.get("head") or {}
    return {
        "pr_number": pr.get("number"),
        "pr_title": _s(pr.get("title")),
        "pr_url": _s(pr.get("html_url")),
        "pr_author": _s((pr.get("user") or {}).get("login")),
        "base_branch": _s(base.get("ref")),
        "head_branch": _s(head.get("ref")),
        "sha": _s(head.get("sha")),
        "pr_state": _s(pr.get("state")),
        "pr_draft": bool(pr.get("draft")),
        "pr_merged": bool(pr.get("merged") or pr.get("merged_at")),
        "labels": [_s(lbl.get("name")) for lbl in pr.get("labels") or [] if isinstance(lbl, dict)],
    }


def _checks(event: str, base: dict[str, Any], payload: dict[str, Any]) -> list[dict[str, Any]]:
    check = payload.get(event) or {}
    if base["action"] != "completed" or not check:
        return []
    suite = check if event == "check_suite" else (check.get("check_suite") or {})
    base.update(
        branch=_s(suite.get("head_branch") or check.get("head_branch")),
        sha=_s(check.get("head_sha")),
        conclusion=_s(check.get("conclusion")),
        check_name=_s(check.get("name") or (check.get("app") or {}).get("name")),
        check_url=_s(check.get("details_url") or check.get("html_url") or check.get("url")),
        check_app=_s((check.get("app") or {}).get("slug")),
    )
    prs = [p for p in check.get("pull_requests") or [] if isinstance(p, dict) and p.get("number")]
    if not prs:
        return [base]
    return [
        {**base, "pr_number": p["number"],
         "base_branch": _s((p.get("base") or {}).get("ref")),
         "head_branch": _s((p.get("head") or {}).get("ref"))}
        for p in prs
    ]


def subjects(event: str, payload: dict[str, Any], delivery_id: str | None = None) -> list[dict[str, Any]]:
    """The routable subjects of one (verified) delivery."""
    if event not in ROUTED_EVENTS or not isinstance(payload, dict):
        return []
    base = _blank(event, _s(payload.get("action")), payload, delivery_id)
    if not base["repo"]:
        return []
    if event in ("check_run", "check_suite"):
        return _checks(event, base, payload)
    if event == "pull_request":
        pr = payload.get("pull_request") or {}
        if not pr.get("number"):
            return []
        fields = pr_fields(pr)
        return [{**base, **fields, "branch": fields["head_branch"]}]
    if event == "push":
        ref = _s(payload.get("ref"))
        if not ref.startswith("refs/heads/") or payload.get("deleted"):
            return []
        return [{**base, "branch": ref[len("refs/heads/"):], "sha": _s(payload.get("after"))}]
    alert = payload.get("alert") or {}
    if not alert.get("number"):
        return []
    dependency = alert.get("dependency") or {}
    advisory = alert.get("security_advisory") or {}
    return [{
        **base,
        "alert_number": alert.get("number"),
        "alert_severity": _s(advisory.get("severity") or (alert.get("security_vulnerability") or {}).get("severity")),
        "alert_package": _s((dependency.get("package") or {}).get("name")),
        "alert_url": _s(alert.get("html_url")),
        "alert_state": _s(alert.get("state")),
    }]


def installation_view(installation: dict[str, Any]) -> dict[str, Any]:
    """The stored fields of an installation object (webhook or REST)."""
    account = installation.get("account") or {}
    return {
        "installation_id": int(installation["id"]),
        "account": _s(account.get("login")),
        "account_type": _s(account.get("type")),
        "repository_selection": _s(installation.get("repository_selection")) or "selected",
        "suspended": bool(installation.get("suspended_at")),
        "html_url": _s(installation.get("html_url")),
    }


def request_text(subject: dict[str, Any]) -> str:
    """One line describing a subject: a started run's request."""
    what = subject["event"].replace("_", " ")
    where = subject["repo"]
    if subject.get("pr_number"):
        where += f"#{subject['pr_number']}"
        if subject.get("pr_title"):
            where += f" ({subject['pr_title']})"
    elif subject.get("branch"):
        where += f"@{subject['branch']}"
    detail = subject.get("conclusion") or subject.get("action") or ""
    if subject.get("check_name"):
        detail = f"{subject['check_name']}: {detail}"
    return f"GitHub {what} {where} {detail}".strip()
