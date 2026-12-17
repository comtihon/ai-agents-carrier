"""Cron schedules must be able to name their own timezone.

A schedule like "every working day at 09:00 Berlin" has no fixed-UTC
equivalent: 09:00 Berlin is 07:00 UTC in summer and 08:00 UTC in winter, so a
hardcoded UTC hour is wrong for half the year. These tests pin the two things
that matter: the named zone decides the fire times, and a bad zone name
degrades to UTC instead of dropping the trigger on the floor.
"""
from __future__ import annotations

from datetime import datetime, timezone
from zoneinfo import ZoneInfo

from app.application.schedules import cron_step_schedule, next_fire_after, workflow_schedule_specs

BERLIN = ZoneInfo("Europe/Berlin")


def _spec(tz: str | None):
    step = {"id": "trigger", "type": "cron", "schedule": "0 9 * * 1-5"}
    if tz is not None:
        step["timezone"] = tz
    spec = cron_step_schedule("wf", step)
    assert spec is not None
    return spec


def test_named_timezone_is_used() -> None:
    spec = _spec("Europe/Berlin")
    assert spec.timezone == "Europe/Berlin"
    nxt = next_fire_after(spec, datetime(2026, 7, 1, 0, 0, tzinfo=timezone.utc))
    assert nxt is not None and nxt.astimezone(BERLIN).hour == 9


def test_timezone_defaults_to_utc() -> None:
    spec = _spec(None)
    assert spec.timezone == "UTC"
    nxt = next_fire_after(spec, datetime(2026, 7, 1, 0, 0, tzinfo=timezone.utc))
    assert nxt == datetime(2026, 7, 1, 9, 0, tzinfo=timezone.utc)


def test_unknown_timezone_falls_back_to_utc() -> None:
    """A typo in the zone must not silently cost you the whole schedule."""
    spec = _spec("Europe/Berlim")
    nxt = next_fire_after(spec, datetime(2026, 7, 1, 0, 0, tzinfo=timezone.utc))
    assert nxt == datetime(2026, 7, 1, 9, 0, tzinfo=timezone.utc)


def test_berlin_schedule_survives_dst() -> None:
    """The point of naming a zone: 09:00 local stays 09:00 across the switch."""
    spec = _spec("Europe/Berlin")
    summer = next_fire_after(spec, datetime(2026, 7, 1, 0, 0, tzinfo=BERLIN))
    winter = next_fire_after(spec, datetime(2026, 12, 1, 0, 0, tzinfo=BERLIN))
    assert summer is not None and winter is not None
    assert summer.astimezone(BERLIN).hour == 9
    assert winter.astimezone(BERLIN).hour == 9
    # ...precisely because the UTC hour is not.
    assert summer.hour != winter.hour


def test_workflow_cron_step_carries_its_timezone() -> None:
    """A workflow's cron step becomes a schedule in the step's zone."""
    specs = workflow_schedule_specs(
        "csm",
        [{"id": "trigger", "type": "cron", "schedule": "0 9 * * 1-5", "timezone": "Europe/Berlin"}],
        enabled=True,
    )
    assert len(specs) == 1
    assert specs[0].id == "cron:csm:trigger"
    assert specs[0].timezone == "Europe/Berlin"
    assert specs[0].cron == "0 9 * * 1-5"
