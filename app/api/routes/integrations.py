"""Integration settings (Sentry, gbrain) and the Sentry webhook receiver.

``GET    /api/v1/integrations/{sentry|gbrain}``  effective settings and their source (super admin; never a secret value)
``PUT    /api/v1/integrations/{sentry|gbrain}``  store a UI override, used instead of the deployment's (super admin)
``DELETE /api/v1/integrations/{sentry|gbrain}``  remove the override: the deployment's settings apply again (super admin)
``GET    /api/v1/integrations/gbrain/brains``    the configured brains the caller can reach, with their status (any user)
``GET|PUT|DELETE /api/v1/integrations/gbrain/teams/{team_id}``  one team's brain, like the global one (super admin)
``POST   /api/v1/sentry/webhook``                Sentry internal integration webhook (HMAC-verified, no user auth)
``GET    /api/v1/integrations/reconcile``       the trigger reconciler: last passes, started runs, given-up items (super admin)
``GET    /api/v1/step-types``                    the workflow step types the caller may use (any user)
``GET    /api/v1/integrations/mcp/access-presets``  MCP servers, their tool ceilings and access-level presets (any user)
``GET    /api/v1/integrations/{integration}/default-workflows``           the integration's default workflows and their state (integration admin)
``POST   /api/v1/integrations/{integration}/default-workflows/recreate``  reset them to the pack, keeping on/off (integration admin)
``POST   /api/v1/integrations/gbrain/wake``      gbrain's signed wake push: poll its outbox now (HMAC-verified, no user auth)
"""
from __future__ import annotations

import json
import logging
from typing import Any, Literal

from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel

from app.api.dependencies import get_container
from app.core.container import ApplicationContainer
from app.infrastructure.auth.authorization import get_current_subject
from app.infrastructure.integration_settings import IntegrationConfigError

logger = logging.getLogger(__name__)

router = APIRouter(tags=["integrations"])

WEBHOOK_PATH = "/sentry/webhook"


class SecretInput(BaseModel):
    value: str | None = None
    secret_ref: str | None = None


class SentrySettingsRequest(BaseModel):
    url: str | None = None
    org: str | None = None
    # Omitted: keep what is stored. {"value": ""} clears it.
    auth_token: SecretInput | None = None
    client_secret: SecretInput | None = None


class RecreateDefaultsRequest(BaseModel):
    # The team brain whose default workflows to recreate; omitted: the global one.
    team_id: str | None = None


class GbrainAuthInput(BaseModel):
    """How carrier authenticates to gbrain: a static key, or OAuth
    client_credentials (carrier as gbrain's executor)."""

    type: Literal["api_key", "client_credentials"] = "api_key"
    token_url: str | None = None
    client_id: str | None = None
    scope: str | None = None
    auth_method: Literal["client_secret_basic", "client_secret_post"] | None = None
    # Omitted: keep the stored one (refused when the token host changed).
    client_secret: SecretInput | None = None


class GbrainSettingsRequest(BaseModel):
    url: str | None = None
    tool_prefix: str | None = None
    write_namespace: str | None = None
    timeout_seconds: float | None = None
    # Omitted: keep what is stored. {"value": ""} clears it.
    api_key: SecretInput | None = None
    # Omitted: keep the stored auth block.
    auth: GbrainAuthInput | None = None
    # Shared secret of gbrain's signed wake push. Omitted: keep; {"value": ""} clears.
    wake_secret: SecretInput | None = None


def _sentry(container: ApplicationContainer):
    sentry = getattr(container, "sentry", None)
    if sentry is None:
        raise HTTPException(status_code=503, detail="Sentry integration unavailable on this carrier")
    return sentry


def _brain(container: ApplicationContainer):
    from app.infrastructure.brain.integration import GbrainIntegration

    brain = getattr(container, "brain", None)
    if not isinstance(brain, GbrainIntegration):
        raise HTTPException(status_code=503, detail="gbrain integration unavailable on this carrier")
    return brain


def _require_super_admin() -> str | None:
    """Credentials of an organisation-wide integration: super admins only.

    No bound subject means authentication is off (local runs), which every
    other admin route also lets through.
    """
    subject = get_current_subject()
    if subject is not None and not subject.is_super_admin:
        raise HTTPException(status_code=403, detail="Integration settings need super admin")
    if subject is None:
        return None
    return subject.email or subject.name or subject.id


def _webhook_url(container: ApplicationContainer) -> str:
    s = container.settings
    return f"{(s.base_url or '').rstrip('/')}{s.api_prefix}{WEBHOOK_PATH}"


