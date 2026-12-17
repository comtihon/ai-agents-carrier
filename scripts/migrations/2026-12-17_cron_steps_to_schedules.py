#!/usr/bin/env python3
"""Migration: create the distributed schedule of every workflow's cron steps.

Cron triggers used to be in-process APScheduler jobs, rebuilt by every
carrier process at startup. They are now documents in the ``schedules``
collection, claimed per fire by one replica (app.application.schedules).

Carrier creates these documents itself when it starts (and whenever a
workflow is saved), so running this script is optional. It is for creating
them ahead of a rollout, or checking what a rollout will create:

- Dry-run by default (lists the schedules it would write); ``--apply`` writes.
- Idempotent: the same code path as carrier's startup sync. An existing
  schedule keeps its next fire time unless its cron expression or timezone
  changed; a disabled workflow's schedule is stored switched off.
- ``--prune`` also removes schedules of workflows that no longer exist.
- Run it where the backend's configuration is (it reads ``Settings``), e.g.
  inside the backend pod: ``kubectl exec -i <pod> -- python - --apply < this-file``.
"""
from __future__ import annotations

import argparse
import asyncio


async def main(apply: bool, prune: bool) -> int:
    from app.application.schedules import ScheduleService, workflow_schedule_specs
    from app.core.config import get_settings
    from app.core.container import _build_workflow_backend
    from app.infrastructure.persistence.schedule_backend import MongoScheduleBackend

    settings = get_settings()
    workflows = await _build_workflow_backend(settings).list()
    backend = MongoScheduleBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    service = ScheduleService(backend, owner_id="migration")
    try:
        for wf in workflows:
            steps = list(wf.steps)
            specs = workflow_schedule_specs(wf.id, steps, bool(getattr(wf, "enabled", True)))
            for spec in specs:
                existing = await backend.get(spec.id)
                state = "exists" if existing is not None else "new"
                print(f"{spec.id}: {spec.cron} tz={spec.timezone} enabled={spec.enabled} ({state})")
            if apply:
                await backend.ensure_indexes()
                await service.sync_workflow(wf.id, steps, bool(getattr(wf, "enabled", True)))
        if prune:
            keep = {wf.id for wf in workflows}
            if apply:
                await service.prune_workflows(keep)
            else:
                for schedule in await backend.list(source="workflow"):
                    if schedule.workflow_id not in keep:
                        print(f"{schedule.id}: would be removed (workflow gone)")
    finally:
        await backend.close()
    if not apply:
        print("dry run: nothing written (use --apply)")
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--apply", action="store_true", help="write the schedules (default: dry run)")
    parser.add_argument("--prune", action="store_true", help="also remove schedules of deleted workflows")
    args = parser.parse_args()
    raise SystemExit(asyncio.run(main(args.apply, args.prune)))
