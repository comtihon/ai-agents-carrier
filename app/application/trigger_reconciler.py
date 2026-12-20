"""Self-healing of event-triggered workflows.

GitHub routing rules (:mod:`app.application.github_events`) and
``sentry_trigger`` steps start runs only when an event arrives. When such a
run fails (an agent error, a usage limit, a carrier bug) nothing retries it
until another event comes, which may be never. The reconciler closes that
gap: on a schedule (one replica per tick, through the schedule service's
claims) it looks at what is still open and starts the workflow again where
the last run failed.

GitHub (every ``GITHUB_RECONCILE_INTERVAL_SECONDS``), for each enabled rule
with ``reconcile: true``:

1. lists the open pull requests of the App's installed repositories that
   pass the rule's static filters (repos, base branches, authors, labels);
2. skips the pull request while a run for it is active, after a run that
   ended without failing (completed, rejected, cancelled), and once the
   reconciler gave up on it;
3. rebuilds the event (the head commit's latest check run, or the
   ``pull_request`` event) as a webhook payload and runs it through the same
   code as a delivery: :func:`app.infrastructure.github.events.subjects`,
   enrichment and :func:`~app.infrastructure.github.policy.first_match`; the
   workflow starts only when this rule is the one that matches;
4. starts it through the rule's dedup claim, so the rule's window holds.

Sentry (every ``SENTRY_RECONCILE_INTERVAL_SECONDS``), for each enabled
workflow whose ``sentry_trigger`` step has ``reconcile: true``: the
organization's unresolved issues matching the step's projects/levels, as the
webhook would have described them (:func:`app.infrastructure.sentry.trigger.normalize`),
with the same per-issue dedup claim.

For both: at most ``RECONCILE_CONCURRENCY`` reconciler-started runs of a
workflow are active at once, nothing is started while an agent the workflow
needs is out of quota (:mod:`app.application.agent_availability`), and after
``RECONCILE_MAX_ATTEMPTS`` failed reconciler runs for one pull request or
issue the reconciler stops and comments once that a human is needed. A real
event (a new commit, a new delivery that starts a run) or a successful run
starts the count again.
"""
from __future__ import annotations

import logging
import time
import uuid
from collections import Counter
from datetime import datetime, timezone
from typing import Any, Awaitable, Callable

from app.domain.models.reconcile import ReconcileItem, ReconcileStatus

logger = logging.getLogger(__name__)

ACTIVE_STATUSES = ("running", "waiting_approval", "waiting_agent")
# Ended without failing: the workflow decided, retrying would redo it.
SETTLED_STATUSES = ("completed", "rejected", "cancelled")
MESSAGE_PREFIX = "reconcile/"
SENDER = "carrier-reconciler"

# (workflow_id, step, issue, message_id) -> ("started" | "duplicate" | "not_started", run_id)
StartSentry = Callable[[str, dict[str, Any], dict[str, Any], str], Awaitable[tuple[str, str | None]]]


def _now() -> datetime:
    return datetime.now(timezone.utc)


def _glob_any(value: str, patterns: list[str]) -> bool:
    import fnmatch

    return any(fnmatch.fnmatchcase(value.lower(), p.lower()) for p in patterns)


def _in(value: str, allowed: list[str]) -> bool:
    return value.lower() in {a.lower() for a in allowed}


def pr_passes_static_filters(rule: Any, repo: str, pr: dict[str, Any]) -> bool:
    """What a rule says about a pull request without its event: repository,
    base branch, author and labels. The rest (event, conclusion, update type)
    is decided by the rule itself on the rebuilt event."""
    if rule.repos and not _glob_any(repo, rule.repos):
        return False
    if rule.branches and not _glob_any(str((pr.get("base") or {}).get("ref") or ""), rule.branches):
        return False
    if rule.authors and not _in(str((pr.get("user") or {}).get("login") or ""), rule.authors):
        return False
    if rule.labels:
        labels = {str(lbl.get("name") or "").lower() for lbl in pr.get("labels") or [] if isinstance(lbl, dict)}
        if not any(lbl.lower() in labels for lbl in rule.labels):
            return False
    return True


