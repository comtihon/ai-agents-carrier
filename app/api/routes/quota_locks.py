"""Runtimes out of quota and the runs waiting for them (app.application.quota_queue).

``GET  /api/v1/quota-locks``         every locked runtime: until when, why, the active run and the queue (read)
``POST /api/v1/quota-locks/resume``  the runtime has quota again (credits added): resume its queue now (write)
"""
from __future__ import annotations

from typing import Any

from fastapi import APIRouter, Depends, HTTPException
from pydantic import BaseModel

from app.api.dependencies import get_container
from app.core.container import ApplicationContainer

router = APIRouter(prefix="/quota-locks", tags=["quota"])


class ResumeBody(BaseModel):
    # agent:<id>, runner:<id>:<agent>, pool:<id> or llm:<provider>
    key: str


def _queue(container: ApplicationContainer) -> Any:
    if container.quota_queue is None:
        raise HTTPException(status_code=503, detail="Quota queue not running")
    return container.quota_queue


@router.get("")
async def list_quota_locks(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    locks = await _queue(container).store.list()
    return {"locks": [lock.model_dump(mode="json") for lock in locks]}


@router.post("/resume")
async def resume_quota_lock(body: ResumeBody, container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    if not await _queue(container).resume_now(body.key):
        raise HTTPException(status_code=404, detail=f"No quota lock for runtime '{body.key}'")
    lock = await _queue(container).store.get(body.key)
    return {"key": body.key, "lock": lock.model_dump(mode="json") if lock is not None else None}
