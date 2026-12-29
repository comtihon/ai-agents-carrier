"""Routing policy of the GitHub integration: rules and the auto-merge guards.

Stored from the UI (``integrations`` collection, ``_id: "github_policy"``),
independent of where the App credentials come from, so a product's merge
policy is data, not code. Each event subject (:mod:`.events`) is checked
against the rules **in order; the first enabled rule that matches decides**
what happens to it:

* ``action: workflow`` starts the named carrier workflow with the subject as
  its trigger payload (at most once per rule, repository, pull request or
  branch, and commit within ``dedup_window_seconds``);
* ``action: auto_merge`` merges the pull request, but only when every guard
  of :class:`AutoMergePolicy` holds on the pull request as GitHub reports it
  *now* (see :func:`merge_refusal`); otherwise nothing is merged and the
  refusal is logged.

Example, the CI/CD loop of one product::

    rules:
      - {name: merge green deps, events: [check_run, check_suite], conclusions: [success],
         branches: [staging], authors: ["dependabot[bot]", "carrier-bot[bot]"],
         update_types: [patch, minor], action: auto_merge}
      - {name: fix red PR, events: [check_run], conclusions: [failure], pull_request: true,
         branches: [staging], action: workflow, workflow_id: fix-pr}
      - {name: escalate major, events: [check_run], conclusions: [success],
         update_types: [major], authors: ["dependabot[bot]"], action: workflow, workflow_id: review-major}
      - {name: red staging, events: [check_run], conclusions: [failure], pull_request: false,
         branches: [staging], action: workflow, workflow_id: fix-staging}
      - {name: issue to agent, events: [issues], actions: [opened, labeled], labels: [carrier],
         repos: [acme/*], action: workflow, workflow_id: issue-to-pr}
    auto_merge: {base_branches: [staging], authors: ["dependabot[bot]", "carrier-bot[bot]"],
                 update_types: [patch, minor], merge_method: squash}
"""
from __future__ import annotations

import fnmatch
from typing import Any, Literal

from pydantic import BaseModel, Field, field_validator, model_validator

from app.infrastructure.github.events import GREEN_CONCLUSIONS, ISSUE_EVENTS, ROUTED_EVENTS
from app.infrastructure.github.update_type import MAJOR, UPDATE_TYPES

# Never merged into, whatever the policy says.
PROTECTED_BRANCHES = frozenset({"main", "master"})
MERGEABLE_UPDATE_TYPES = ("patch", "minor")


def _clean(values: list[str]) -> list[str]:
    return [str(v).strip() for v in values or [] if str(v).strip()]