def rebuild_github_event(
    rule: Any, repo: str, installation_id: int, pr: dict[str, Any], check_runs: list[dict[str, Any]],
) -> tuple[str, dict[str, Any]] | str:
    """``(event, webhook payload)`` as GitHub would deliver it for the pull
    request's current state, or the reason there is none yet."""
    from app.infrastructure.github.events import GREEN_CONCLUSIONS

    head, base = pr.get("head") or {}, pr.get("base") or {}
    common = {
        "repository": {"full_name": repo},
        "installation": {"id": int(installation_id)},
        "sender": {"login": SENDER},
    }
    events = list(rule.events) or ["check_run"]
    check_event = next((e for e in events if e in ("check_run", "check_suite")), None)
    if check_event is None:
        action = rule.actions[0] if rule.actions else "synchronize"
        return "pull_request", {**common, "action": action, "pull_request": pr}
    if not check_runs:
        return "no checks reported for the head commit"
    if any(c.get("status") != "completed" for c in check_runs):
        return "checks still running"
    red = [c for c in check_runs if c.get("conclusion") not in GREEN_CONCLUSIONS]
    chosen = dict(red[0] if red else check_runs[-1])
    pulls = [{"number": pr.get("number"), "base": {"ref": base.get("ref")}, "head": {"ref": head.get("ref")}}]
    if check_event == "check_suite":
        suite = {
            "head_branch": head.get("ref"), "head_sha": head.get("sha"), "conclusion": chosen.get("conclusion"),
            "app": chosen.get("app") or {}, "pull_requests": pulls, "url": chosen.get("url"),
        }
        return "check_suite", {**common, "action": "completed", "check_suite": suite}
    chosen.update(head_sha=head.get("sha"), pull_requests=pulls,
                  check_suite={**(chosen.get("check_suite") or {}), "head_branch": head.get("ref")})
    return "check_run", {**common, "action": "completed", "check_run": chosen}


def sentry_reconcile_action(step: dict[str, Any]) -> str | None:
    """The webhook action a reconciled issue is presented as: ``created`` or
    ``unresolved``, whichever the trigger listens to; None if neither."""
    from app.infrastructure.sentry.trigger import DEFAULT_ACTIONS, _as_list

    actions = _as_list(step.get("actions")) or list(DEFAULT_ACTIONS)
    for action in ("created", "unresolved"):
        if action in actions:
            return action
    return None


def sentry_reconcile_step(steps: list[dict[str, Any]]) -> dict[str, Any] | None:
    return next((s for s in steps or [] if s.get("type") == "sentry_trigger" and _truthy(s.get("reconcile"))), None)


def _truthy(value: Any) -> bool:
    if isinstance(value, str):
        return value.strip().lower() in ("1", "true", "yes", "on")
    return bool(value)


class _Pass:
    """Counters of one reconcile pass."""

    def __init__(self, source: str) -> None:
        self.source = source
        self.started_at = time.monotonic()
        self.candidates = 0
        self.started: list[str] = []
        self.skipped: Counter[str] = Counter()
        self.given_up = 0
        self.error: str | None = None

    def skip(self, reason: str) -> None:
        self.skipped[reason] += 1

    def status(self) -> ReconcileStatus:
        return ReconcileStatus(
            source=self.source,  # type: ignore[arg-type]
            last_reconcile_at=_now(),
            last_duration_ms=int((time.monotonic() - self.started_at) * 1000),
            last_candidates=self.candidates,
            last_started=list(self.started),
            last_skipped=dict(self.skipped),
            last_error=self.error,
        )


