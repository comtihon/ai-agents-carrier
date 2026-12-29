"""REST view of runtime quota locks (app/api/routes/quota_locks.py)."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone

import pytest
from httpx import ASGITransport, AsyncClient

from app.application.quota_queue import QuotaQueue
from app.infrastructure.persistence.quota_lock_backend import InMemoryQuotaLockStore
from tests.test_agents_api import InMemoryAgentBackend, _build_container
from tests.test_runners import _with_test_subject


@pytest.fixture
async def api():
    resumed: list[str] = []

    async def resume(run_id: str) -> bool:
        resumed.append(run_id)
        return True

    container = _build_container(InMemoryAgentBackend())
    container.quota_queue = QuotaQueue(InMemoryQuotaLockStore(), resume=resume)
    from app.api.app import create_app
    app = create_app()
    app.state.container = container
    transport = ASGITransport(app=_with_test_subject(app))
    async with AsyncClient(transport=transport, base_url="http://t/api/v1", headers={"x-test-user": "alice"}) as c:
        yield c, container, resumed


async def test_list_and_resume_after_credits_were_added(api):
    c, container, resumed = api
    until = datetime.now(timezone.utc) + timedelta(hours=1)
    await container.quota_queue.store.lock("llm:anthropic", locked_until=until, kind="credits_exhausted",
                                           message="credit balance is too low", resets_at=None,
                                           run_id="r1", step_id="plan")
    r = await c.get("/quota-locks")
    assert r.status_code == 200, r.text
    [lock] = r.json()["locks"]
    assert lock["key"] == "llm:anthropic" and lock["kind"] == "credits_exhausted"
    assert [e["run_id"] for e in lock["queue"]] == ["r1"]

    r = await c.post("/quota-locks/resume", json={"key": "llm:anthropic"})
    assert r.status_code == 200, r.text
    # Credits added: the quota is back for sure, the whole queue goes.
    assert resumed == ["r1"] and r.json()["lock"] is None
    assert (await c.post("/quota-locks/resume", json={"key": "agent:nobody"})).status_code == 404


async def test_no_queue_is_503(api):
    c, container, _ = api
    container.quota_queue = None
    assert (await c.get("/quota-locks")).status_code == 503