class Rule(BaseModel):
    name: str
    enabled: bool = True
    # Each filter: empty = any.
    events: list[str] = Field(default_factory=list)
    actions: list[str] = Field(default_factory=list)       # the delivery's action, e.g. opened, completed
    repos: list[str] = Field(default_factory=list)         # owner/name, globs allowed (acme/*)
    branches: list[str] = Field(default_factory=list)      # PR: its base branch; else the branch; globs allowed
    conclusions: list[str] = Field(default_factory=list)   # success, failure, timed_out, cancelled, ...
    authors: list[str] = Field(default_factory=list)       # see subject_author, e.g. dependabot[bot]
    labels: list[str] = Field(default_factory=list)        # any of these labels on the PR / issue
    # None of these labels on the PR / issue, e.g. needs_human: a PR a workflow
    # handed to a person is not picked up again on its next push.
    exclude_labels: list[str] = Field(default_factory=list)
    update_types: list[str] = Field(default_factory=list)  # patch, minor, major
    pull_request: bool | None = None                       # True: PR subjects only; False: none
    # issues / issue_comment events about a pull request (GitHub sends PR
    # conversations as issues): skipped unless the rule asks for them.
    on_pull_requests: bool = False
    action: Literal["workflow", "auto_merge"]
    workflow_id: str = ""
    dedup_window_seconds: int | None = None
    # "pr_head": one run per (workflow, repo, PR number, head SHA), stored
    # permanently in the run repository.  Replaces the time-limited claim.
    # Pair with ``wait_for_all_checks: true`` for check_run-triggered workflows
    # so the run starts only when all other CI is finished.
    # "" (default): existing claim-based deduplication within dedup_window_seconds.
    dedupe: Literal["", "pr_head"] = ""
    # When True, skip the event unless ALL other CI check runs on the head SHA
    # are completed (status == "completed").  The last check run's event triggers.
    # GitHub App slugs listed in ``wait_exclude_checks`` are ignored (use this
    # to skip carrier's own checks, which may still be in_progress).
    wait_for_all_checks: bool = False
    wait_exclude_checks: list[str] = Field(default_factory=list)

    @field_validator("events", "actions", "repos", "branches", "conclusions", "authors", "labels", "exclude_labels", "update_types", "wait_exclude_checks")
    @classmethod
    def _strip(cls, value: list[str]) -> list[str]:
        return _clean(value)

    @model_validator(mode="after")
    def _check(self) -> "Rule":
        self.name = self.name.strip()
        if not self.name:
            raise ValueError("a rule needs a name")
        unknown = set(self.events) - set(ROUTED_EVENTS)
        if unknown:
            raise ValueError(f"rule '{self.name}': unknown events {sorted(unknown)}; use {list(ROUTED_EVENTS)}")
        bad = set(self.update_types) - set(UPDATE_TYPES)
        if bad:
            raise ValueError(f"rule '{self.name}': unknown update types {sorted(bad)}")
        self.workflow_id = self.workflow_id.strip()
        if self.action == "workflow" and not self.workflow_id:
            raise ValueError(f"rule '{self.name}': action workflow needs a workflow_id")
        if (self.wait_for_all_checks or self.dedupe) and self.action != "workflow":
            raise ValueError(f"rule '{self.name}': dedupe / wait_for_all_checks apply only to action: workflow")
        if self.dedupe == "pr_head" and not self._targets_pull_requests():
            raise ValueError(
                f"rule '{self.name}': dedupe: pr_head needs a rule that targets pull requests "
                "(pull_request: true, or events limited to check_run / pull_request)"
            )
        if self.wait_for_all_checks and self.dedupe != "pr_head":
            raise ValueError(
                f"rule '{self.name}': wait_for_all_checks requires dedupe: pr_head "
                "(permanent dedup is needed to prevent repeated runs per commit)"
            )
        return self

    def _targets_pull_requests(self) -> bool:
        """The rule can only match PR subjects: ``pull_request: true`` or events
        restricted to ones that carry a PR (check_run, pull_request)."""
        if self.pull_request is True:
            return True
        return bool(self.events) and set(self.events) <= {"check_run", "pull_request"}


class AutoMergePolicy(BaseModel):
    """Guards of the built-in ``auto_merge`` action. All must hold."""

    base_branches: list[str] = Field(default_factory=list)   # empty: auto-merge never happens
    authors: list[str] = Field(default_factory=lambda: ["dependabot[bot]"])
    update_types: list[str] = Field(default_factory=lambda: list(MERGEABLE_UPDATE_TYPES))
    merge_method: Literal["merge", "squash", "rebase"] = "squash"

    @field_validator("base_branches", "authors", "update_types")
    @classmethod
    def _strip(cls, value: list[str]) -> list[str]:
        return _clean(value)

    @model_validator(mode="after")
    def _check(self) -> "AutoMergePolicy":
        protected = {b for b in self.base_branches if b.lower() in PROTECTED_BRANCHES}
        if protected:
            raise ValueError(f"auto-merge into {sorted(protected)} is never allowed")
        if any(ch in b for b in self.base_branches for ch in "*?["):
            raise ValueError("auto-merge base branches must be exact names, not patterns")
        bad = set(self.update_types) - set(MERGEABLE_UPDATE_TYPES)
        if bad:
            raise ValueError(f"auto-merge allows only {list(MERGEABLE_UPDATE_TYPES)} updates, not {sorted(bad)}")
        return self


