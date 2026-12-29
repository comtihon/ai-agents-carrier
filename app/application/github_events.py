"""What carrier does with a (verified) GitHub event.

:class:`GitHubEventRouter` is the use case behind ``POST
/api/v1/integrations/github/events``:

1. :meth:`~GitHubEventRouter.accept` (inside the request) drops a redelivered
   ``X-GitHub-Delivery``, keeps stored installations in sync
   (``installation`` / ``installation_repositories``), ignores events of
   installations carrier was never connected to, and normalises the rest into
   subjects (:mod:`app.infrastructure.github.events`);
2. :meth:`~GitHubEventRouter.process` (in the background, so GitHub gets its
   answer within its 10 s) fills in what the payload lacks (the pull
   request's author, title, update type), finds the first matching rule of
   the routing policy and either runs the built-in ``auto_merge`` action or
   starts the rule's workflow.

Everything GitHub-specific goes through the integration's
:class:`~app.infrastructure.github.client.GitHubClient`, so tests use a fake.
"""
from __future__ import annotations

import asyncio
import logging
import time
from typing import Any, Awaitable, Callable, Coroutine

from app.infrastructure.github import events as ev
from app.infrastructure.github import update_type as ut
from app.infrastructure.github.client import GitHubApiError, GitHubClient
from app.infrastructure.github.policy import (
    GitHubPolicy,
    Rule,
    checks_state,
    could_match,
    matching_rules,
    matches,
    merge_refusal,
    needs_pull_request,
    pull_refusal,
)

logger = logging.getLogger(__name__)

# (workflow_id, request, subject, trigger_info, trigger_message_id) -> run id | None
StartWorkflow = Callable[[str, str, dict[str, Any], dict[str, Any], str | None], Awaitable[str | None]]
# (graph_id, pr_head_key) -> bool — True when a run already exists for that key
FindPrHeadRun = Callable[[str, str], Awaitable[bool]]
Spawn = Callable[[Coroutine[Any, Any, Any]], Any]

# Upper bound on commit-status pages read by the all-checks gate (100 per page).
_MAX_STATUS_PAGES = 10


def pr_head_key(repo: str, pr_number: Any, sha: Any) -> str:
    """The ``dedupe: pr_head`` key: ``{repo}:{pr_number}:{sha}``."""
    return f"{repo}:{pr_number}:{sha}"


async def detect_update_type(client: GitHubClient, repo: str, pr: dict[str, Any], groups: dict[str, str]) -> ut.UpdateType:
    """The update type of a pull request, reading its head commit's
    Dependabot metadata. ``major`` when anything is unclear."""
    head = pr.get("head") or {}
    message = ""
    if head.get("sha"):
        try:
            commit = await client.get_commit(repo, str(head["sha"]))
            message = str((commit.get("commit") or {}).get("message") or "")
        except GitHubApiError as exc:
            logger.info("GitHub: could not read the head commit of %s#%s (%s)", repo, pr.get("number"), exc)
    return ut.detect(title=pr.get("title"), branch=head.get("ref"), commit_message=message, groups=groups)


async def auto_merge(client: GitHubClient, repo: str, number: int, policy: GitHubPolicy) -> dict[str, Any]:
    """The built-in ``auto_merge`` action: merge when every guard holds.

    Reads the pull request, its update type and the head commit's checks
    fresh from GitHub, and merges with the head SHA pinned, so a push after
    the check refuses the merge instead of merging unchecked code.
    """
    pr = await client.get_pull(repo, number)
    head_sha = str((pr.get("head") or {}).get("sha") or "")
    kind = await detect_update_type(client, repo, pr, policy.dependabot_groups)
    check_runs = await client.list_check_runs(repo, head_sha) if head_sha else []
    status = await client.combined_status(repo, head_sha) if head_sha else {}
    refusal = merge_refusal(policy.auto_merge, pr, kind.value, check_runs, status) if head_sha else "no head commit"
    outcome = {"action": "auto_merge", "repo": repo, "pr_number": number, **kind.to_dict()}
    if refusal:
        logger.info("GitHub auto-merge of %s#%s refused: %s", repo, number, refusal)
        return {**outcome, "merged": False, "reason": refusal}
    try:
        await client.merge_pull(repo, number, sha=head_sha, method=policy.auto_merge.merge_method)
    except GitHubApiError as exc:
        logger.warning("GitHub auto-merge of %s#%s failed: %s", repo, number, exc)
        return {**outcome, "merged": False, "reason": str(exc)}
    logger.info("GitHub auto-merged %s#%s (%s update, %s)", repo, number, kind.value, kind.source)
    return {**outcome, "merged": True, "reason": None}