@router.get("/integrations/reconcile")
async def get_reconcile_status(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    """Self-healing of event-triggered workflows (docs/github.md#reconcile)."""
    _require_super_admin()
    if getattr(container, "trigger_reconcile_store", None) is None:
        raise HTTPException(status_code=503, detail="The trigger reconciler is unavailable on this carrier")
    return await container.trigger_reconciler().describe(settings=container.settings)


@router.get("/integrations/sentry")
async def get_sentry_settings(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return await _sentry(container).describe(webhook_url=_webhook_url(container))


@router.put("/integrations/sentry")
async def put_sentry_settings(
    body: SentrySettingsRequest, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    actor = _require_super_admin()
    sentry = _sentry(container)
    update = body.model_dump(exclude_none=True)
    try:
        await sentry.save(update, actor=actor)
    except IntegrationConfigError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
    await _seed_sentry_pack(container)
    return await sentry.describe(webhook_url=_webhook_url(container))


async def _seed_sentry_pack(container: ApplicationContainer) -> None:
    """Sentry just became (or stayed) configured: create its default
    workflows, once (disabled). Never fails the settings save."""
    if getattr(container, "integration_pack_markers", None) is None:
        return
    from app.application.integration_workflows import IntegrationPacks, INTEGRATIONS

    try:
        if await INTEGRATIONS["sentry"].configured_scope(container, None) is not None:
            await IntegrationPacks(container).seed("sentry", "global")
    except Exception:  # noqa: BLE001 - seeding is best effort; recreate repairs it
        logger.exception("seeding Sentry default workflows failed")


@router.delete("/integrations/sentry", status_code=204, response_class=Response)
async def delete_sentry_settings(container: ApplicationContainer = Depends(get_container)) -> Response:
    _require_super_admin()
    try:
        await _sentry(container).delete()
    except IntegrationConfigError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
    return Response(status_code=204)


@router.get("/integrations/gbrain")
async def get_gbrain_settings(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return await _brain(container).describe()


@router.put("/integrations/gbrain")
async def put_gbrain_settings(
    body: GbrainSettingsRequest, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    actor = _require_super_admin()
    brain = _brain(container)
    update = body.model_dump(exclude_none=True)
    try:
        await brain.save(update, actor=actor)
    except IntegrationConfigError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
    await _seed_pack(container, brain)
    return await brain.describe()


@router.delete("/integrations/gbrain", status_code=204, response_class=Response)
async def delete_gbrain_settings(container: ApplicationContainer = Depends(get_container)) -> Response:
    _require_super_admin()
    await _brain(container).delete()
    return Response(status_code=204)


@router.get("/integrations/gbrain/brains")
async def list_gbrain_brains(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    """The configured brains the caller can reach, each with its live status.

    A super admin sees the global brain and every team's; anyone else the
    global one and their own team's. A team without a brain of its own uses
    the global one and is not listed. Never a URL or key.
    """
    subject = get_current_subject()
    if subject is None or subject.is_super_admin:
        team_ids = None
    else:
        team_ids = [subject.team_id] if subject.team_id else []
    brains = await _brain(container).brains(team_ids=team_ids)
    return {"brains": brains, "can_configure": subject is None or subject.is_super_admin}


async def _team_brain(container: ApplicationContainer, team_id: str):
    from app.application import teams

    directory = teams.directory_of(container)
    team = await directory.get_team(team_id) if directory is not None else None
    if team is None:
        raise HTTPException(status_code=404, detail=f"Team {team_id} not found")
    return _brain(container).for_team(team.id, team.name)


@router.get("/integrations/gbrain/teams/{team_id}")
async def get_team_gbrain_settings(
    team_id: str, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    _require_super_admin()
    return await (await _team_brain(container, team_id)).describe()


@router.put("/integrations/gbrain/teams/{team_id}")
async def put_team_gbrain_settings(
    team_id: str, body: GbrainSettingsRequest, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    actor = _require_super_admin()
    brain = await _team_brain(container, team_id)
    try:
        await brain.save(body.model_dump(exclude_none=True), actor=actor)
    except IntegrationConfigError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
    await _seed_pack(container, brain)
    return await brain.describe()


@router.delete("/integrations/gbrain/teams/{team_id}", status_code=204, response_class=Response)
async def delete_team_gbrain_settings(
    team_id: str, container: ApplicationContainer = Depends(get_container),
) -> Response:
    _require_super_admin()
    await (await _team_brain(container, team_id)).delete()
    return Response(status_code=204)


async def _seed_pack(container: ApplicationContainer, brain: Any) -> None:
    """The brain just became (or stayed) usable: create gbrain's default
    workflows for it, once (disabled). Never fails the settings save."""
    if getattr(container, "integration_pack_markers", None) is None:
        return
    from app.application.integration_workflows import IntegrationPacks

    try:
        if await brain.safe_config() is not None:
            await IntegrationPacks(container).seed("gbrain", brain.brain_id)
    except Exception:  # noqa: BLE001 - seeding is best effort; recreate repairs it
        logger.exception("seeding gbrain default workflows for %s failed", brain.brain_id)


# ── step types, default workflows, gbrain wake ──────────────────────────────


def _workflow_error(exc: Exception) -> HTTPException:
    return HTTPException(status_code=getattr(exc, "status_code", 422), detail=getattr(exc, "detail", str(exc)))


def _require_integration_admin(integration: str) -> None:
    from app.application.visibility import can_manage_integration

    if not can_manage_integration(integration):
        raise HTTPException(
            status_code=403,
            detail=f"Default workflows of the {integration} integration need a user who may modify it (super admin)",
        )


@router.get("/step-types")
async def list_step_types(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    """The step types the caller may put in a workflow.

    Built-in types always; an integration's (``integration`` set, e.g. the
    gbrain nodes) only while it is active for the caller's team and the
    caller may modify that integration.
    """
    from app.application.integration_workflows import step_catalogue

    return {"step_types": await step_catalogue(container)}


@router.get("/integrations/mcp/access-presets")
async def list_mcp_access_presets() -> dict[str, Any]:
    """The access levels an agent's MCP servers can be narrowed to.

    Per MCP integration: auth, the operator's ``allowed_tools`` ceiling and
    the presets (GitHub App servers: full, read_write, read_only, issues);
    plus the GitHub App permission names a custom level may use. No secrets.
    """
    from app.application.mcp_access_catalogue import access_catalogue
    from app.core.config import get_settings

    return await access_catalogue(get_settings())


@router.get("/integrations/{integration}/default-workflows")
async def list_default_workflows(
    integration: str, team_id: str | None = None, container: ApplicationContainer = Depends(get_container),
) -> list[dict[str, Any]]:
    """The integration's default workflows for the global brain (or *team_id*'s):
    ``[{default_key, workflow_id, state: default|modified|missing, enabled, name, ...}]``."""
    from app.application.integration_workflows import IntegrationPacks, IntegrationWorkflowError

    _require_integration_admin(integration)
    try:
        return await IntegrationPacks(container).default_workflows(integration, team_id)
    except IntegrationWorkflowError as exc:
        raise _workflow_error(exc) from exc


@router.post("/integrations/{integration}/default-workflows/recreate")
async def recreate_default_workflows(
    integration: str,
    body: RecreateDefaultsRequest | None = None,
    container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    """Reset every default workflow to the pack and create missing ones.
    Each keeps its on/off state; copies (duplicates) are never touched."""
    from app.application.integration_workflows import IntegrationPacks, IntegrationWorkflowError

    _require_integration_admin(integration)
    try:
        return await IntegrationPacks(container).recreate(integration, (body or RecreateDefaultsRequest()).team_id)
    except IntegrationWorkflowError as exc:
        raise _workflow_error(exc) from exc


@router.post("/integrations/gbrain/wake", status_code=202)
async def receive_gbrain_wake(
    request: Request, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    """gbrain's wake push: makes the brain's ``gbrain_events`` triggers due now.

    No user token: authenticated by ``X-Gbrain-Signature`` (hex HMAC-SHA256
    over ``ts.nonce.body`` with the brain's wake secret), a timestamp within
    300 s and a single-use nonce. It carries no work.
    """
    from app.application.gbrain_events import WakeHeaders, WakeRejected, accept_wake

    body = await request.body()
    try:
        result = await accept_wake(
            integration=_brain(container),
            wake=container.wake_gbrain_triggers,
            nonce_store=getattr(container, "gbrain_wake_nonces", None),
            headers=WakeHeaders(
                timestamp=request.headers.get("X-Gbrain-Timestamp"),
                nonce=request.headers.get("X-Gbrain-Nonce"),
                signature=request.headers.get("X-Gbrain-Signature"),
            ),
            body=body,
        )
    except WakeRejected as exc:
        logger.warning("gbrain wake refused: %s", exc.detail)
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc
    return result


@router.post(WEBHOOK_PATH, status_code=202)
async def receive_sentry_webhook(
    request: Request, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    """Sentry internal integration webhook.

    Authenticated by ``Sentry-Hook-Signature`` (HMAC-SHA256 of the raw body
    with the integration's client secret). Answers quickly: runs execute in
    the background. Deliveries that are not about an issue are acknowledged
    and ignored.
    """
    sentry = _sentry(container)
    body = await request.body()
    if not await sentry.verify_signature(body, request.headers.get("Sentry-Hook-Signature")):
        logger.warning("Sentry webhook: invalid or missing signature")
        raise HTTPException(status_code=401, detail="Invalid or missing Sentry-Hook-Signature")
    try:
        payload = json.loads(body)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail="body is not JSON") from exc
    resource = (request.headers.get("Sentry-Hook-Resource") or "").strip()
    if resource == "installation":
        return {"runs": 0, "duplicates": 0, "unmatched": 0}
    counts = await container.dispatch_sentry_webhook(
        resource, payload, request_id=(request.headers.get("Request-ID") or "").strip() or None,
    )
    return counts
