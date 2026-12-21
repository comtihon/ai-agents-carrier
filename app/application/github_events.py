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
    first_match,
    merge_refusal,
    needs_pull_request,
    pull_refusal,
)

logger = logging.getLogger(__name__)

# (workflow_id, request, subject, trigger_info, trigger_message_id) -> run id | None
StartWorkflow = Callable[[str, str, dict[str, Any], dict[str, Any], str | None], Awaitable[str | None]]
Spawn = Callable[[Coroutine[Any, Any, Any]], Any]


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
    request's head commit is green, then merge it with that SHA pinned.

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


class GitHubEventRouter:
    def __init__(
        self,
        integration: Any,
        *,
        start_workflow: StartWorkflow,
        spawn: Spawn | None = None,
        delivery_window_seconds: int = 259200,
        default_dedup_seconds: int = 3600,
    ) -> None:
        self._github = integration
        self._start_workflow = start_workflow
        self._spawn = spawn
        self._delivery_window = int(delivery_window_seconds)
        self._default_dedup = int(default_dedup_seconds)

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
            rule = first_match(policy, subject)
            if rule is None:
                outcomes.append({"rule": None, "action": None})
                continue
            if rule.action == "auto_merge":
                if not subject.get("pr_number"):
                    outcome = {"action": "auto_merge", "merged": False, "reason": "not about a pull request"}
                else:
                    outcome = await auto_merge(client, subject["repo"], int(subject["pr_number"]), policy)
            else:
                # wait_for_all_checks: skip unless every other CI check is done.
                if rule.wait_for_all_checks and subject.get("sha"):
                    wait_outcome = await self._check_all_completed(client, rule, subject)
                    if wait_outcome is not None:
                        outcomes.append({"rule": rule.name, **wait_outcome})
                        continue
                    # All checks completed: attach conclusions to the subject so
                    # the agent sees the full picture at once.
                    all_runs = await client.list_check_runs(subject["repo"], subject["sha"])
                    subject = {**subject, "all_check_runs": all_runs}
                outcome = await self._run_workflow(rule, subject)
            outcomes.append({"rule": rule.name, **outcome})
        return outcomes

    async def _check_all_completed(
        self,
        client: Any,
        rule: "Rule",
        subject: dict[str, Any],
    ) -> dict[str, Any] | None:
        """Return a skip-outcome if any check run on the head SHA is still in
        progress, ``None`` if all are completed (or no checks reported yet, in
        which case we also skip to avoid a spurious first-check trigger).

        Check runs whose ``app.slug`` is listed in
        ``rule.wait_exclude_checks`` are ignored (use this to exclude
        carrier's own check runs).
        """
        sha = subject["sha"]
        try:
            all_runs = await client.list_check_runs(subject["repo"], sha)
        except GitHubApiError as exc:
            logger.warning(
                "GitHub rule '%s': could not list check runs for %s@%s (%s); proceeding",
                rule.name, subject["repo"], sha[:12], exc,
            )
            return None  # proceed rather than silently swallow the event
        exclude = {s.strip().lower() for s in (rule.wait_exclude_checks or [])}
        in_progress = [
            r for r in all_runs
            if r.get("status") != "completed"
            and str((r.get("app") or {}).get("slug") or "").lower() not in exclude
        ]
        if not all_runs:
            # No checks reported yet — this shouldn't happen on a
            # check_run.completed event, but be defensive.
            logger.info(
                "GitHub rule '%s': no check runs found for %s@%s; skipping",
                rule.name, subject["repo"], sha[:12],
            )
            return {"action": "workflow", "workflow_id": rule.workflow_id,
                    "run_id": None, "reason": "no checks reported"}
        if in_progress:
            logger.info(
                "GitHub rule '%s': %d check(s) still in progress for %s@%s; skipping",
                rule.name, len(in_progress), subject["repo"], sha[:12],
            )
            return {"action": "workflow", "workflow_id": rule.workflow_id,
                    "run_id": None, "reason": "checks still in progress"}
        return None  # all done — proceed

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
        pr_head_key: str | None = None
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
                pr_head_key = f"{subject['repo']}:{pr_number}:{sha}"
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
        if pr_head_key:
            # Pass the dedup key to the container via a private key in
            # trigger_info; the container extracts it before persisting the run.
            trigger_info["_pr_head_dedup_key"] = pr_head_key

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
