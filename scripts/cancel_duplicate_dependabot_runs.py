"""Cancel duplicate waiting_quota runs for the dependabot-fix workflow.

Runs accumulated before the ``dedupe: pr_head`` guard was deployed.  For each
*(repo, PR number, head SHA)* triplet there should be at most one run.  This
script keeps the newest one and cancels the older duplicates.

Runs whose key cannot be parsed to a strict (repo, PR, SHA) triplet are left
untouched — conservative, no-unkown-grouping policy.

Default is **dry-run**.  Pass ``--apply`` to persist the changes.

Usage::

    # preview (safe, default)
    python scripts/cancel_duplicate_dependabot_runs.py

    # apply changes
    python scripts/cancel_duplicate_dependabot_runs.py --apply

Settings are read from the application's ``Settings`` class (env vars with the
``CARRIER_*`` prefix, or a ``.env`` file).  The relevant variables are
``CARRIER_MONGODB_URI`` (or ``MONGODB_URI``) and
``CARRIER_MONGODB_DATABASE`` (or ``MONGODB_DATABASE``).
"""
from __future__ import annotations

import argparse
import asyncio
import datetime
import re
import sys
from collections import defaultdict
from typing import Any

WORKFLOW_ID = "dependabot-fix"
CANCEL_STATUS = "waiting_quota"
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


async def run(*, apply: bool) -> None:
    # Resolve connection settings via the application's Settings class so we
    # always use the same URI (resolved_mongodb_uri handles SRV etc.) and
    # database name as the app itself.
    from app.core.config import Settings

    settings = Settings()
    uri = settings.resolved_mongodb_uri()
    db_name = settings.mongodb_database

    from motor.motor_asyncio import AsyncIOMotorClient

    motor_client: Any = AsyncIOMotorClient(uri)
    db = motor_client[db_name]
    runs_col = db["graph_runs"]
    locks_col = db["quota_locks"]

    # ------------------------------------------------------------------
    # 1. Fetch all waiting_quota runs for this workflow.
    # ------------------------------------------------------------------
    cursor = runs_col.find(
        {"graph_id": WORKFLOW_ID, "status": CANCEL_STATUS},
        {
            "_id": 1,
            "status": 1,
            "pr_head_dedup_key": 1,
            "user_request": 1,
            "created_at": 1,
            "parent_run_id": 1,
        },
        sort=[("created_at", -1)],
    )
    all_runs: list[dict[str, Any]] = await cursor.to_list(length=None)
    print(f"Found {len(all_runs)} '{CANCEL_STATUS}' runs for '{WORKFLOW_ID}'")

    # ------------------------------------------------------------------
    # 2. Group strictly by (repo, PR number, head SHA).
    #    Runs with unparsable keys are left untouched.
    # ------------------------------------------------------------------
    groups: dict[tuple[str, str, str], list[dict[str, Any]]] = defaultdict(list)
    unkeyed: list[dict[str, Any]] = []
    for r in all_runs:
        k = _pr_key(r)
        if k:
            groups[k].append(r)
        else:
            unkeyed.append(r)

    if unkeyed:
        print(f"  {len(unkeyed)} run(s) have no parseable (repo, PR, SHA) key — left untouched")

    # ------------------------------------------------------------------
    # 3. Determine which runs to cancel (all but the newest per group).
    # ------------------------------------------------------------------
    to_cancel: list[dict[str, Any]] = []
    kept: list[dict[str, Any]] = []

    header = f"{'repo:pr:sha':<58}  {'kept run_id':<26}  dupes"
    print()
    print(header)
    print("-" * (len(header) + 4))
    for (repo, pr_num, sha), group in sorted(groups.items()):
        # group is sorted newest-first (created_at DESC from the query).
        keep = group[0]
        duplicates = group[1:]
        kept.append(keep)
        to_cancel.extend(duplicates)
        created = keep.get("created_at", "?")
        key_str = f"{repo}:{pr_num}:{sha[:12]}…"
        print(
            f"{key_str:<58}  {str(keep['_id']):<26}  {len(duplicates)}"
            f"  [{created}]"
        )

    print()
    print(f"Keep : {len(kept)}")
    print(f"Cancel: {len(to_cancel)}")

    if not to_cancel:
        print("Nothing to cancel.")
        motor_client.close()
        return

    if not apply:
        print("\nDRY RUN — no changes made.  Re-run with --apply to persist.")
        motor_client.close()
        return

    # ------------------------------------------------------------------
    # 4. Apply cancellations (status guard included in the filter).
    # ------------------------------------------------------------------
    now = datetime.datetime.now(datetime.timezone.utc)
    cancel_ids = [r["_id"] for r in to_cancel]
    cancel_id_strs = [str(i) for i in cancel_ids]

    # 4a. Cancel the duplicate graph runs (status guard prevents double-write).
    result = await runs_col.update_many(
        {"_id": {"$in": cancel_ids}, "status": CANCEL_STATUS},
        {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
    )
    print(f"Cancelled {result.modified_count} run(s) in graph_runs.")

    # 4b. Remove cancelled runs from quota_locks queue entries AND clear them
    #     as the active probe (mirrors QuotaLockStore.clear_active semantics).
    queue_result = await locks_col.update_many(
        {"queue.run_id": {"$in": cancel_id_strs}},
        {"$pull": {"queue": {"run_id": {"$in": cancel_id_strs}}}},
    )
    print(f"Removed queue entries in {queue_result.modified_count} lock document(s).")

    active_result = await locks_col.update_many(
        {"active.run_id": {"$in": cancel_id_strs}},
        {"$set": {"active": None, "updated_at": now}},
    )
    print(f"Cleared active probe in {active_result.modified_count} lock document(s).")

    # 4c. Cancel child runs (sub-agents spawned by these runs).
    child_cursor = runs_col.find(
        {
            "parent_run_id": {"$in": cancel_id_strs},
            "status": {"$nin": ["completed", "cancelled", "failed", "rejected"]},
        },
        {"_id": 1},
    )
    child_docs = await child_cursor.to_list(length=None)
    child_ids = [d["_id"] for d in child_docs]
    if child_ids:
        child_result = await runs_col.update_many(
            {"_id": {"$in": child_ids}},
            {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
        )
        print(f"Cancelled {child_result.modified_count} child run(s).")
    else:
        print("No active child runs found.")

    motor_client.close()


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Cancel duplicate waiting_quota dependabot-fix runs (dry-run by default).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__,
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        default=False,
        help="Persist the cancellations (default: dry-run)",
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
