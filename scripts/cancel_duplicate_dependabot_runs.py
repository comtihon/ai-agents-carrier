"""Cancel duplicate non-terminal runs for the dependabot-fix workflow.

Runs accumulated before the ``dedupe: pr_head`` guard was deployed.  For each
*(repo, PR number, head SHA)* triplet there should be at most one run.  This
script groups ALL non-terminal runs of the workflow and keeps one per group:
a ``running`` / ``waiting_agent`` run if there is one (it is active), else the
newest.  The others are cancelled, except protected runs (``running`` /
``waiting_agent`` / ``waiting_approval``), which are never touched (only
reported).  ``waiting_quota`` / pending runs hold no agent and are cancellable.
Child runs of cancelled runs are cancelled too (again skipping protected ones).

With ``--apply`` the kept run also gets ``pr_head_dedup_key`` (same key format
as the app, ``app.application.github_events.pr_head_key``) so the event path
and the sweeper do not start another run for the same SHA.  If another run
already holds the key (unique index), that run is kept instead.

Runs whose key cannot be parsed to a strict (repo, PR, SHA) triplet are left
untouched — conservative, no-unkown-grouping policy.

Default is **dry-run**.  Pass ``--apply`` to persist the changes.

Usage::

    # preview (safe, default)
    python scripts/cancel_duplicate_dependabot_runs.py

    # apply changes
    python scripts/cancel_duplicate_dependabot_runs.py --apply

Settings are read from the application's ``Settings`` class (env vars or a
``.env`` file).  The relevant variables are ``MONGODB_URI`` and
``MONGODB_DATABASE``.
"""
from __future__ import annotations

import argparse
import asyncio
import datetime
import re
import sys
from collections import defaultdict
from typing import Any

from pymongo.errors import DuplicateKeyError

WORKFLOW_ID = "dependabot-fix"
TERMINAL_STATUSES = ["completed", "cancelled", "failed", "rejected"]
ACTIVE_STATUSES = ("running", "waiting_agent")  # preferred as the kept run
# Never cancelled: these hold (or are about to hold) an agent or a human decision.
# waiting_quota / pending hold no agent and stay cancellable.
PROTECTED_STATUSES = ("running", "waiting_agent", "waiting_approval")
CANCELLED_STATUS = "cancelled"

# Matches pr_head_dedup_key format: "owner/repo:pr_number:sha40"
_KEY_RE = re.compile(r"^(\S+/\S+):(\d+):([0-9a-f]{40})$")
# Fallback: parse from user_request text — strict, requires 40-char SHA
_REQ_RE = re.compile(r"(\S+/\S+?)#(\d+)[^0-9a-f]*([0-9a-f]{40})")


def _pr_key(r: dict[str, Any]) -> tuple[str, str, str] | None:
    """Return (repo, pr_number, sha) or None if the key cannot be determined strictly."""
    # Prefer the indexed field set at run creation.
    pk = (r.get("pr_head_dedup_key") or "").strip()
    if pk:
        m = _KEY_RE.match(pk)
        if m:
            return m.group(1), m.group(2), m.group(3)

    # Fallback: parse from user_request text.
    req = r.get("user_request") or ""
    m2 = _REQ_RE.search(req)
    if m2:
        return m2.group(1), m2.group(2), m2.group(3)

    return None


def plan_group(group: list[dict[str, Any]]) -> tuple[dict[str, Any], list[dict[str, Any]], list[dict[str, Any]]]:
    """``(keep, cancel, untouched_running)`` for one (repo, PR, SHA) group.

    *group* is newest-first.  Keep: the newest ``running`` / ``waiting_agent``
    run, else the newest run.  Cancel: every other run that is not protected
    (``running`` / ``waiting_agent`` / ``waiting_approval``).  Protected runs are
    never flipped; they are returned for reporting.
    """
    keep = next((r for r in group if r.get("status") in ACTIVE_STATUSES), group[0])
    others = [r for r in group if r is not keep]
    running = [r for r in others if r.get("status") in PROTECTED_STATUSES]
    cancel = [r for r in others if r.get("status") not in PROTECTED_STATUSES]
    return keep, cancel, running