class GitHubPolicy(BaseModel):
    rules: list[Rule] = Field(default_factory=list)
    auto_merge: AutoMergePolicy = Field(default_factory=AutoMergePolicy)
    # Dependabot group name -> the largest update type the group allows.
    dependabot_groups: dict[str, str] = Field(default_factory=dict)

    @model_validator(mode="after")
    def _check(self) -> "GitHubPolicy":
        names = [r.name for r in self.rules]
        dupes = sorted({n for n in names if names.count(n) > 1})
        if dupes:
            raise ValueError(f"rule names must be unique: {dupes}")
        self.dependabot_groups = {
            str(k).strip().lower(): str(v).strip().lower() for k, v in self.dependabot_groups.items() if str(k).strip()
        }
        bad = {v for v in self.dependabot_groups.values() if v not in UPDATE_TYPES}
        if bad:
            raise ValueError(f"dependabot group types must be one of {list(UPDATE_TYPES)}")
        return self


# ── matching ─────────────────────────────────────────────────────────────────


def _glob_any(value: str, patterns: list[str]) -> bool:
    value = value.lower()
    return any(fnmatch.fnmatchcase(value, p.lower()) for p in patterns)


def _in(value: str, allowed: list[str]) -> bool:
    return value.lower() in {a.lower() for a in allowed}


def subject_branch(subject: dict[str, Any]) -> str:
    """The branch rules match: a pull request's base, else the event's branch."""
    if subject.get("pr_number"):
        return subject.get("base_branch") or ""
    return subject.get("branch") or ""


def subject_author(subject: dict[str, Any]) -> str:
    """Whom ``authors`` is about: the comment's author for ``issue_comment``,
    the issue's for ``issues``, else the pull request's."""
    if subject.get("event") == "issue_comment":
        return subject.get("comment_author") or ""
    if subject.get("event") == "issues":
        return subject.get("issue_author") or ""
    return subject.get("pr_author") or ""


def matches(rule: Rule, subject: dict[str, Any]) -> bool:
    if not rule.enabled:
        return False
    if subject.get("issue_is_pr") and not rule.on_pull_requests:
        return False
    is_pr = bool(subject.get("pr_number"))
    is_issue = subject.get("event") in ISSUE_EVENTS
    labels = {str(x).lower() for x in subject.get("labels") or []}
    # For wait_for_all_checks rules the ``conclusions`` filter applies to the
    # aggregate (any check's conclusion across all check runs of the commit)
    # rather than to the triggering check run's conclusion.  Skipping the
    # per-event filter here ensures that even a "skipped" or "neutral" last
    # finisher can trigger the gate so the aggregate can be evaluated.
    effective_conclusions = [] if rule.wait_for_all_checks else rule.conclusions
    checks = (
        (rule.events, lambda: _in(subject["event"], rule.events)),
        (rule.actions, lambda: _in(subject.get("action") or "", rule.actions)),
        (rule.repos, lambda: _glob_any(subject.get("repo") or "", rule.repos)),
        (rule.branches, lambda: _glob_any(subject_branch(subject), rule.branches)),
        (effective_conclusions, lambda: _in(subject.get("conclusion") or "", rule.conclusions)),
        (rule.authors, lambda: (is_pr or is_issue) and _in(subject_author(subject), rule.authors)),
        (rule.labels, lambda: any(x.lower() in labels for x in rule.labels)),
        (rule.exclude_labels, lambda: not any(x.lower() in labels for x in rule.exclude_labels)),
        (rule.update_types, lambda: is_pr and _in(subject.get("update_type") or MAJOR, rule.update_types)),
    )
    if rule.pull_request is not None and rule.pull_request != is_pr:
        return False
    return all(test() for values, test in checks if values)


def could_match(rule: Rule, subject: dict[str, Any]) -> bool:
    """Whether *rule* may match *subject* once its pull request details are fetched.

    Only the filters a listed pull request cannot answer yet (``update_types``,
    ``conclusions``) are left out; repo, branch, author, labels and the rest
    apply as in :func:`matches`. ``False`` means the rule cannot match, so the
    pull request needs no API call on its behalf.
    """
    return matches(rule.model_copy(update={"update_types": [], "conclusions": []}), subject)


def first_match(policy: GitHubPolicy, subject: dict[str, Any]) -> Rule | None:
    return next((r for r in policy.rules if matches(r, subject)), None)


def matching_rules(policy: GitHubPolicy, subject: dict[str, Any]) -> list[Rule]:
    """Every rule that matches *subject*, in policy order. The first decides,
    except a ``wait_for_all_checks`` rule whose gate finds no check with its
    ``conclusions`` (see ``GitHubEventService._apply_rule``)."""
    return [r for r in policy.rules if matches(r, subject)]