# A workflow's merge waits at most this long for checks (2 h): an agent
# step has no limit, but a merge step should not hold a run for days.
MAX_MERGE_WAIT_SECONDS = 7200


async def merge_when_green(
    client: GitHubClient,
    repo: str,
    number: int,
    policy: GitHubPolicy,
    *,
    wait_seconds: float = 1800,
    poll_seconds: float = 30,
    method: str | None = None,
    sleep: Callable[[float], Awaitable[Any]] = asyncio.sleep,
    clock: Callable[[], float] = time.monotonic,
) -> dict[str, Any]:
    """A workflow's ``github`` step ``operation: merge``: wait until the pull
    request's head commit is green, then merge it with that SHA pinned. A pull
    request that is already merged counts as merged (``already_merged``).

    The guards of the ``auto_merge`` action apply (allowlisted base branch,
    never ``main`` / ``master``, allowlisted author, open, not a draft,
    mergeable) except the update type: this is how a workflow merges a major
    update it made green. A red check stops at once; pending checks (none
    reported yet, or still running) are polled until *wait_seconds*. A push
    while waiting restarts the wait on the new head.
    """
    wait_seconds = max(0.0, min(float(wait_seconds), MAX_MERGE_WAIT_SECONDS))
    deadline = clock() + wait_seconds
    outcome: dict[str, Any] = {"action": "merge", "repo": repo, "pr_number": number}
    while True:
        pr = await client.get_pull(repo, number)
        head_sha = str((pr.get("head") or {}).get("sha") or "")
        if pr.get("merged"):
            # Already merged: the goal is met. Above all a step re-run after a
            # restart (the merge happened, the step's completion was not yet
            # saved) must not report a failure and escalate a merged PR.
            return {**outcome, "merged": True, "already_merged": True, "sha": head_sha or None}
        refusal = pull_refusal(policy.auto_merge, pr) or ("" if head_sha else "no head commit")
        if refusal:
            return {**outcome, "merged": False, "reason": refusal, "sha": head_sha or None}
        check_runs = await client.list_check_runs(repo, head_sha)
        status = await client.combined_status(repo, head_sha)
        state, why = checks_state(check_runs, status)
        if state == "red":
            return {**outcome, "merged": False, "reason": why, "sha": head_sha}
        if state == "green":
            break
        if clock() >= deadline:
            return {**outcome, "merged": False, "reason": f"checks not green after {int(wait_seconds)} s: {why}",
                    "sha": head_sha}
        await sleep(max(1.0, min(float(poll_seconds), deadline - clock())))
    try:
        await client.merge_pull(repo, number, sha=head_sha, method=method or policy.auto_merge.merge_method)
    except GitHubApiError as exc:
        logger.warning("GitHub merge of %s#%s by a workflow failed: %s", repo, number, exc)
        return {**outcome, "merged": False, "reason": str(exc), "sha": head_sha}
    logger.info("GitHub: workflow merged %s#%s at %s", repo, number, head_sha[:12])
    return {**outcome, "merged": True, "reason": None, "sha": head_sha}


# The gate's skip reason when every check is done but none concluded with one
# of the rule's ``conclusions``: the next matching rule decides.
NO_MATCHING_CONCLUSION = "no matching conclusion"

