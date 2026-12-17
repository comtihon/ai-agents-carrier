"""ScheduleService on the in-memory backend: claiming, misfires, sync with workflows."""
from __future__ import annotations

import asyncio
from datetime import datetime, timezone

import pytest

from app.application.schedules import (
    ScheduleFire,
    ScheduleService,
    ScheduleSkip,
    ScheduleSpec,
    register_step_schedule,
)
from app.infrastructure.persistence.schedule_backend import InMemoryScheduleBackend


def _t(h: int, m: int = 0, s: int = 0, d: int = 1) -> datetime:
    return datetime(2026, 1, d, h, m, s, tzinfo=timezone.utc)


def _service(backend: InMemoryScheduleBackend | None = None, owner: str = "r1"):
    fires: list[ScheduleFire] = []

    async def handler(fire: ScheduleFire) -> str:
        fires.append(fire)
        return "ok"

    svc = ScheduleService(backend or InMemoryScheduleBackend(), owner_id=owner)
    svc.register_handler("h", handler)
    return svc, fires


def _hourly(**kw) -> ScheduleSpec:
    return ScheduleSpec(id="cron:wf:t", kind="cron", handler="h", cron="0 * * * *", workflow_id="wf", step_id="t", **kw)


async def test_fires_once_per_due_time_and_moves_on():
    svc, fires = _service()
    await svc.ensure(_hourly(), now=_t(8, 30))
    assert await svc.tick(_t(8, 59), wait=True) == []
    await svc.tick(_t(9, 0, 2), wait=True)
    await svc.tick(_t(9, 0, 7), wait=True)
    assert [f.fire_at for f in fires] == [_t(9)]
    assert fires[0].fire_key == "cron:wf:t:2026-01-01T09:00:00+00:00"
    stored = await svc.backend.get("cron:wf:t")
    assert stored.next_fire_at == _t(10) and stored.last_result == "ok" and stored.inflight is None


async def test_two_replicas_one_fire():
    backend = InMemoryScheduleBackend()
    a, fires_a = _service(backend, "a")
    b, fires_b = _service(backend, "b")
    await a.ensure(_hourly(), now=_t(8, 30))
    await asyncio.gather(a.tick(_t(9, 0, 1), wait=True), b.tick(_t(9, 0, 1), wait=True))
    assert len(fires_a) + len(fires_b) == 1


async def test_missed_fires_collapse_and_late_fire_is_skipped_by_default():
    svc, fires = _service()
    await svc.ensure(_hourly(misfire_grace_s=300), now=_t(8, 30))
    # Down from 08:30 to 12:20: 09..12 missed, latest (12:00) is 20 min late.
    await svc.tick(_t(12, 20), wait=True)
    assert fires == []
    stored = await svc.backend.get("cron:wf:t")
    assert stored.next_fire_at == _t(13) and stored.last_result == "skipped: misfire"


async def test_catch_up_once_runs_the_latest_missed_fire_once():
    svc, fires = _service()
    await svc.ensure(_hourly(misfire="catch_up_once", misfire_grace_s=300), now=_t(8, 30))
    await svc.tick(_t(12, 20), wait=True)
    await svc.tick(_t(12, 21), wait=True)
    assert [f.fire_at for f in fires] == [_t(12)]
    assert (await svc.backend.get("cron:wf:t")).next_fire_at == _t(13)


async def test_late_but_within_grace_fires():
    svc, fires = _service()
    await svc.ensure(_hourly(misfire_grace_s=300), now=_t(8, 30))
    await svc.tick(_t(9, 4), wait=True)
    assert [f.fire_at for f in fires] == [_t(9)]


async def test_retimed_schedule_is_rescheduled_and_unknown_handlers_are_left_alone():
    svc, _ = _service()
    await svc.ensure(_hourly(), now=_t(8, 30))
    await svc.ensure(_hourly().model_copy(update={"cron": "30 * * * *"}), now=_t(8, 40))
    assert (await svc.backend.get("cron:wf:t")).next_fire_at == _t(9, 30)
    other = ScheduleSpec(id="x", kind="interval", handler="not-mine", interval_s=60)
    await svc.ensure(other, now=_t(8, 40))
    assert [f.schedule_id for f in await svc.tick(_t(9, 30, 5), wait=True)] == ["cron:wf:t"]


