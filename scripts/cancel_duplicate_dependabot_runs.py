"""Cancel duplicate dependabot-fix runs that accumulated before the
``dedupe: pr_head`` guard was in place.

For each (repo, PR number) pair, the script keeps the newest ``waiting_quota``
run and cancels the older duplicates.  Runs in ``running``, ``waiting_approval``
or ``waiting_agent`` status are left untouched — those might be doing real work.

Usage (dry-run first):

    python scripts/cancel_duplicate_dependabot_runs.py --dry-run

Apply (requires Mongo access):

    MONGODB_URI="mongodb://localhost:27017" \\
    MONGODB_DB="carrier" \\
    python scripts/cancel_duplicate_dependabot_runs.py

The script reads MONGODB_URI and MONGODB_DB from the environment (or
``app.core.config.Settings`` defaults via CARRIER_* env vars if those are set).
"""
from __future__ import annotations

import argparse
import asyncio
import datetime
import os
import re
import sys
from typing import Any


WORKFLOW_ID = "dependabot-fix"
# Only these statuses are cleaned up; running/approval/agent runs are left alone.
CANCEL_STATUSES = ("waiting_quota",)
CANCELLED_STATUS = "cancelled"


def _extract_pr_key(user_request: str) -> tuple[str, str] | None:
    """Extract (repo, pr_number) from a request like
    'GitHub check run owner/repo#29 (...)'.
    Returns None when the format is unrecognised.
    """
    m = re.search(r"(\S+/\S+?)#(\d+)", user_request)
    if m:
        return m.group(1), m.group(2)
    return None


async def run(dry_run: bool, mongodb_uri: str, mongodb_db: str) -> None:
    from motor.motor_asyncio import AsyncIOMotorClient

    client: Any = AsyncIOMotorClient(mongodb_uri)
    col = client[mongodb_db]["graph_runs"]

    # Find all waiting_quota runs for this workflow.
    cursor = col.find(
        {"graph_id": WORKFLOW_ID, "status": {"$in": list(CANCEL_STATUSES)}},
        {"_id": 1, "user_request": 1, "status": 1, "created_at": 1},
        sort=[("created_at", -1)],
    )
    runs: list[dict[str, Any]] = await cursor.to_list(length=None)
    print(f"Found {len(runs)} {'/'.join(CANCEL_STATUSES)} runs for '{WORKFLOW_ID}'")

    # Group by (repo, pr_number).
    groups: dict[tuple[str, str], list[dict[str, Any]]] = {}
    unkeyed: list[dict[str, Any]] = []
    for run in runs:
        key = _extract_pr_key(run.get("user_request") or "")
        if key:
            groups.setdefault(key, []).append(run)
        else:
            unkeyed.append(run)

    if unkeyed:
        print(f"  {len(unkeyed)} run(s) could not be parsed (left untouched)")

    to_cancel: list[str] = []
    for (repo, pr_num), group in sorted(groups.items()):
        # group is sorted newest-first (created_at DESC from the query).
        duplicates = group[1:]  # keep the first (newest), cancel the rest
        if duplicates:
            print(
                f"  {repo}#{pr_num}: keeping {group[0]['_id']} "
                f"(created {group[0].get('created_at', '?')}), "
                f"cancelling {len(duplicates)} duplicate(s)"
            )
            to_cancel.extend(r["_id"] for r in duplicates)
        else:
            print(f"  {repo}#{pr_num}: only one run, nothing to cancel")

    if not to_cancel:
        print("Nothing to cancel.")
        client.close()
        return

    print(f"\nTotal to cancel: {len(to_cancel)}")
    if dry_run:
        print("DRY RUN — no changes made.  Re-run without --dry-run to apply.")
        client.close()
        return

    now = datetime.datetime.now(datetime.timezone.utc)
    result = await col.update_many(
        {"_id": {"$in": to_cancel}},
        {"$set": {"status": CANCELLED_STATUS, "updated_at": now}},
    )
    print(f"Cancelled {result.modified_count} run(s).")
    client.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true", help="Print what would be cancelled without changing anything")
    args = parser.parse_args()

    uri = os.environ.get("MONGODB_URI", "mongodb://localhost:27017")
    db = os.environ.get("MONGODB_DB", "carrier")

    asyncio.run(run(dry_run=args.dry_run, mongodb_uri=uri, mongodb_db=db))


if __name__ == "__main__":
    main()
