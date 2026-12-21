"""Cancel duplicate waiting_quota runs for the dependabot-fix workflow.

Runs accumulated before the ``dedupe: pr_head`` guard was deployed.  For each
*(repo, PR number, head SHA)* triplet there should be at most one run.  This
script keeps the newest one and cancels the older duplicates.

Default is **dry-run**.  Pass ``--apply`` to persist the changes.

Usage::

    # preview (safe, default)
    python scripts/cancel_duplicate_dependabot_runs.py

    # apply changes
    python scripts/cancel_duplicate_dependabot_runs.py --apply

Settings are read from the application's ``Settings`` class (env vars with the
``CARRIER_*`` prefix, or a ``.env`` file).  The relevant variables are
``MONGODB_URI``/``CARRIER_MONGODB_URI`` and ``MONGODB_DATABASE``/``CARRIER_MONGODB_DATABASE``.
"""
from __future__ import annotations

import argparse
import asyncio
import datetime
import sys
from collections import defaultdict
from typing import Any


WORKFLOW_ID = "dependabot-fix"
CANCEL_STATUS = "waiting_quota"
CANCELLED_STATUS = "cancelled"


async def run(*, apply: bool) -> None:
    # Resolve connection settings via the application's Settings class so we
    # always use the same URI (resolved_mongodb_uri handles SRV etc.) and
    # database name as the app itself.
    from app.core.config import Settings

    settings = Settings()
    uri = settings.resolved_mongodb_uri()
    db_name = settings.mongodb_database

    from motor.motor_asyncio import AsyncIOMotorClient

    client: Any = AsyncIOMotorClient(uri)
    db = client[db_name]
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
    # 2. Group by (repo, PR number, head SHA) using pr_head_dedup_key when
    #    present; fall back to parsing the user_request string.
    # ------------------------------------------------------------------
    import re

    def _pr_key(r: dict[str, Any]) -> str | None:
        pk = (r.get("pr_head_dedup_key") or "").strip()
        if pk:
            return pk
        # Legacy: parse "owner/repo#<n> (sha...)" from user_request text.
        req = r.get("user_request") or ""
        m = re.search(r"(\S+/\S+?)#(\d+).*?([0-9a-f]{40})", req, re.DOTALL)
        if m:
            return f"{m.group(1)}:{m.group(2)}:{m.group(3)}"
        # Only repo+PR (no SHA): group at PR granularity.
        m2 = re.search(r"(\S+/\S+?)#(\d+)", req)
        if m2:
            return f"{m2.group(1)}:{m2.group(2)}:unknown"
        return None

    groups: dict[str, list[dict[str, Any]]] = defaultdict(list)
    unkeyed: list[dict[str, Any]] = []
    for r in all_runs:
        k = _pr_key(r)
        if k:
            groups[k].append(r)
        else:
            unkeyed.append(r)

    if unkeyed:
        print(f"  {len(unkeyed)} run(s) have no parseable key — left untouched")

    # ------------------------------------------------------------------
    # 3. Determine which runs to cancel (all but the newest per group).
    # ------------------------------------------------------------------
    to_cancel: list[dict[str, Any]] = []  # full run docs for the cancelled
    kept: list[dict[str, Any]] = []

    header = f"{'Key (repo:pr:sha)':<52}  {'kept':<26}  {'cancel count'}"
    print()
    print(header)
    print("-" * len(header))
    for key, group in sorted(groups.items()):
        # group is already sorted newest-first (created_at DESC).
        keep = group[0]
        duplicates = group[1:]
        kept.append(keep)
        to_cancel.extend(duplicates)
        created = keep.get("created_at", "?")
        print(
            f"{key:<52}  {str(keep['_id']):<26}  {len(duplicates)}"
            f"{'  [created ' + str(created) + ']' if created != '?' else ''}"
        )

    print()
    print(f"Keep : {len(kept)}")
    print(f"Cancel: {len(to_cancel)}")

    if not to_cancel:
        print("Nothing to cancel.")
        client.close()
        return

    if not apply:
        print("\nDRY RUN — no changes made.  Re-run with --apply to persist.")
        client.close()
        return

    # ------------------------------------------------------------------
    # 4. Apply cancellations (status guard included in the filter).
    # ------------------------------------------------------------------
    now = datetime.datetime.now(datetime.timezone.utc)
    cancel_ids = [r["_id"] for r in to_cancel]

    # 4a. Cancel the duplicate graph runs (status guard prevents double-write).
    result = await runs_col.update_many(
        {"_id": {"$in": cancel_ids}, "status": CANCEL_STATUS},
        {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
    )
    print(f"Cancelled {result.modified_count} run(s) in graph_runs.")

    # 4b. Remove cancelled runs from the quota_locks queue.
    lock_result = await locks_col.update_many(
        {},
        {"$pull": {"queue": {"run_id": {"$in": [str(i) for i in cancel_ids]}}}},
    )
    print(f"Removed entries from quota_locks in {lock_result.modified_count} lock document(s).")

    # 4c. Cancel child runs (sub-agents spawned by these runs).
    child_cancel: dict[str, Any] = {}
    if cancel_ids:
        child_cursor = runs_col.find(
            {"parent_run_id": {"$in": [str(i) for i in cancel_ids]}, "status": {"$nin": ["completed", "cancelled", "failed", "rejected"]}},
            {"_id": 1},
        )
        child_docs = await child_cursor.to_list(length=None)
        child_ids = [d["_id"] for d in child_docs]
        if child_ids:
            child_cancel = await runs_col.update_many(
                {"_id": {"$in": child_ids}},
                {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
            )
            print(f"Cancelled {child_cancel.modified_count} child run(s).")
        else:
            print("No active child runs found.")

    client.close()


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