async def test_handler_skip_and_error_are_recorded():
    backend = InMemoryScheduleBackend()
    svc = ScheduleService(backend, owner_id="r1")

    async def skip(fire: ScheduleFire) -> None:
        raise ScheduleSkip("busy")

    async def boom(fire: ScheduleFire) -> None:
        raise RuntimeError("kaputt")

    svc.register_handler("skip", skip)
    svc.register_handler("boom", boom)
    await svc.ensure(ScheduleSpec(id="s", kind="interval", handler="skip", interval_s=60), now=_t(9))
    await svc.ensure(ScheduleSpec(id="b", kind="interval", handler="boom", interval_s=60), now=_t(9))
    await svc.tick(_t(9, 5), wait=True)
    assert (await backend.get("s")).last_result == "skipped: busy"
    failed = await backend.get("b")
    assert failed.last_result == "error" and "kaputt" in failed.last_error


async def test_handler_state_persists_between_fires():
    backend = InMemoryScheduleBackend()
    svc = ScheduleService(backend, owner_id="r1")
    seen: list[dict] = []

    async def poll(fire: ScheduleFire) -> None:
        seen.append(dict(fire.state))
        assert await fire.save_state({"cursor": len(seen)})

    svc.register_handler("poll", poll)
    await svc.ensure(ScheduleSpec(id="p", kind="interval", handler="poll", interval_s=60), now=_t(9))
    await svc.tick(_t(9, 1, 1), wait=True)
    await svc.tick(_t(9, 2, 2), wait=True)
    assert seen == [{}, {"cursor": 1}]


async def test_sync_workflow_follows_save_enable_disable_delete():
    svc, fires = _service()
    steps = [{"id": "t", "type": "cron", "schedule": "0 * * * *"}, {"id": "x", "type": "llm"}]
    await svc.sync_workflow("wf", steps, enabled=True)
    [only] = await svc.backend.list(workflow_id="wf")
    assert only.id == "cron:wf:t" and only.enabled and only.handler == "workflow.cron"
    await svc.sync_workflow("wf", steps, enabled=False)
    assert not (await svc.backend.get("cron:wf:t")).enabled
    await svc.sync_workflow("wf", [{"id": "x", "type": "llm"}], enabled=True)
    assert await svc.backend.list(workflow_id="wf") == []
    await svc.sync_workflow("wf", steps, enabled=True)
    await svc.sync_workflow("wf", None)
    assert await svc.backend.list(workflow_id="wf") == []


async def test_registered_step_type_gets_a_schedule():
    register_step_schedule(
        "test_poller",
        lambda wf, step: ScheduleSpec(
            id=f"test_poller:{wf}:{step['id']}", kind="interval", handler="test_poller",
            interval_s=float(step.get("poll_interval_s", 60)), workflow_id=wf, step_id=step["id"],
        ),
    )
    svc, _ = _service()
    await svc.sync_workflow("wf", [{"id": "events", "type": "test_poller", "poll_interval_s": 30}], enabled=True)
    stored = await svc.backend.get("test_poller:wf:events")
    assert stored is not None and stored.interval_s == 30 and stored.source == "workflow"
    await svc.prune_workflows(set())
    assert await svc.backend.get("test_poller:wf:events") is None


@pytest.mark.parametrize("bad", ["", None])
async def test_cron_step_without_schedule_has_none(bad):
    svc, _ = _service()
    await svc.sync_workflow("wf", [{"id": "t", "type": "cron", "schedule": bad}], enabled=True)
    assert await svc.backend.list() == []


async def test_cron_fire_is_skipped_while_max_pending_runs_are_incomplete():
    from unittest.mock import AsyncMock

    from app.core.container import ApplicationContainer
    from app.infrastructure.persistence.mongo import MongoGraphRunRepository

    container = object.__new__(ApplicationContainer)
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.count_incomplete_by_trigger_prefix.return_value = 1
    object.__setattr__(container, "run_repository", repo)
    fire = ScheduleFire(
        schedule_id="cron:wf:t", fire_at=_t(9), attempt=1, workflow_id="wf", step_id="t",
        payload={}, max_pending=1,
    )
    with pytest.raises(ScheduleSkip, match="max_pending=1"):
        await container._fire_cron(fire)
    repo.count_incomplete_by_trigger_prefix.assert_awaited_once_with("wf", "cron:wf:t:")
    repo.create.assert_not_awaited()
