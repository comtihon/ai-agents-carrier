"""``sentry_trigger`` steps: which Sentry webhooks start which workflow runs.

Sentry sends every webhook of an internal integration to ONE URL
(``POST /api/v1/sentry/webhook``), signed with the integration's client
secret. The backend fans each delivery out to every enabled workflow whose
``sentry_trigger`` step matches it, and starts at most one run per workflow,
trigger and Sentry issue within the step's deduplication window.

Step fields (all optional)::

    - id: trigger
      type: sentry_trigger
      output_key: sentry_issue          # default
      actions: [created]                # issue: created | unresolved (regression) | resolved |
                                        #   assigned | ignored/archived; event_alert: triggered
      projects: [backend, frontend]     # project slugs (or numeric ids); empty = all
      levels: [error, fatal]            # empty = all
      dedup_window_seconds: 86400       # default SENTRY_DEDUP_WINDOW_SECONDS; 0 = no dedup

Downstream steps template the normalized issue: ``{sentry_issue.issue_id}``,
``{sentry_issue.short_id}``, ``{sentry_issue.title}``, ``{sentry_issue.permalink}``…
"""
from __future__ import annotations

from typing import Any

STEP_TYPE = "sentry_trigger"
DEFAULT_OUTPUT_KEY = "sentry_issue"
DEFAULT_ACTIONS = ("created",)
# Sentry resources a trigger can react to (Sentry-Hook-Resource).
TRIGGER_RESOURCES = ("issue", "event_alert")


def _s(value: Any) -> str:
    return "" if value is None else str(value)


def normalize(resource: str, payload: dict[str, Any]) -> dict[str, Any] | None:
    """A flat description of the issue a webhook is about, or ``None`` when
    the delivery is not about an issue (installation, comment, metric alert…)."""
    if not isinstance(payload, dict):
        return None
    data = payload.get("data") or {}
    action = _s(payload.get("action"))
    if resource == "issue":
        issue = data.get("issue") or {}
        if not issue.get("id"):
            return None
        project = issue.get("project") or {}
        return {
            "resource": "issue",
            "action": action,
            "issue_id": _s(issue.get("id")),
            "short_id": _s(issue.get("shortId")),
            "title": _s(issue.get("title")),
            "culprit": _s(issue.get("culprit")),
            "level": _s(issue.get("level")),
            "status": _s(issue.get("status")),
            "platform": _s(issue.get("platform")),
            "project": _s(project.get("slug")),
            "project_id": _s(project.get("id")),
            "permalink": _s(issue.get("permalink") or issue.get("web_url")),
            "count": _s(issue.get("count")),
            "user_count": issue.get("userCount"),
            "first_seen": _s(issue.get("firstSeen")),
            "last_seen": _s(issue.get("lastSeen")),
            "environment": "",
            "event_id": "",
            "triggered_rule": "",
        }
    if resource == "event_alert":
        event = data.get("event") or {}
        issue_id = event.get("issue_id") or event.get("group_id")
        if not issue_id:
            return None
        project = event.get("project")
        return {
            "resource": "event_alert",
            "action": action,
            "issue_id": _s(issue_id),
            "short_id": "",
            "title": _s(event.get("title")),
            "culprit": _s(event.get("culprit")),
            "level": _s(event.get("level")),
            "status": "",
            "platform": _s(event.get("platform")),
            # Alert payloads carry the numeric project id, not the slug.
            "project": _s(event.get("project_slug") or project),
            "project_id": _s(project),
            "permalink": _s(event.get("issue_url") or event.get("web_url")),
            "count": "",
            "user_count": None,
            "first_seen": "",
            "last_seen": "",
            "environment": _s(event.get("environment")),
            "event_id": _s(event.get("event_id")),
            "triggered_rule": _s(data.get("triggered_rule")),
        }
    return None


def _as_list(value: Any) -> list[str]:
    if value is None or value == "":
        return []
    if isinstance(value, str):
        return [v.strip() for v in value.split(",") if v.strip()]
    return [str(v).strip() for v in value if str(v).strip()]


def matches(step: dict[str, Any], issue: dict[str, Any]) -> bool:
    # Sentry renamed "ignored" to "archived"; accept either spelling.
    def canon(action: str) -> str:
        return "ignored" if action == "archived" else action

    actions = {canon(a) for a in (_as_list(step.get("actions")) or DEFAULT_ACTIONS)}
    if canon(issue["action"]) not in actions:
        return False
    projects = {p.lower() for p in _as_list(step.get("projects"))}
    if projects and not ({issue["project"].lower(), issue["project_id"]} & projects):
        return False
    levels = {lvl.lower() for lvl in _as_list(step.get("levels"))}
    if levels and issue["level"].lower() not in levels:
        return False
    return True


def dedup_window(step: dict[str, Any], default_seconds: int) -> int:
    raw = step.get("dedup_window_seconds")
    if raw is None or raw == "":
        return max(0, int(default_seconds))
    try:
        return max(0, int(raw))
    except (TypeError, ValueError):
        return max(0, int(default_seconds))


def dedup_key(workflow_id: str, step_id: str, issue: dict[str, Any]) -> str:
    return f"{workflow_id}:{step_id}:{issue['issue_id']}"


def request_text(issue: dict[str, Any]) -> str:
    ident = issue.get("short_id") or issue.get("issue_id")
    return f"Sentry {issue.get('action')} {ident}: {issue.get('title')}".strip()