class GitHubEventRouter:
    def __init__(
        self,
        integration: Any,
        *,
        start_workflow: StartWorkflow,
        spawn: Spawn | None = None,
        delivery_window_seconds: int = 259200,
        default_dedup_seconds: int = 3600,
        find_pr_head_run: FindPrHeadRun | None = None,
    ) -> None:
        self._github = integration
        self._start_workflow = start_workflow
        self._spawn = spawn
        self._delivery_window = int(delivery_window_seconds)
        self._default_dedup = int(default_dedup_seconds)
        self._find_pr_head_run = find_pr_head_run
        self._sweep_cursor = 0  # sweeper start offset, advanced when a tick hits its cap

    @property
    def _claims(self):
        return self._github.claims

    # ── inside the request ────────────────────────────────────────────────

    async def accept(self, event: str, delivery_id: str | None, payload: dict[str, Any]) -> dict[str, Any]:
        key = f"delivery:{delivery_id}" if delivery_id else None
        if key and self._claims is not None and not await self._claims.claim(key, self._delivery_window):
            logger.info("GitHub delivery %s (%s) already processed; ignored", delivery_id, event)
            return {"status": "duplicate"}
        try:
            return await self._accept(event, delivery_id, payload)
        except Exception:
            # Let GitHub's redelivery try again.
            if key and self._claims is not None:
                await self._claims.release(key)
            raise

    async def _accept(self, event: str, delivery_id: str | None, payload: dict[str, Any]) -> dict[str, Any]:
        if event == "ping":
            return {"status": "pong"}
        if event in ev.SYNC_EVENTS:
            return {"status": "synced", "result": await self._github.sync_from_event(event, payload)}
        if event not in ev.ROUTED_EVENTS:
            return {"status": "ignored", "reason": f"event {event!r} is not handled"}
        inst_id = (payload.get("installation") or {}).get("id")
        inst = await self._github.installations.get(int(inst_id)) if inst_id else None
        if inst is None or inst.suspended:
            return {"status": "ignored", "reason": "installation not connected to carrier"}
        subjects = ev.subjects(event, payload, delivery_id)
        if subjects and event in ev.ISSUE_EVENTS:
            subjects = await self._drop_own(subjects)
            if not subjects:
                return {"status": "ignored", "reason": "caused by carrier's own GitHub App"}
        if not subjects:
            return {"status": "ignored", "reason": "nothing to route"}
        if self._spawn is None:
            return {"status": "processed", "outcomes": await self.process(int(inst_id), subjects)}
        self._spawn(self._process_logged(int(inst_id), subjects))
        return {"status": "accepted", "subjects": len(subjects)}

    async def _drop_own(self, subjects: list[dict[str, Any]]) -> list[dict[str, Any]]:
        """Loop protection: an issue or comment carrier's own App wrote (a
        ``github`` step, an agent with an App token) never starts anything."""
        cfg = await self._github.config()
        app_id, slug = (cfg.app_id, cfg.app_slug) if cfg is not None else ("", "")
        kept = [s for s in subjects if not ev.is_own(s, app_id, slug)]
        if len(kept) < len(subjects):
            logger.info("GitHub %s on %s by carrier's own App; ignored", subjects[0]["event"], subjects[0]["repo"])
        return kept

    async def _process_logged(self, installation_id: int, subjects: list[dict[str, Any]]) -> None:
        try:
            await self.process(installation_id, subjects)
        except Exception:
            logger.exception("GitHub event processing failed (installation %s)", installation_id)

    # ── in the background ─────────────────────────────────────────────────

    async def process(self, installation_id: int, subjects: list[dict[str, Any]]) -> list[dict[str, Any]]:
        policy = await self._github.policy()
        if not policy.rules:
            return [{"rule": None, "action": None} for _ in subjects]
        client = await self._github.client(installation_id)
        outcomes = []
        for subject in subjects:
            if subject.get("pr_number") and needs_pull_request(policy):
                await self._enrich(client, subject, policy)
            candidates = matching_rules(policy, subject)
            if not candidates:
                outcomes.append({"rule": None, "action": None})
                continue
            for rule in candidates:
                outcome, try_next = await self._apply_rule(client, policy, rule, subject)
                if not try_next:
                    break
            outcomes.append({"rule": rule.name, **outcome})
        return outcomes

    async def _apply_rule(
        self, client: Any, policy: GitHubPolicy, rule: Rule, subject: dict[str, Any],
    ) -> tuple[dict[str, Any], bool]:
        """Carry out *rule* for *subject*: ``(outcome, try_next)``.

        ``try_next`` is True only when a ``wait_for_all_checks`` rule's gate
        found every check done but none with the rule's ``conclusions``: the
        rule is about another kind of commit (a red-PR rule on a green one),
        so the next matching rule decides. ``matches`` cannot tell, because
        such a rule's conclusions apply to all of the commit's checks, which
        only the gate fetches.
        """
        if rule.action == "auto_merge":
            if not subject.get("pr_number"):
                return {"action": "auto_merge", "merged": False, "reason": "not about a pull request"}, False
            return await auto_merge(client, subject["repo"], int(subject["pr_number"]), policy), False
        # Short-circuit: after matching, check the DB for an existing run
        # for this (workflow, repo, PR, SHA) before the expensive API calls.
        if rule.dedupe == "pr_head" and self._find_pr_head_run is not None:
            pr_number = subject.get("pr_number")
            sha = subject.get("sha")
            if pr_number and sha:
                head_key = pr_head_key(subject["repo"], pr_number, sha)
                if await self._find_pr_head_run(rule.workflow_id, head_key):
                    logger.info(
                        "GitHub rule '%s': run already exists for %s@%s; skipping",
                        rule.name, subject["repo"], str(sha)[:12],
                    )
                    return {"action": "workflow", "workflow_id": rule.workflow_id,
                            "run_id": None, "reason": "duplicate"}, False

        # wait_for_all_checks: skip unless every other CI check is done.
        # Fail closed when no SHA (can't evaluate the gate).
        if rule.wait_for_all_checks:
            if not subject.get("sha"):
                logger.info(
                    "GitHub rule '%s': wait_for_all_checks but no SHA in subject; skipping (fail-closed)",
                    rule.name,
                )
                return {"action": "workflow", "workflow_id": rule.workflow_id, "run_id": None,
                        "reason": "no sha for wait_for_all_checks"}, False
            # _check_all_completed also returns the fetched runs for reuse.
            wait_outcome, all_runs = await self._check_all_completed(client, rule, subject)
            if wait_outcome is not None:
                return wait_outcome, wait_outcome.get("reason") == NO_MATCHING_CONCLUSION
            # All checks completed: attach conclusions to the subject so
            # the agent sees the full picture at once.  Reuse the runs
            # already fetched by _check_all_completed.
            subject = {**subject, "all_check_runs": all_runs}
        return await self._run_workflow(rule, subject), False

    async def _check_all_completed(
        self,
        client: Any,
        rule: Rule,
        subject: dict[str, Any],
    ) -> tuple[dict[str, Any] | None, list[dict[str, Any]]]:
        """Check whether all CI checks for the head SHA are completed.

        Returns ``(skip_outcome, all_runs)`` where:
        - *skip_outcome* is ``None`` when the event should proceed, or a
          dict describing why it was skipped (caller appends it to outcomes).
        - *all_runs* is the list of check runs fetched (reused by the caller
          to avoid a second API call; empty list on error or early skip).

        Failure-closed: a GitHub API error causes a skip (not a proceed), so
        a transient error does not trigger premature runs.

        ``wait_exclude_checks`` defaults to carrier's own GitHub App slug if
        empty; it is extended with that slug when non-empty.  This prevents
        carrier's own in-progress check from blocking the gate.

        When all checks are complete, also verifies that at least one check's
        conclusion matches the rule's ``conclusions`` filter (the aggregate
        check), so a PR with a red check still triggers even if the last
        finisher was ``skipped``.

        Also includes the commit's combined status in the completeness gate: a
        status context in ``pending`` blocks the trigger.  ``error`` and
        ``failure`` contexts count as complete (the run's job is to fix them).
        Statuses are paged (100 per page); an incomplete listing fails closed.
        """
        sha = subject["sha"]
        repo = subject["repo"]
        outcome_base: dict[str, Any] = {
            "action": "workflow",
            "workflow_id": rule.workflow_id,
            "run_id": None,
        }

        # Build the exclusion set: always exclude carrier's own app slug.
        exclude = {s.strip().lower() for s in (rule.wait_exclude_checks or [])}
        try:
            cfg = await self._github.config()
            carrier_slug = str(cfg.app_slug or "").strip().lower() if cfg else ""
        except Exception:
            carrier_slug = ""
        if carrier_slug:
            exclude.add(carrier_slug)

        try:
            all_runs = await client.list_check_runs(repo, sha)
        except GitHubApiError as exc:
            logger.warning(
                "GitHub rule '%s': could not list check runs for %s@%s (%s); skipping (fail-closed)",
                rule.name, repo, sha[:12], exc,
            )
            return {**outcome_base, "reason": "api error listing checks"}, []

        try:
            combined = await self._all_statuses(client, repo, sha)
        except GitHubApiError as exc:
            logger.warning(
                "GitHub rule '%s': could not read commit status for %s@%s (%s); skipping (fail-closed)",
                rule.name, repo, sha[:12], exc,
            )
            return {**outcome_base, "reason": "api error reading commit status"}, []

        if combined is None:
            logger.warning(
                "GitHub rule '%s': commit status listing for %s@%s incomplete; skipping (fail-closed)",
                rule.name, repo, sha[:12],
            )
            return {**outcome_base, "reason": "commit status incomplete"}, []

        if not all_runs and not combined.get("total_count"):
            # No checks reported yet — this shouldn't happen on a
            # check_run.completed event, but be defensive.
            logger.info(
                "GitHub rule '%s': no check runs or commit statuses found for %s@%s; skipping",
                rule.name, repo, sha[:12],
            )
            return {**outcome_base, "reason": "no checks reported"}, []

        in_progress = [
            r for r in all_runs
            if r.get("status") != "completed"
            and str((r.get("app") or {}).get("slug") or "").lower() not in exclude
        ]
        if in_progress:
            logger.info(
                "GitHub rule '%s': %d check(s) still in progress for %s@%s; skipping",
                rule.name, len(in_progress), repo, sha[:12],
            )
            return {**outcome_base, "reason": "checks still in progress"}, []

        # Check combined commit status: any individual context in "pending" state
        # means not all status contexts have reported yet.  total_count == 0
        # means no status contexts exist → treat as complete (don't block).
        # We inspect statuses[] directly to avoid trusting the aggregate "state"
        # field which can be "pending" even when all contexts are done.
        if combined.get("total_count"):
            pending_contexts = [
                s for s in (combined.get("statuses") or [])
                if str(s.get("state") or "").lower() == "pending"
            ]
            if pending_contexts:
                logger.info(
                    "GitHub rule '%s': %d commit status context(s) pending for %s@%s; skipping",
                    rule.name, len(pending_contexts), repo, sha[:12],
                )
                return {**outcome_base, "reason": "commit status pending"}, []

        # Aggregate conclusion check: for wait_for_all_checks rules, the
        # rule's conclusions filter applies to the aggregate (any matching run)
        # rather than to the triggering event.  Trigger when ANY check's
        # conclusion matches, so a PR that failed a check is still processed
        # even if the last finisher was "skipped" or "neutral".
        if rule.conclusions:
            matching = [
                r for r in all_runs
                if str(r.get("conclusion") or "").lower() in {c.lower() for c in rule.conclusions}
            ]
            if not matching:
                logger.info(
                    "GitHub rule '%s': no check concluded with %s for %s@%s; skipping",
                    rule.name, rule.conclusions, repo, sha[:12],
                )
                return {**outcome_base, "reason": NO_MATCHING_CONCLUSION}, []

        return None, all_runs  # all done — proceed

    @staticmethod
    async def _all_statuses(client: Any, repo: str, sha: str) -> dict[str, Any] | None:
        """Combined status with every context, paged; ``None`` when the listing
        stays shorter than ``total_count`` (caller fails closed)."""
        first = await client.combined_status(repo, sha, page=1)
        total = int(first.get("total_count") or 0)
        statuses = list(first.get("statuses") or [])
        page = 1
        while len(statuses) < total and page < _MAX_STATUS_PAGES:
            page += 1
            batch = (await client.combined_status(repo, sha, page=page)).get("statuses") or []
            if not batch:
                break
            statuses.extend(batch)
        if len(statuses) < total:
            return None
        return {**first, "statuses": statuses}

    async def _enrich(self, client: GitHubClient, subject: dict[str, Any], policy: GitHubPolicy) -> None:
        """Add the pull request's author, title, labels and update type.

        A check event names the pull request only by number. The event's own
        commit stays the subject's ``sha``.
        """
        try:
            pr = await client.get_pull(subject["repo"], int(subject["pr_number"]))
        except GitHubApiError as exc:
            logger.warning("GitHub: could not read %s#%s (%s)", subject["repo"], subject["pr_number"], exc)
            subject.update(ut.UpdateType(ut.MAJOR, "fallback").to_dict())
            return
        sha = subject.get("sha")
        subject.update(ev.pr_fields(pr))
        if sha:
            subject["sha"] = sha
        subject.update((await detect_update_type(client, subject["repo"], pr, policy.dependabot_groups)).to_dict())

    async def _run_workflow(self, rule: Rule, subject: dict[str, Any]) -> dict[str, Any]:
        target = (
            subject.get("pr_number") or subject.get("issue_number") or subject.get("branch")
            or subject.get("alert_number") or "-"
        )
        # Per pull request and commit; per issue (``opened`` and ``labeled``
        # of one new issue start one run); per comment, so each new comment
        # on an issue can start one.
        version = subject.get("sha") or (f"c{subject['comment_id']}" if subject.get("comment_id") else "")
        outcome = {"action": "workflow", "workflow_id": rule.workflow_id}

        # --- dedup strategy ---
        head_key: str | None = None
        claim_key: str | None = None
        claim_window: int = 0
        if rule.dedupe == "pr_head":
            # Permanent dedup via the run repository's unique index.
            # One run per (workflow, repo, PR number, head SHA), regardless of
            # how many check_run events complete for that commit or how much
            # time passes.  The existing time-limited claim is skipped.
            pr_number = subject.get("pr_number")
            sha = subject.get("sha")
            if pr_number and sha:
                head_key = pr_head_key(subject["repo"], pr_number, sha)
            else:
                # No PR number or SHA: dedupe: pr_head cannot build a key.
                # Fall back to the claim-based path and log so the operator knows.
                logger.info(
                    "GitHub rule '%s': dedupe pr_head requested but subject has no pr_number/sha "
                    "(repo=%s event=%s); falling back to claim-based dedup",
                    rule.name, subject.get("repo"), subject.get("event"),
                )
                claim_key = f"rule:{rule.name}:{subject['repo']}:{target}:{version}"
                claim_window = (
                    self._default_dedup if rule.dedup_window_seconds is None else max(0, rule.dedup_window_seconds)
                )
                if claim_window and self._claims is not None and not await self._claims.claim(claim_key, claim_window):
                    logger.info(
                        "GitHub rule '%s': %s already started '%s' within %ss (claim fallback)",
                        rule.name, target, rule.workflow_id, claim_window,
                    )
                    return {**outcome, "run_id": None, "reason": "duplicate"}
        else:
            # Existing claim-based dedup within a time window.
            claim_key = f"rule:{rule.name}:{subject['repo']}:{target}:{version}"
            claim_window = self._default_dedup if rule.dedup_window_seconds is None else max(0, rule.dedup_window_seconds)
            if claim_window and self._claims is not None and not await self._claims.claim(claim_key, claim_window):
                logger.info(
                    "GitHub rule '%s': %s already started '%s' within %ss",
                    rule.name, target, rule.workflow_id, claim_window,
                )
                return {**outcome, "run_id": None, "reason": "duplicate"}

        trigger_info: dict[str, Any] = {
            "source": "github",
            "event": subject["event"],
            "action": subject.get("action"),
            "delivery_id": subject.get("delivery_id"),
            "rule": rule.name,
        }
        if head_key:
            # Pass the dedup key to the container via a private key in
            # trigger_info; the container extracts it before persisting the run.
            trigger_info["_pr_head_dedup_key"] = head_key

        message_id = f"github/{subject.get('delivery_id')}/{rule.name}/{target}" if subject.get("delivery_id") else None
        try:
            run_id = await self._start_workflow(rule.workflow_id, ev.request_text(subject), subject, trigger_info, message_id)
        except Exception:
            logger.exception("GitHub rule '%s': starting workflow '%s' failed", rule.name, rule.workflow_id)
            run_id = None

        if run_id is None:
            if claim_key and claim_window and self._claims is not None:
                await self._claims.release(claim_key)
            return {**outcome, "run_id": None, "reason": "not started"}

        if claim_key and claim_window and self._claims is not None:
            await self._claims.attach_run(claim_key, run_id)
        return {**outcome, "run_id": run_id, "reason": None}

    async def sweep_wait_for_all_checks(self, *, max_gate_evaluations: int = 50) -> str:
        """Periodic sweeper: recover PRs whose last check_run webhook was lost.

        Lists open PRs of every active installation's repositories, then, for
        each PR, mirrors the event path: enrich (only when a rule needs PR
        details), :func:`first_match` over the enabled rules, and proceed only
        when that first match is a ``wait_for_all_checks`` workflow rule.  PRs
        whose ``pr_head_dedup_key`` already has a run are skipped, then
        ``_check_all_completed`` gates the start.

        *max_gate_evaluations* caps GitHub-calling work per tick: each enrich
        and each gate evaluation counts one.  The PR list is walked from a
        cursor that advances across ticks, so PRs after the cap are reached on
        the next tick instead of starving.

        The unique index on ``pr_head_dedup_key`` makes concurrent duplicates
        harmless.  Returns a summary string for the schedule log.
        """
        policy = await self._github.policy()
        if policy is None:
            return "no policy configured"
        wait_rules = [r for r in policy.rules if r.enabled and r.wait_for_all_checks and r.action == "workflow"]
        if not wait_rules:
            return "no enabled wait_for_all_checks rules"

        installations_raw = await self._github.list_installations()
        if not installations_raw:
            return "no installations"

        # Flat, stable-ordered work list so the cursor can rotate over it.
        work: list[tuple[Any, int, str, dict[str, Any]]] = []
        for inst in installations_raw:
            inst_id = inst.get("installation_id")
            if not inst_id:
                continue
            if inst.get("suspended"):
                logger.info("sweeper: installation %s is suspended; skipping", inst_id)
                continue
            repos: list[str] = inst.get("repositories") or []
            if not repos:
                continue
            try:
                client = await self._github.client(inst_id)
            except Exception:
                logger.warning("sweeper: could not get client for installation %s", inst_id)
                continue
            for repo in repos:
                try:
                    prs = await client.list_pulls(repo)
                except GitHubApiError as exc:
                    logger.warning("sweeper: could not list PRs for %s (%s)", repo, exc)
                    continue
                work.extend((client, inst_id, repo, pr) for pr in prs)

        started = skipped_existing = skipped_pending = skipped_unmatched = api_errors = evals = 0
        rate_limited = False
        n = len(work)
        start_at = self._sweep_cursor % n if n else 0
        needs_pr = needs_pull_request(policy)

        for offset in range(n):
            client, inst_id, repo, pr = work[(start_at + offset) % n]
            pr_number = pr.get("number")
            head = pr.get("head") or {}
            sha = head.get("sha")
            if not pr_number or not sha:
                logger.warning("sweeper: PR in %s has no number or head SHA; skipping", repo)
                continue
            head_key = pr_head_key(repo, pr_number, sha)
            subject: dict[str, Any] = {
                "repo": repo,
                "pr_number": pr_number,
                "sha": sha,
                "installation_id": inst_id,
                "event": "check_run",
                "action": "completed",
                "pr_author": (pr.get("user") or {}).get("login"),
                "labels": [lb.get("name") for lb in (pr.get("labels") or []) if lb.get("name")],
                "branch": head.get("ref"),
                "base_branch": (pr.get("base") or {}).get("ref"),
                "pr_draft": pr.get("draft", False),
                "pr_state": pr.get("state", "open"),
                "pr_title": pr.get("title"),
            }
            # Pull requests no wait rule can match (another repo, base branch,
            # author or label) cost no API call: with an App installed on every
            # repository of an organisation they are most of the list, and
            # enriching them used up the gate budget before the PRs the rules
            # are about were reached.
            if not any(could_match(r, subject) for r in wait_rules):
                skipped_unmatched += 1
                continue

            # Cheap DB pre-check: nothing to do when every wait rule's
            # workflow already has a run for this key.
            if self._find_pr_head_run is not None:
                try:
                    exists = [await self._find_pr_head_run(r.workflow_id, head_key) for r in wait_rules]
                except Exception:
                    logger.warning("sweeper: DB check failed for %s; skipping", head_key)
                    continue
                if all(exists):
                    skipped_existing += 1
                    continue

            if evals >= max_gate_evaluations:
                rate_limited = True
                self._sweep_cursor = (start_at + offset) % n
                break

            if needs_pr:
                evals += 1
                await self._enrich(client, subject, policy)

            # Same semantics as the event path: the first matching rule decides,
            # unless it is a wait rule whose conclusions no check has (then the
            # next matching rule does).
            rule = None
            all_runs: list[dict[str, Any]] = []
            existing = budget_spent = False
            gate_skip: dict[str, Any] | None = None
            for candidate in matching_rules(policy, subject):
                if not (candidate.wait_for_all_checks and candidate.action == "workflow"):
                    break
                if self._find_pr_head_run is not None:
                    try:
                        if await self._find_pr_head_run(candidate.workflow_id, head_key):
                            existing = True
                            break
                    except Exception:
                        logger.warning("sweeper: DB check failed for %s rule '%s'; skipping", head_key, candidate.name)
                        break
                if evals >= max_gate_evaluations:
                    budget_spent = True
                    break
                evals += 1
                gate_skip, all_runs = await self._check_all_completed(client, candidate, subject)
                if gate_skip is None:
                    rule = candidate
                    break
                if gate_skip.get("reason") != NO_MATCHING_CONCLUSION:
                    break
            if existing:
                skipped_existing += 1
                continue
            if budget_spent:
                rate_limited = True
                self._sweep_cursor = (start_at + offset) % n
                break
            if rule is None:
                if gate_skip is not None:
                    if str(gate_skip.get("reason", "")).startswith(("api error", "commit status incomplete")):
                        api_errors += 1
                    else:
                        skipped_pending += 1
                continue

            # Gate passed: start through the normal path so dedup, claims and
            # the unique index all apply.
            try:
                result = await self._run_workflow(rule, {**subject, "all_check_runs": all_runs})
            except Exception:
                logger.exception("sweeper: _run_workflow failed for %s rule '%s'; continuing", head_key, rule.name)
                continue
            run_id = result.get("run_id")
            if run_id:
                started += 1
                logger.info(
                    "sweeper: started run %s for %s#%s@%s via rule '%s'",
                    run_id, repo, pr_number, str(sha)[:12], rule.name,
                )
        else:
            self._sweep_cursor = 0

        return (
            f"started={started} skipped_existing={skipped_existing} skipped_pending={skipped_pending} "
            f"skipped_unmatched={skipped_unmatched} "
            f"api_errors={api_errors} gate_calls={evals}" + (" rate_limited=true" if rate_limited else "")
        )