def needs_pull_request(policy: GitHubPolicy) -> bool:
    """Whether any rule looks at pull request details (author, labels,
    update type, title) that a check event does not carry, so they must be
    fetched."""
    return any(
        r.enabled and (r.authors or r.labels or r.exclude_labels or r.update_types or r.action == "auto_merge") for r in policy.rules
    )


# ── auto-merge guards ────────────────────────────────────────────────────────


def checks_state(check_runs: list[dict[str, Any]], status: dict[str, Any]) -> tuple[str, str | None]:
    """``("green", None)``, ``("pending", why)`` or ``("red", why)`` for a commit's checks.

    Pending: no check reported yet, a check run not completed, or a pending
    combined status: waiting may still turn it green. Red: a check run that
    completed with anything but success / neutral / skipped, or a failing
    combined status.
    """
    statuses = int(status.get("total_count") or len(status.get("statuses") or []))
    if not check_runs and not statuses:
        return "pending", "no checks reported for the head commit"
    pending: str | None = None
    for run in check_runs:
        name = run.get("name") or "?"
        if run.get("status") != "completed":
            pending = pending or f"check '{name}' is still {run.get('status') or 'pending'}"
        elif run.get("conclusion") not in GREEN_CONCLUSIONS:
            return "red", f"check '{name}' concluded {run.get('conclusion')}"
    state = status.get("state")
    if statuses and state in ("failure", "error"):
        return "red", f"commit status is {state}"
    if statuses and state != "success":
        pending = pending or f"commit status is {state}"
    return ("pending", pending) if pending else ("green", None)


def checks_refusal(check_runs: list[dict[str, Any]], status: dict[str, Any]) -> str | None:
    """Why the commit's checks are not all green, or ``None`` when they are.

    Green: at least one check run or commit status, every check run completed
    with success / neutral / skipped, and the combined commit status not
    failing or pending.
    """
    statuses = int(status.get("total_count") or len(status.get("statuses") or []))
    if not check_runs and not statuses:
        return "no checks reported for the head commit"
    for run in check_runs:
        name = run.get("name") or "?"
        if run.get("status") != "completed":
            return f"check '{name}' is still {run.get('status') or 'pending'}"
        if run.get("conclusion") not in GREEN_CONCLUSIONS:
            return f"check '{name}' concluded {run.get('conclusion')}"
    state = status.get("state")
    if statuses and state != "success":
        return f"commit status is {state}"
    return None


def merge_refusal(
    policy: AutoMergePolicy,
    pr: dict[str, Any],
    update_type: str,
    check_runs: list[dict[str, Any]],
    status: dict[str, Any],
) -> str | None:
    """Why this pull request must not be auto-merged, or ``None`` if it may.

    *pr* is the pull request as the REST API reports it now, not as a webhook
    described it earlier.
    """
    refusal = pull_refusal(policy, pr)
    if refusal:
        return refusal
    if update_type not in MERGEABLE_UPDATE_TYPES or not _in(update_type, policy.update_types):
        return f"a {update_type or 'unknown'} update is not auto-merged"
    return checks_refusal(check_runs, status)


def pull_refusal(policy: AutoMergePolicy, pr: dict[str, Any]) -> str | None:
    """Why carrier must not merge this pull request whatever its checks say,
    or ``None``: the guards of every carrier merge except the update type.

    Shared by the ``auto_merge`` action (which also limits the update type)
    and a workflow's ``github`` step ``operation: merge`` (which merges a
    pull request a workflow made green, majors included).
    """
    base = str((pr.get("base") or {}).get("ref") or "")
    author = str((pr.get("user") or {}).get("login") or "")
    if pr.get("state") != "open" or pr.get("merged"):
        return "the pull request is not open"
    if pr.get("draft"):
        return "the pull request is a draft"
    if base.lower() in PROTECTED_BRANCHES:
        return f"merging into '{base}' is never allowed"
    if not _in(base, policy.base_branches):
        return f"base branch '{base}' is not in the auto-merge allowlist"
    if not _in(author, policy.authors):
        return f"author '{author}' is not in the auto-merge allowlist"
    if pr.get("mergeable") is False:
        return "GitHub reports the pull request as not mergeable"
    return None