class TriggerReconciler:
    def __init__(
        self,
        *,
        store: Any,
        run_repository: Any,
        load_steps: Callable[[str], Awaitable[list[dict[str, Any]] | None]],
        list_workflows: Callable[[], Awaitable[list[tuple[str, list[dict[str, Any]]]]]],
        github: Any = None,
        router: Callable[[], Any] | None = None,
        sentry: Any = None,
        start_sentry: StartSentry | None = None,
        availability: Any = None,
        max_attempts: int = 3,
        concurrency: int = 1,
        sentry_max_issues: int = 100,
    ) -> None:
        from app.application.agent_availability import AlwaysAvailable

        self._store = store
        self._runs = run_repository
        self._load_steps = load_steps
        self._list_workflows = list_workflows
        self._github = github
        self._router = router
        self._sentry = sentry
        self._start_sentry = start_sentry
        self._availability = availability or AlwaysAvailable()
        self._max_attempts = max(1, int(max_attempts))
        self._concurrency = max(1, int(concurrency))
        self._sentry_max_issues = int(sentry_max_issues)

    # ── shared ────────────────────────────────────────────────────────────

    async def _refresh_availability(self) -> None:
        snapshot = getattr(self._availability, "snapshot", None)
        if snapshot is not None:
            await snapshot()

    async def _budget(self, workflow_id: str, steps: list[dict[str, Any]] | None, p: _Pass) -> tuple[int, str]:
        """How many runs of *workflow_id* this pass may start, and why not more."""
        from app.application.agent_availability import workflow_blocked_until

        if steps is None:
            return 0, "workflow not found or disabled"
        blocked = await workflow_blocked_until(self._availability, steps)
        if blocked is not None:
            until, agent = blocked
            logger.info("reconcile %s: workflow '%s' starts nothing, agent '%s' is usage-limited until %s",
                        p.source, workflow_id, agent, until.isoformat())
            return 0, "agent usage-limited"
        inflight = 0
        count = getattr(self._runs, "count_incomplete_by_trigger_prefix", None)
        if count is not None:
            inflight = await count(workflow_id, MESSAGE_PREFIX)
        return max(0, self._concurrency - inflight), "concurrency"

    async def _decide(
        self, key: str, version: str, workflow_id: str, backfill: dict[str, Any],
    ) -> tuple[str, ReconcileItem | None, str | None]:
        """``("start" | "give_up" | <skip reason>, item, last error)`` for one item."""
        item = await self._store.get(key)
        if item is not None and version and item.version and item.version != version:
            # A new commit: a fresh start for this pull request.
            await self._store.reset(key, version)
            item = await self._store.get(key)
        run = None
        if item is not None and item.last_run_id:
            run = await self._runs.get(item.last_run_id)
        elif item is None:
            latest = getattr(self._runs, "latest_triggered_run", None)
            found = await latest(workflow_id, backfill) if latest is not None else None
            if found is not None:
                run = await self._runs.get(found[0])
        status = run.status if run is not None else None
        error = None
        if run is not None and isinstance(run.state, dict) and run.state.get("error"):
            error = str(run.state["error"])[:500]
        if status in ACTIVE_STATUSES:
            return "active run", item, error
        if status in SETTLED_STATUSES:
            if status == "completed" and item is not None and item.attempts:
                await self._store.reset(key, item.version, keep_run=True)
            return f"last run {status}", item, error
        if item is not None and item.gave_up:
            return "gave up", item, error
        if status == "failed" and item is not None and item.attempts >= self._max_attempts:
            return "give_up", item, error
        return "start", item, error

    # ── GitHub ────────────────────────────────────────────────────────────

    async def reconcile_github(self) -> ReconcileStatus:
        p = _Pass("github")
        try:
            await self._github_pass(p)
        except Exception as exc:  # noqa: BLE001 - logged and shown in the status
            logger.exception("reconcile github: pass failed")
            p.error = f"{type(exc).__name__}: {exc}"[:500]
        return await self._finish(p)

    async def _github_pass(self, p: _Pass) -> None:
        if self._github is None or self._router is None:
            return
        policy = await self._github.policy()
        rules = [r for r in policy.rules if r.enabled and r.reconcile and r.action == "workflow"]
        if not rules:
            return
        await self._refresh_availability()
        router = self._router()
        # workflow -> [(rule, installation id, client, repo, pr)]
        work: dict[str, list[tuple[Any, int, Any, str, dict[str, Any]]]] = {}
        for inst in await self._github.installations.list_all():
            if inst.suspended:
                continue
            repos = list(inst.repositories)
            if not repos:
                try:
                    repos = await (await self._github.app_api()).list_installation_repositories(inst.installation_id)
                except Exception as exc:  # noqa: BLE001
                    logger.warning("reconcile github: listing repositories of installation %s failed: %s",
                                   inst.installation_id, exc)
                    continue
            client = await self._github.client(inst.installation_id)
            for repo in repos:
                wanted = [r for r in rules if not r.repos or _glob_any(repo, r.repos)]
                if not wanted:
                    continue
                try:
                    pulls = await client.list_pulls(repo, state="open")
                except Exception as exc:  # noqa: BLE001
                    logger.warning("reconcile github: listing pull requests of %s failed: %s", repo, exc)
                    p.skip("listing failed")
                    continue
                for pr in sorted(pulls, key=lambda x: int(x.get("number") or 0)):
                    for rule in wanted:
                        if pr_passes_static_filters(rule, repo, pr):
                            work.setdefault(rule.workflow_id, []).append((rule, inst.installation_id, client, repo, pr))
        for workflow_id, items in work.items():
            p.candidates += len(items)
            budget, why = await self._budget(workflow_id, await self._load_steps(workflow_id), p)
            for rule, inst_id, client, repo, pr in items:
                try:
                    if await self._github_item(p, router, policy, rule, inst_id, client, repo, pr,
                                               None if budget > 0 else why):
                        budget -= 1
                except Exception:  # noqa: BLE001 - one pull request must not stop the pass
                    logger.exception("reconcile github: %s#%s (rule '%s') failed", repo, pr.get("number"), rule.name)
                    p.skip("error")

    async def _github_item(
        self, p: _Pass, router: Any, policy: Any, rule: Any, inst_id: int, client: Any, repo: str, pr: dict[str, Any],
        hold: str | None = None,
    ) -> bool:
        """One pull request; *hold*: why nothing may be started now (the
        decision and giving up still happen)."""
        from app.infrastructure.github import events as ev

        number = int(pr["number"])
        sha = str((pr.get("head") or {}).get("sha") or "")
        key = router.reconcile_key(rule, {"repo": repo, "pr_number": number})
        decision, item, error = await self._decide(
            key, sha, rule.workflow_id, {"repo": repo, "pr_number": number, "sha": sha},
        )
        if decision == "give_up":
            await self._give_up_github(p, key, client, repo, number, rule, item, error)
            return False
        if decision != "start":
            p.skip(decision)
            return False
        if hold:
            p.skip(hold)
            return False
        check_runs = await client.list_check_runs(repo, sha) if sha else []
        rebuilt = rebuild_github_event(rule, repo, inst_id, pr, check_runs)
        if isinstance(rebuilt, str):
            p.skip(rebuilt)
            return False
        event, payload = rebuilt
        delivery = f"reconcile-{uuid.uuid4().hex[:12]}"
        subjects = [s for s in ev.subjects(event, payload, delivery) if int(s.get("pr_number") or 0) == number]
        if not subjects:
            p.skip("no subject")
            return False
        subject = subjects[0]
        matched = await router.match(client, policy, subject)
        if matched is None or matched.name != rule.name:
            p.skip("rule does not match")
            return False
        attempt = (item.attempts if item is not None else 0) + 1
        outcome = await router.start_rule_workflow(
            rule, subject, reconciled=True,
            message_id=f"{MESSAGE_PREFIX}github/{rule.name}/{repo}#{number}/{sha[:12]}/{attempt}-{delivery[-6:]}",
        )
        run_id = outcome.get("run_id")
        if not run_id:
            p.skip(str(outcome.get("reason") or "not started"))
            return False
        p.started.append(run_id)
        logger.info(
            "reconcile github: rule '%s' started run %s of '%s' for %s#%s (attempt %s/%s, %s %s)",
            rule.name, run_id, rule.workflow_id, repo, number, attempt, self._max_attempts,
            subject.get("event"), subject.get("conclusion") or subject.get("action") or "",
        )
        return True

    async def _give_up_github(
        self, p: _Pass, key: str, client: Any, repo: str, number: int, rule: Any, item: Any, error: str | None,
    ) -> None:
        if not await self._store.mark_gave_up(key, error):
            p.skip("gave up")
            return
        p.given_up += 1
        attempts = item.attempts if item is not None else self._max_attempts
        logger.info("reconcile github: gave up on %s#%s (rule '%s') after %s attempts: %s",
                    repo, number, rule.name, attempts, error or "-")
        text = (
            f"carrier gave up after {attempts} attempts: {error or 'the run failed'}, needs a human.\n\n"
            f"(workflow `{rule.workflow_id}`, routing rule `{rule.name}`; a new commit or event starts it again)"
        )
        try:
            await client.comment(repo, number, text)
        except Exception as exc:  # noqa: BLE001 - the flag is set; the comment is a courtesy
            logger.warning("reconcile github: commenting on %s#%s failed: %s", repo, number, exc)

    # ── Sentry ────────────────────────────────────────────────────────────

    async def reconcile_sentry(self) -> ReconcileStatus:
        p = _Pass("sentry")
        try:
            await self._sentry_pass(p)
        except Exception as exc:  # noqa: BLE001
            logger.exception("reconcile sentry: pass failed")
            p.error = f"{type(exc).__name__}: {exc}"[:500]
        return await self._finish(p)

    async def _sentry_pass(self, p: _Pass) -> None:
        from app.infrastructure.sentry import trigger as st

        if self._sentry is None or self._start_sentry is None:
            return
        triggers = []
        for workflow_id, steps in await self._list_workflows():
            step = sentry_reconcile_step(steps)
            if step is None:
                continue
            action = sentry_reconcile_action(step)
            if action is None:
                logger.warning("reconcile sentry: workflow '%s' step '%s' listens to neither created nor "
                               "unresolved; nothing to reconcile", workflow_id, step.get("id"))
                continue
            triggers.append((workflow_id, steps, step, action))
        if not triggers:
            return
        client = await self._sentry.client()
        await self._refresh_availability()
        issues = await client.list_issues("is:unresolved", limit=self._sentry_max_issues)
        for workflow_id, steps, step, action in triggers:
            budget, why = await self._budget(workflow_id, steps, p)
            # Oldest first: the issue that waited longest goes next.
            for raw in sorted(issues, key=lambda i: str(i.get("firstSeen") or "")):
                issue = st.normalize("issue", {"action": action, "data": {"issue": raw}})
                if issue is None or not st.matches(step, issue):
                    continue
                p.candidates += 1
                try:
                    if await self._sentry_item(p, client, workflow_id, step, issue, None if budget > 0 else why):
                        budget -= 1
                except Exception:  # noqa: BLE001
                    logger.exception("reconcile sentry: issue %s (workflow '%s') failed", issue["issue_id"], workflow_id)
                    p.skip("error")

    @staticmethod
    def sentry_key(workflow_id: str, step_id: str, issue_id: str) -> str:
        return f"sentry:{workflow_id}:{step_id}:{issue_id}"

    async def _sentry_item(
        self, p: _Pass, client: Any, workflow_id: str, step: dict[str, Any], issue: dict[str, Any], hold: str | None = None,
    ) -> bool:
        assert self._start_sentry is not None
        key = self.sentry_key(workflow_id, step["id"], issue["issue_id"])
        decision, item, error = await self._decide(key, "", workflow_id, {"issue_id": issue["issue_id"]})
        if decision == "give_up":
            if not await self._store.mark_gave_up(key, error):
                p.skip("gave up")
                return False
            p.given_up += 1
            attempts = item.attempts if item is not None else self._max_attempts
            logger.info("reconcile sentry: gave up on issue %s (workflow '%s') after %s attempts: %s",
                        issue["issue_id"], workflow_id, attempts, error or "-")
            try:
                await client.comment(issue["issue_id"], (
                    f"carrier gave up after {attempts} attempts: {error or 'the run failed'}, needs a human. "
                    f"(workflow '{workflow_id}'; a regression or a new event starts it again)"
                ))
            except Exception as exc:  # noqa: BLE001
                logger.warning("reconcile sentry: commenting on issue %s failed: %s", issue["issue_id"], exc)
            return False
        if decision != "start":
            p.skip(decision)
            return False
        if hold:
            p.skip(hold)
            return False
        attempt = (item.attempts if item is not None else 0) + 1
        message_id = f"{MESSAGE_PREFIX}sentry/{workflow_id}/{issue['issue_id']}/{attempt}-{uuid.uuid4().hex[:6]}"
        outcome, run_id = await self._start_sentry(workflow_id, step, issue, message_id)
        if not run_id:
            p.skip(outcome)
            return False
        p.started.append(run_id)
        logger.info("reconcile sentry: started run %s of '%s' for issue %s (attempt %s/%s)",
                    run_id, workflow_id, issue.get("short_id") or issue["issue_id"], attempt, self._max_attempts)
        return True

    # ── status ────────────────────────────────────────────────────────────

    async def _finish(self, p: _Pass) -> ReconcileStatus:
        status = p.status()
        logger.info(
            "reconcile %s: %d candidate(s), started %d, gave up %d, skipped %s%s",
            p.source, p.candidates, len(p.started), p.given_up, dict(p.skipped) or "-",
            f", error: {p.error}" if p.error else "",
        )
        try:
            await self._store.save_status(status, started=len(p.started), given_up=p.given_up)
        except Exception:  # noqa: BLE001
            logger.warning("reconcile %s: saving the status failed", p.source, exc_info=True)
        return status

    async def describe(self, *, settings: Any = None) -> dict[str, Any]:
        """The status endpoint's answer."""
        out: dict[str, Any] = {}
        for source in ("github", "sentry"):
            out[source] = (await self._store.get_status(source)).model_dump(mode="json")
        out["gave_up"] = [i.model_dump(mode="json") for i in await self._store.list_gave_up()]
        if settings is not None:
            out["settings"] = {
                "enabled": bool(getattr(settings, "reconcile_enabled", True)),
                "github_interval_seconds": settings.github_reconcile_interval_seconds,
                "sentry_interval_seconds": settings.sentry_reconcile_interval_seconds,
                "max_attempts": self._max_attempts,
                "concurrency": self._concurrency,
            }
        return out