async def _set_key(runs_col: Any, keep: dict[str, Any], key: str) -> dict[str, Any] | None:
    """Write the dedup key on *keep*.  ``None`` on success, else the run that holds the key."""
    try:
        await runs_col.update_one({"_id": keep["_id"]}, {"$set": {"pr_head_dedup_key": key}})
        return None
    except DuplicateKeyError:
        holder = await runs_col.find_one(
            {"graph_id": WORKFLOW_ID, "pr_head_dedup_key": key}, {"_id": 1, "status": 1},
        )
        return holder or {}


async def process(db: Any, *, apply: bool) -> dict[str, Any]:
    """Plan (and with *apply*, execute) the cleanup on *db*.  Returns a report dict."""
    from app.application.github_events import pr_head_key

    runs_col = db["graph_runs"]
    locks_col = db["quota_locks"]
    report: dict[str, Any] = {"keys_written": [], "cancelled": [], "running_untouched": [], "key_conflicts": []}

    cursor = runs_col.find(
        {"graph_id": WORKFLOW_ID, "status": {"$nin": TERMINAL_STATUSES}},
        {"_id": 1, "status": 1, "pr_head_dedup_key": 1, "user_request": 1, "created_at": 1, "parent_run_id": 1},
        sort=[("created_at", -1)],
    )
    all_runs: list[dict[str, Any]] = await cursor.to_list(length=None)
    print(f"Found {len(all_runs)} non-terminal runs for '{WORKFLOW_ID}'")

    groups: dict[tuple[str, str, str], list[dict[str, Any]]] = defaultdict(list)
    unkeyed = 0
    for r in all_runs:
        k = _pr_key(r)
        if k:
            groups[k].append(r)
        else:
            unkeyed += 1
    if unkeyed:
        print(f"  {unkeyed} run(s) have no parseable (repo, PR, SHA) key — left untouched")

    to_cancel: list[dict[str, Any]] = []
    plans: list[tuple[tuple[str, str, str], dict[str, Any], list[dict[str, Any]]]] = []
    header = f"{'repo:pr:sha':<58}  {'kept run_id':<26}  {'status':<14} cancel running"
    print()
    print(header)
    print("-" * (len(header) + 4))
    for (repo, pr_num, sha), group in sorted(groups.items()):
        keep, cancel, running = plan_group(group)
        plans.append(((repo, pr_num, sha), keep, cancel))
        to_cancel.extend(cancel)
        report["running_untouched"].extend(str(r["_id"]) for r in running)
        key_str = f"{repo}:{pr_num}:{sha[:12]}…"
        print(f"{key_str:<58}  {str(keep['_id']):<26}  {keep.get('status', '?'):<14} {len(cancel):<6} {len(running)}")

    print()
    print(f"Keep : {len(plans)}")
    print(f"Cancel: {len(to_cancel)}")
    if report["running_untouched"]:
        print(f"Extra running runs left untouched (stop them manually): {report['running_untouched']}")
    if not apply:
        print("\nDRY RUN — no changes made.  Re-run with --apply to persist.")
        return report

    now = datetime.datetime.now(datetime.timezone.utc)
    cancel_ids: list[Any] = []

    # Key the kept run first (it must hold the key before the others are cancelled).
    for (repo, pr_num, sha), keep, cancel in plans:
        key = pr_head_key(repo, pr_num, sha)
        group_cancel = list(cancel)
        if keep.get("pr_head_dedup_key") != key:
            holder = await _set_key(runs_col, keep, key)
            if holder is None:
                report["keys_written"].append(key)
            else:
                report["key_conflicts"].append({"key": key, "holder": str(holder.get("_id"))})
                hid = holder.get("_id")
                in_group = next((c for c in cancel if c["_id"] == hid), None)
                if keep.get("status") in ACTIVE_STATUSES:
                    pass  # the active run stays; the holder (if in the group) is cancelled below
                elif in_group is not None:
                    # keep the holder instead, cancel the previously kept run
                    group_cancel = [c for c in cancel if c["_id"] != hid] + [keep]
                else:
                    # the key belongs to a run outside the group (already terminal):
                    # the SHA has had its run — cancel the whole non-running group.
                    group_cancel = [*cancel, keep]
        # A protected run (waiting_approval etc.) can land here as the former
        # keep; it must never be cancelled, nor its children / quota entries.
        group_cancel = [c for c in group_cancel if c.get("status") not in PROTECTED_STATUSES]
        cancel_ids.extend(c["_id"] for c in group_cancel)
        report["cancelled"].extend(str(c["_id"]) for c in group_cancel)

    # Cancel (status guard: never flips a run that started running meanwhile).
    result = await runs_col.update_many(
        {"_id": {"$in": cancel_ids}, "status": {"$nin": [*TERMINAL_STATUSES, *PROTECTED_STATUSES]}},
        {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
    )
    print(f"Cancelled {result.modified_count} run(s) in graph_runs.")

    # Non-running children of the cancelled runs.
    parent_ids = [str(i) for i in cancel_ids]
    child_docs = await runs_col.find(
        {"parent_run_id": {"$in": parent_ids}, "status": {"$nin": [*TERMINAL_STATUSES, *PROTECTED_STATUSES]}}, {"_id": 1},
    ).to_list(length=None)
    child_ids = [d["_id"] for d in child_docs]
    if child_ids:
        child_result = await runs_col.update_many(
            {"_id": {"$in": child_ids}, "status": {"$nin": [*TERMINAL_STATUSES, *PROTECTED_STATUSES]}},
            {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
        )
        print(f"Cancelled {child_result.modified_count} child run(s).")
        report["cancelled"].extend(str(i) for i in child_ids)
    else:
        print("No cancellable child runs found.")

    # Drop parents and children from the quota locks (queue entries and active probe).
    lock_ids = [str(i) for i in [*cancel_ids, *child_ids]]
    queue_result = await locks_col.update_many(
        {"queue.run_id": {"$in": lock_ids}}, {"$pull": {"queue": {"run_id": {"$in": lock_ids}}}},
    )
    print(f"Removed queue entries in {queue_result.modified_count} lock document(s).")
    active_result = await locks_col.update_many(
        {"active.run_id": {"$in": lock_ids}}, {"$set": {"active": None, "updated_at": now}},
    )
    print(f"Cleared active probe in {active_result.modified_count} lock document(s).")

    print(f"pr_head_dedup_key written on {len(report['keys_written'])} run(s):")
    for k in report["keys_written"]:
        print(f"  {k}")
    for c in report["key_conflicts"]:
        print(f"  key already held: {c['key']} by run {c['holder']}")
    return report


async def run(*, apply: bool) -> None:
    # Resolve connection settings via the application's Settings class so we
    # always use the same URI (resolved_mongodb_uri handles OIDC etc.) and
    # database name as the app itself.
    from app.core.config import Settings

    settings = Settings()
    from motor.motor_asyncio import AsyncIOMotorClient

    motor_client: Any = AsyncIOMotorClient(settings.resolved_mongodb_uri())
    try:
        await process(motor_client[settings.mongodb_database], apply=apply)
    finally:
        motor_client.close()


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Cancel duplicate non-terminal dependabot-fix runs (dry-run by default).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__,
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        default=False,
        help="Persist the key and cancellations (default: dry-run)",
    )
    args = parser.parse_args()

    if args.apply:
        print("APPLY mode: changes will be written to MongoDB.")
    else:
        print("DRY-RUN mode (default): pass --apply to persist changes.")
    print()

    asyncio.run(run(apply=args.apply))


if __name__ == "__main__":
    main()
