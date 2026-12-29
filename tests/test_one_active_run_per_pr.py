"""dedupe: pr_head also means one unfinished run per pull request.

An autodev coder pushes to the pull request it works on; the new head used to
start a second run of the same workflow beside the first (seen on
control-center #408: two runs validated and merged the same PR).
"""
from __future__ import annotations

from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock

from app.application.github_events import pr_head_key
from app.core.container import ApplicationContainer
from app.infrastructure.persistence.mongo import MongoGraphRunRepository

OLD = pr_head_key("acme/api", 7, "a" * 40)
NEW = pr_head_key("acme/api", 7, "b" * 40)


def _owner(*, exact=None, active=None):
    repo = MagicMock(spec=MongoGraphRunRepository)
    repo.find_by_pr_head_key = AsyncMock(return_value=exact)
    repo.find_active_for_pr = AsyncMock(return_value=active)
    return SimpleNamespace(run_repository=repo), repo


async def test_a_new_head_waits_while_a_run_on_the_pr_is_unfinished():
    owner, repo = _owner(active=SimpleNamespace(id="r1"))
    assert await ApplicationContainer._has_pr_head_run(owner, "fix", NEW) is True
    repo.find_active_for_pr.assert_awaited_once_with("fix", "acme/api", "7")


async def test_a_new_head_gets_a_run_once_the_pr_has_none_unfinished():
    owner, _ = _owner()
    assert await ApplicationContainer._has_pr_head_run(owner, "fix", NEW) is False


async def test_the_same_head_stays_deduplicated_forever():
    owner, repo = _owner(exact=SimpleNamespace(id="r0"))
    assert await ApplicationContainer._has_pr_head_run(owner, "fix", OLD) is True
    repo.find_active_for_pr.assert_not_awaited()
