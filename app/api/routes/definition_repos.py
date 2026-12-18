"""Definition repositories (docs/definition-repos.md): super admins only.

The webhook route authenticates itself (HMAC / token per repository) and sits
under ``/webhooks/``, which the auth middleware leaves to it.
"""

from __future__ import annotations

import logging
from typing import Any

from fastapi import APIRouter, BackgroundTasks, Depends, HTTPException, Request

from app.api.dependencies import get_container
from app.application.definition_repos.service import Author, RepoError, parse_input
from app.core.container import ApplicationContainer
from app.infrastructure.auth.authorization import get_current_subject

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/definition-repos", tags=["definition-repos"])
webhook_router = APIRouter(prefix="/webhooks/definition-repos", tags=["definition-repos"])

MAX_WEBHOOK_BODY = 5 * 1024 * 1024


def _service(container: ApplicationContainer) -> Any:
    svc = container.definition_repo_service()
    if svc is None:
        raise HTTPException(status_code=404, detail="Definition repositories are not enabled on this carrier")
    return svc


def _require_super_admin() -> Author:
    """No bound subject means authentication is off (local runs)."""
    subject = get_current_subject()
    if subject is not None and not subject.is_super_admin:
        raise HTTPException(status_code=403, detail="Definition repositories need super admin")
    if subject is None:
        return Author(id=None, name="carrier")
    return Author(id=subject.id, name=subject.name or "carrier user")


def _http(exc: RepoError) -> HTTPException:
    return HTTPException(status_code=exc.status_code, detail=str(exc))


@router.get("")
async def list_repos(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    svc = _service(container)
    return {"repos": [svc.present(r) for r in await svc.list()]}


@router.post("", status_code=201)
async def create_repo(request: Request, background: BackgroundTasks,
                      container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    author = _require_super_admin()
    svc = _service(container)
    try:
        repo, secret = await svc.create(parse_input(await request.json()), author)
    except RepoError as exc:
        raise _http(exc) from None
    except ValueError:
        raise HTTPException(status_code=422, detail="the body must be a JSON object") from None
    if repo.enabled:
        background.add_task(svc.sync, repo.id)
    return {**svc.present(repo), "webhook_secret": secret}


@router.get("/{repo_id}")
async def get_repo(repo_id: str, container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    svc = _service(container)
    try:
        return svc.present(await svc.get(repo_id))
    except RepoError as exc:
        raise _http(exc) from None


@router.put("/{repo_id}")
async def update_repo(repo_id: str, request: Request, background: BackgroundTasks,
                      container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    svc = _service(container)
    try:
        body = await request.json()
        if isinstance(body, dict):
            body = {**body, "id": repo_id}
        repo = await svc.update(repo_id, parse_input(body))
    except RepoError as exc:
        raise _http(exc) from None
    except ValueError:
        raise HTTPException(status_code=422, detail="the body must be a JSON object") from None
    if repo.enabled:
        background.add_task(svc.sync, repo.id)
    return svc.present(repo)


@router.delete("/{repo_id}")
async def delete_repo(repo_id: str, keep_items: bool = False,
                      container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    try:
        changed = await _service(container).delete(repo_id, keep_items=keep_items)
    except RepoError as exc:
        raise _http(exc) from None
    return {"deleted": repo_id, "items": changed}


@router.post("/{repo_id}/sync")
async def sync_repo(repo_id: str, container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    svc = _service(container)
    try:
        await svc.sync(repo_id)
        return svc.present(await svc.get(repo_id))
    except RepoError as exc:
        raise _http(exc) from None


@router.post("/{repo_id}/webhook-secret")
async def rotate_webhook_secret(repo_id: str, container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    svc = _service(container)
    try:
        secret = await svc.rotate_webhook_secret(repo_id)
    except RepoError as exc:
        raise _http(exc) from None
    return {"webhook_url": svc.webhook_path(repo_id), "webhook_secret": secret}


@webhook_router.post("/{repo_id}", status_code=202)
async def repo_webhook(repo_id: str, request: Request, background: BackgroundTasks,
                       container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    """A push notification: authenticated per repository; it only triggers a fetch."""
    svc = _service(container)
    length = request.headers.get("content-length")
    if length and length.isdigit() and int(length) > MAX_WEBHOOK_BODY:
        raise HTTPException(status_code=413, detail="body too large")
    body = await request.body()
    if len(body) > MAX_WEBHOOK_BODY:
        raise HTTPException(status_code=413, detail="body too large")
    try:
        start = await svc.webhook(repo_id, dict(request.headers), body)
    except RepoError as exc:
        # One answer for unknown repositories and bad signatures alike.
        raise HTTPException(status_code=401, detail="invalid webhook signature") from exc
    if start:
        background.add_task(svc.sync, repo_id, force=False)
    return {"accepted": True, "sync": start}
