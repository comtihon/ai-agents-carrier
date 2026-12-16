"""The GitHub integration: settings, installations, routing policy, events.

``GET|PUT|DELETE /api/v1/integrations/github``     App settings, like Sentry's (super admin; never a secret value)
``POST   /api/v1/integrations/github/test``         connection test: GET /app with the App JWT, then its installations
``POST   /api/v1/integrations/github/manifest``     "Create GitHub App": the App manifest and GitHub's page to POST it to (super admin)
``GET    /api/v1/integrations/github/manifest/callback``  GitHub's redirect after creating the App (no user auth: the state authenticates)
``GET    /api/v1/integrations/github/install-url``  GitHub's install page with a signed single-use state (super admin)
``GET    /api/v1/integrations/github/setup``        GitHub's redirect after installing (no user auth: the state authenticates)
``GET    /api/v1/integrations/github/installations``                    connected installations (super admin)
``POST   /api/v1/integrations/github/installations/{id}/refresh``       re-read one from GitHub (super admin)
``DELETE /api/v1/integrations/github/installations/{id}``               stop acting on one (super admin)
``GET|PUT /api/v1/integrations/github/policy``      routing rules and auto-merge guards (super admin)
``POST   /api/v1/integrations/github/events``       the App's webhook (X-Hub-Signature-256, no user auth)
"""
from __future__ import annotations

import json
import logging
from typing import Any
from fastapi import APIRouter, Depends, HTTPException, Request, Response
from fastapi.responses import RedirectResponse
from pydantic import BaseModel

from app.api.dependencies import get_container
from app.api.routes.integrations import SecretInput, _require_super_admin
from app.core.container import ApplicationContainer
from app.infrastructure.github.client import GitHubApiError
from app.infrastructure.integration_settings import IntegrationConfigError

logger = logging.getLogger(__name__)

router = APIRouter(tags=["integrations"])

BASE_PATH = "/integrations/github"
EVENTS_PATH = f"{BASE_PATH}/events"
SETUP_PATH = f"{BASE_PATH}/setup"
SETUP_HASH = "github-setup"
MANIFEST_PATH = f"{BASE_PATH}/manifest"
MANIFEST_CALLBACK_PATH = f"{MANIFEST_PATH}/callback"
MANIFEST_HASH = "github-app"


class GitHubSettingsRequest(BaseModel):
    app_id: str | None = None
    app_slug: str | None = None
    client_id: str | None = None
    api_url: str | None = None
    web_url: str | None = None
    kms_key_version: str | None = None
    # Omitted: keep what is stored. {"value": ""} clears it.
    private_key: SecretInput | None = None
    webhook_secret: SecretInput | None = None
    client_secret: SecretInput | None = None


class GitHubManifestRequest(BaseModel):
    # Organization login to create the App in; blank: the admin's personal account.
    org: str | None = None
    # Blank: "carrier (<host>)".
    name: str | None = None
    # True: any account may install the App; False: only its owner.
    public: bool = False
    # Required to create a new App while one is configured already.
    replace: bool = False
    # GitHub Enterprise Server hosts; blank: the deployment's, else github.com.
    web_url: str | None = None
    api_url: str | None = None


def _github(container: ApplicationContainer):
    github = getattr(container, "github", None)
    if github is None:
        raise HTTPException(status_code=503, detail="GitHub integration unavailable on this carrier")
    return github


def _url(container: ApplicationContainer, path: str) -> str:
    s = container.settings
    return f"{(s.base_url or '').rstrip('/')}{s.api_prefix}{path}"


async def _describe(container: ApplicationContainer) -> dict[str, Any]:
    return await _github(container).describe(
        webhook_url=_url(container, EVENTS_PATH), setup_url=_url(container, SETUP_PATH),
    )


def _config_error(exc: IntegrationConfigError) -> HTTPException:
    return HTTPException(status_code=exc.status_code, detail=str(exc))


