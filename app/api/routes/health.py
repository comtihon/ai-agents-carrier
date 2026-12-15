from __future__ import annotations

import logging

from fastapi import APIRouter, Depends, Request

from app.api.dependencies import get_container
from app.core.container import ApplicationContainer

logger = logging.getLogger(__name__)

router = APIRouter(tags=["health"])


@router.get("/health")
async def healthcheck() -> dict[str, str]:
    return {"status": "ok"}


@router.get("/ready")
async def readiness(container: ApplicationContainer = Depends(get_container)) -> dict[str, str]:
    graphs_loaded = bool(container.yaml_graph_registry.list_ids())
    return {"status": "ready" if graphs_loaded else "not_ready"}


@router.get("/health/brain")
async def brain_health(request: Request) -> dict[str, str | None]:
    """State of the shared company memory (gbrain) integration.

    ``{"status": "not_configured" | "unavailable" | "ok", "detail": str | null}``.
    Always 200 and never raises: it reports on an optional dependency, so it
    must not take the liveness of this backend with it. The detail never
    carries the gbrain URL or key.
    """
    from app.infrastructure.brain.integration import GbrainIntegration

    container = getattr(request.app.state, "container", None)
    integ = getattr(container, "brain", None)
    if isinstance(integ, GbrainIntegration):
        # The effective configuration: a UI override, else GBRAIN_*.
        result = await integ.status()
        return {"status": result.get("status", "unavailable"), "detail": result.get("detail")}
    client = getattr(container, "brain_client", None)
    if client is None:
        return {"status": "not_configured", "detail": None}
    try:
        return (await client.status()).as_dict()
    except Exception as exc:  # noqa: BLE001 — status() should not raise; be sure
        logger.warning("brain health check failed: %s", type(exc).__name__)
        return {"status": "unavailable", "detail": type(exc).__name__}


@router.get("/health/sentry")
async def sentry_health(request: Request) -> dict[str, str | None]:
    """State of the Sentry integration, for probes and the UI's Sentry icon.

    ``{"status": "not_configured" | "unavailable" | "ok", "detail": str | null}``.
    Always 200, never raises, never reveals the URL, organization or token.
    ``ok`` means the token can read the organization.
    """
    container = getattr(request.app.state, "container", None)
    sentry = getattr(container, "sentry", None)
    if sentry is None:
        return {"status": "not_configured", "detail": None}
    try:
        result = await sentry.status()
        return {"status": result.get("status", "unavailable"), "detail": result.get("detail")}
    except Exception as exc:  # noqa: BLE001
        logger.warning("sentry health check failed: %s", type(exc).__name__)
        return {"status": "unavailable", "detail": type(exc).__name__}