@router.get(BASE_PATH)
async def get_github_settings(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return await _describe(container)


@router.put(BASE_PATH)
async def put_github_settings(
    body: GitHubSettingsRequest, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    actor = _require_super_admin()
    try:
        await _github(container).save(body.model_dump(exclude_none=True), actor=actor)
    except IntegrationConfigError as exc:
        raise _config_error(exc) from exc
    return await _describe(container)


@router.delete(BASE_PATH, status_code=204, response_class=Response)
async def delete_github_settings(container: ApplicationContainer = Depends(get_container)) -> Response:
    _require_super_admin()
    await _github(container).delete()
    return Response(status_code=204)


@router.post(f"{BASE_PATH}/test")
async def test_github_connection(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return await _github(container).test_connection()


@router.get(f"{BASE_PATH}/install-url")
async def github_install_url(container: ApplicationContainer = Depends(get_container)) -> dict[str, str]:
    actor = _require_super_admin()
    try:
        return {"url": await _github(container).install_url(actor=actor)}
    except IntegrationConfigError as exc:
        raise _config_error(exc) from exc
    except GitHubApiError as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from exc


def _ui_redirect(container: ApplicationContainer, status: str, hash_prefix: str = SETUP_HASH) -> RedirectResponse:
    """Back to the UI at ``#github-setup-<status>`` (or ``#github-app-<status>``):
    a plain fragment, which the UI keeps across a login round trip (no query,
    no details: the UI reloads the settings, the refusal reason is in
    carrier's log)."""
    s = container.settings
    ui = (s.ui_base_url or s.base_url or "").rstrip("/")
    return RedirectResponse(f"{ui}/#{hash_prefix}-{status}", status_code=302)


@router.get(SETUP_PATH)
async def github_setup_callback(
    request: Request, container: ApplicationContainer = Depends(get_container),
) -> RedirectResponse:
    """Where GitHub sends the browser after the App was installed or changed.

    Not behind user auth (it is a browser redirect without carrier's bearer
    token): the signed, single-use ``state`` from ``install-url`` proves that a
    carrier super admin started the installation, and the installation is
    read from GitHub with the App JWT. Redirects to the UI either way.
    """
    q = request.query_params
    try:
        result = await _github(container).complete_setup(
            installation_id=q.get("installation_id"), setup_action=q.get("setup_action"),
            state=q.get("state"), code=q.get("code"),
        )
    except (IntegrationConfigError, GitHubApiError) as exc:
        logger.warning("GitHub setup callback refused: %s", exc)
        return _ui_redirect(container, "error")
    return _ui_redirect(container, result["status"])


@router.post(MANIFEST_PATH)
async def start_github_manifest(
    body: GitHubManifestRequest, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    """Step one of "Create GitHub App": the browser POSTs ``manifest`` (as a
    JSON string in a form field named ``manifest``) to ``post_url``."""
    actor = _require_super_admin()
    s = container.settings
    try:
        return await _github(container).start_manifest(
            base_url=(s.base_url or "").rstrip("/"),
            events_url=_url(container, EVENTS_PATH), setup_url=_url(container, SETUP_PATH),
            redirect_url=_url(container, MANIFEST_CALLBACK_PATH), actor=actor,
            org=body.org, name=body.name, public=body.public, replace=body.replace,
            web_url=body.web_url, api_url=body.api_url,
        )
    except IntegrationConfigError as exc:
        raise _config_error(exc) from exc


@router.get(MANIFEST_CALLBACK_PATH)
async def github_manifest_callback(
    request: Request, container: ApplicationContainer = Depends(get_container),
) -> RedirectResponse:
    """Where GitHub sends the browser after creating the App from the manifest.

    Not behind user auth (a browser redirect without carrier's bearer token):
    the KMS-sealed, single-use ``state`` from ``POST manifest`` proves that a
    carrier super admin started it. Redirects to the UI at
    ``#github-app-created`` or ``#github-app-error`` (the reason is logged).
    """
    q = request.query_params
    s = container.settings
    try:
        result = await _github(container).complete_manifest(
            code=q.get("code"), state=q.get("state"), base_url=(s.base_url or "").rstrip("/"),
        )
    except (IntegrationConfigError, GitHubApiError) as exc:
        logger.warning("GitHub App manifest callback refused: %s", exc)
        return _ui_redirect(container, "error", MANIFEST_HASH)
    return _ui_redirect(container, result["status"], MANIFEST_HASH)


@router.get(f"{BASE_PATH}/installations")
async def list_github_installations(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return {"installations": await _github(container).list_installations()}


@router.post(f"{BASE_PATH}/installations/{{installation_id}}/refresh")
async def refresh_github_installation(
    installation_id: int, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    _require_super_admin()
    github = _github(container)
    if await github.installations.get(installation_id) is None:
        raise HTTPException(status_code=404, detail=f"installation {installation_id} is not connected")
    try:
        return (await github.refresh_installation(installation_id)).model_dump(mode="json")
    except IntegrationConfigError as exc:
        raise _config_error(exc) from exc


@router.delete(f"{BASE_PATH}/installations/{{installation_id}}", status_code=204, response_class=Response)
async def delete_github_installation(
    installation_id: int, container: ApplicationContainer = Depends(get_container),
) -> Response:
    _require_super_admin()
    if not await _github(container).remove_installation(installation_id):
        raise HTTPException(status_code=404, detail=f"installation {installation_id} is not connected")
    return Response(status_code=204)


@router.get(f"{BASE_PATH}/policy")
async def get_github_policy(container: ApplicationContainer = Depends(get_container)) -> dict[str, Any]:
    _require_super_admin()
    return await _github(container).describe_policy()


@router.put(f"{BASE_PATH}/policy")
async def put_github_policy(
    body: dict[str, Any], container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    actor = _require_super_admin()
    github = _github(container)
    data = {k: v for k, v in body.items() if k in ("rules", "auto_merge", "dependabot_groups")}
    try:
        await github.save_policy(data, actor=actor)
    except IntegrationConfigError as exc:
        raise _config_error(exc) from exc
    return await github.describe_policy()


@router.post(EVENTS_PATH, status_code=202)
async def receive_github_event(
    request: Request, container: ApplicationContainer = Depends(get_container),
) -> dict[str, Any]:
    """The GitHub App's webhook.

    Authenticated by ``X-Hub-Signature-256`` (HMAC-SHA256 of the raw body with
    the App's webhook secret, compared in constant time). A redelivered
    ``X-GitHub-Delivery`` is acknowledged without being processed again.
    Routing runs in the background, so GitHub gets its answer at once.
    """
    github = _github(container)
    body = await request.body()
    if not await github.verify_signature(body, request.headers.get("X-Hub-Signature-256")):
        logger.warning("GitHub event: invalid or missing signature")
        raise HTTPException(status_code=401, detail="Invalid or missing X-Hub-Signature-256")
    try:
        payload = json.loads(body)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail="body is not JSON") from exc
    if not isinstance(payload, dict):
        raise HTTPException(status_code=400, detail="body is not a JSON object")
    event = (request.headers.get("X-GitHub-Event") or "").strip()
    delivery = (request.headers.get("X-GitHub-Delivery") or "").strip() or None
    return await container.github_router().accept(event, delivery, payload)
