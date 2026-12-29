from __future__ import annotations

import app.compat  # noqa: F401 — must be first, patches langgraph.graph.graph
import asyncio
import json
import logging
import secrets
from contextlib import AsyncExitStack, asynccontextmanager
from dataclasses import replace
from uuid import uuid4

from copilotkit import Action, CopilotKitRemoteEndpoint, LangGraphAGUIAgent
from copilotkit.integrations.fastapi import add_fastapi_endpoint
from copilotkit.integrations.fastapi import handler as _ck_handler
from fastapi import FastAPI, Request
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import JSONResponse
from langgraph.types import Command
from starlette.routing import get_route_path

from app.api.mcp.datasources_server import (
    get_datasources_mcp,
    rebuild_datasource_tools,
    reset_current_grant,
    set_current_grant,
)
from app.api.mcp.brain_server import (
    build_brain_mcp,
    reset_current_brain_grant,
    set_current_brain_grant,
)
from app.api.mcp.management_server import get_management_mcp, register_management_tools
from app.api.middleware.auth import OAuthMiddleware
from app.api.middleware.secret_mask import SecretMaskingMiddleware
from app.api.middleware.traffic_seen import TrafficSeenMiddleware
from app.infrastructure.auth.authorization import (
    AuthorizationPolicy,
    Permission,
    Subject,
    reset_current_permissions,
    reset_current_subject,
    set_current_permissions,
    set_current_subject,
    subject_from_claims,
)
from app.application.login import (
    LoginService,
    effective_roles,
    login_decision,
    login_script_store_of,
    with_profile,
)
from app.application.teams import directory_of, resolve_subject
from app.application.visibility import VisibilityError, can_see, unwrap, workflow_visible
from app.api.routes.me import router as me_router
from app.api.routes.teams import router as teams_router
from app.api.routes.login_script import router as login_script_router
from app.api.routes.agent_callbacks import router as agent_callbacks_router
from app.api.routes.agents import router as agents_router
from app.api.routes.agent_runtimes import router as agent_runtimes_router
from app.api.routes.approvals import router as approvals_router
from app.api.routes.callbacks import router as callbacks_router
from app.api.routes.chat import router as chat_router
from app.api.routes.datasources import router as datasources_router
from app.api.routes.events import router as events_router
from app.api.routes.scripts import router as scripts_router
from app.api.routes.health import router as health_router
from app.api.routes.llm import router as llm_router
from app.api.routes.run_data import router as run_data_router
from app.api.routes.runners import router as runners_router
from app.api.routes.runtime_pools import router as runtime_pools_router
from app.api.routes.webhooks import router as webhooks_router
from app.api.routes.definition_repos import router as definition_repos_router
from app.api.routes.definition_repos import webhook_router as definition_repos_webhook_router
from app.api.routes.integrations import router as integrations_router
from app.api.routes.quota_locks import router as quota_locks_router
from app.api.routes.github import router as github_router
from app.api.routes.workflows import router as workflows_router
from app.core.config import get_settings
from app.core.container import ApplicationContainer, build_container
from app.domain.models.graph_run import GraphRun
from app.infrastructure.auth.auth_service import AuthError, AuthService
from app.infrastructure.auth.login_script import load_login_script
from app.infrastructure.auth.brain_grant import (
    BrainGrant,
    looks_like_brain_grant,
    verify_brain_grant,
)
from app.infrastructure.auth.datasource_grant import (
    DatasourceGrant,
    looks_like_grant,
    verify_grant,
)
from app.infrastructure.error_reporting import init_error_reporting
from app.infrastructure.net.secret_mask import get_secret_masker, install_log_masking
from app.infrastructure.orchestration.chat_agent_loader import load_chat_agent_config
from app.infrastructure.orchestration.default_workflow import build_default_workflow
from app.infrastructure.orchestration.router_agent import build_router_graph


logger = logging.getLogger(__name__)


def _is_loopback_client(scope) -> bool:
    """Whether the connection's peer is loopback (proxy headers are only
    trusted from loopback by uvicorn, so a forwarded address cannot fake it)."""
    client = scope.get("client") or ()
    host = str(client[0]) if client else ""
    return host in ("127.0.0.1", "::1", "localhost") or host.startswith("127.")


def _datasource_audit(grant: DatasourceGrant, method: str, *, identity: str, outcome: str) -> None:
    """One line per agent (grant) request to /mcp/datasources: who called, and whether its identity held."""
    record = {
        "run_id": grant.run_id or None, "agent_id": grant.agent_id or None,
        "sources": sorted(grant.grants),
        "bound_to": (grant.cnf or {}).get("kind") or None,
        "identity": identity or None, "method": method, "outcome": outcome,
    }
    logger.info("datasource_audit %s", json.dumps(record, sort_keys=True))


class _DatasourcesAuthWrapper:
    """Pure-ASGI bearer-auth gate for the mounted ``/mcp/datasources`` app.

    ``OAuthMiddleware`` exempts ``/mcp/datasources`` (see
    ``app.api.middleware.auth._UNPROTECTED_PREFIXES``) so this backend can
    reach its own mounted MCP endpoint without a user JWT — there is no user
    in that flow, only the container's own MCP client. This wrapper is the
    actual gate for that endpoint:

    - ``api_key`` set: every request must carry an exact
      ``Authorization: Bearer <api_key>`` header, or it gets 401.
    - ``api_key`` unset and ``oauth_enabled``: fail closed (401 on every
      request) — without a key the endpoint would otherwise be reachable
      with zero credentials, which is strictly worse than the OAuth posture
      of the rest of the API.
    - ``api_key`` unset and OAuth disabled: pass through, matching the
      unauthenticated posture of the rest of the API.
    - ``api_key`` configured but empty / whitespace-only: unusable as a
      credential, so it fails closed regardless of ``oauth_enabled`` rather
      than passing through.

    Spawned agents hold none of the above.  They present a signed *capability
    grant* instead (``app.infrastructure.auth.datasource_grant``), naming the
    source/operation pairs their run was granted.  A verified grant passes and
    is published for the request, so the mounted server can filter itself down
    to that scope; an invalid one is a 401 like any other bad credential.  The
    static key keeps its unscoped pass-through — that caller is this backend's
    own loopback MCP client, not an agent.
    """

    def __init__(
        self,
        app,
        api_key: str | None,
        oauth_enabled: bool,
        grant_signing_key: str | None = None,
        static_key_loopback_only: bool = False,
        settings_getter=None,
    ) -> None:
        self._app = app
        self._settings = settings_getter or get_settings
        self._static_key_loopback_only = static_key_loopback_only
        # Surrounding whitespace is stripped (Secret Manager values often carry a
        # trailing newline, which no HTTP header value can hold — such a key can
        # never match anything).  A key that is *configured but empty* after
        # stripping is not a usable credential either: keeping it would make the
        # bare header "Bearer " valid.  It counts as unset for matching, but it
        # fails closed instead of passing through unauthenticated — an empty
        # secret must never open the endpoint.
        stripped = (api_key or "").strip()
        self._api_key = stripped or None
        configured_empty = api_key is not None and not stripped
        self._fail_closed = self._api_key is None and (oauth_enabled or configured_empty)
        # Same normalization, same reason: a whitespace-only signing key cannot
        # sign anything, so it counts as absent and no grant verifies.
        self._grant_signing_key = (grant_signing_key or "").strip() or None

    def _verify_grant(self, raw_auth: bytes) -> DatasourceGrant | None:
        """Verify the Authorization header as a capability grant, or ``None``."""
        if self._grant_signing_key is None or not raw_auth.startswith(b"Bearer "):
            return None
        # latin-1 is what Starlette uses for header bytes; it never raises, so a
        # junk token becomes a junk string and fails verification rather than
        # the decode raising a 500.
        token = raw_auth[len(b"Bearer "):].decode("latin-1").strip()
        if not looks_like_grant(token):
            return None
        grant = verify_grant(token, self._grant_signing_key)
        if grant is not None:
            logger.debug(
                "/mcp/datasources: grant accepted for run '%s' (agent '%s')",
                grant.run_id, grant.agent_id,
            )
        return grant

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] != "http":
            await self._app(scope, receive, send)
            return

        headers = dict(scope.get("headers") or ())
        raw_auth = headers.get(b"authorization", b"")
        grant: DatasourceGrant | None = None

        if self._api_key is not None:
            # Compare the raw header bytes: a decoded str can hold non-ASCII
            # characters (any header byte >= 0x80), and secrets.compare_digest
            # raises TypeError on those -> 500 instead of 401.
            expected = b"Bearer " + self._api_key.encode()
            key_ok = secrets.compare_digest(raw_auth, expected)
            if key_ok and self._static_key_loopback_only and not _is_loopback_client(scope):
                # The unscoped key is for this backend's own loopback client.
                logger.warning(
                    "/mcp/datasources: static key presented from non-loopback "
                    "client %s - refused", (scope.get("client") or ("?",))[0],
                )
                key_ok = False
            if not key_ok:
                grant = self._verify_grant(raw_auth)
                if grant is None:
                    await _send_401(send)
                    return
        elif self._fail_closed:
            grant = self._verify_grant(raw_auth)
            if grant is None:
                await _send_401(send)
                return
        else:
            # Open endpoint (no key, OAuth off).  A caller that nonetheless
            # presents a valid grant is still held to it — arriving through an
            # unauthenticated deployment must not widen an agent's scope.
            grant = self._verify_grant(raw_auth)

        if grant is not None:
            # An agent's grant: sender binding, as on the credential broker and
            # /mcp/brain. A pod presents its projected ServiceAccount token, a
            # runner a proof signed with its device key. Without
            # AGENT_IDENTITY_REQUIRED a request with neither passes
            # ("unverified"), but one that is presented must be valid. The
            # static key above is this backend's own loopback client, never an
            # agent's credential, so it is not subject to this check.
            from app.infrastructure.auth.agent_identity import IdentityError, check_sender, request_url

            bearer = raw_auth[len(b"Bearer "):].decode("latin-1").strip()
            str_headers = {k.decode("latin-1").lower(): v.decode("latin-1") for k, v in headers.items()}
            method = scope.get("method", "POST")
            try:
                identity = await check_sender(grant, bearer, str_headers, method=method,
                                              url=request_url(scope), settings=self._settings())
            except IdentityError as exc:
                _datasource_audit(grant, method, identity="", outcome=f"identity: {exc}")
                await _send_403(send)
                return
            _datasource_audit(grant, method, identity=identity, outcome="ok")

        # Always set it, explicitly to None for an unscoped caller: leaving the
        # context variable untouched would let one request's scope be read by
        # the next one to run in the same context.
        token = set_current_grant(grant)
        try:
            await self._app(scope, receive, send)
        finally:
            reset_current_grant(token)


def _brain_audit(grant: BrainGrant, method: str, *, identity: str, outcome: str) -> None:
    """One line per /mcp/brain request: who called, and whether its identity held."""
    record = {
        "run_id": grant.run_id or None, "agent_id": grant.agent_id or None,
        "workflow_id": grant.workflow_id or None, "access": grant.access,
        "bound_to": (grant.cnf or {}).get("kind") or None,
        "identity": identity or None, "method": method, "outcome": outcome,
    }
    logger.info("brain_audit %s", json.dumps(record, sort_keys=True))


class _BrainAuthWrapper:
    """Pure-ASGI gate for the mounted ``/mcp/brain`` app.

    Accepts exactly one credential: a valid, unexpired brain grant
    (``app.infrastructure.auth.brain_grant``) signed with *grant_signing_key*.
    There is no static key and no OAuth path — nothing inside the backend calls
    this endpoint, only spawned agents holding a grant — so it always fails
    closed: no signing key, no header, a data source grant, a forged or expired
    token all get 401. Non-http scopes are refused too.

    *configured*: an async check whether shared memory is on right now (it
    can be switched on and off in the UI at runtime). While it is off every
    request gets 404, exactly as if nothing were mounted.
    """

    def __init__(self, app, grant_signing_key: str | None, settings_getter=None, configured=None) -> None:
        self._app = app
        self._grant_signing_key = (grant_signing_key or "").strip() or None
        self._settings = settings_getter or get_settings
        self._configured = configured

    def _verify(self, raw_auth: bytes) -> BrainGrant | None:
        if self._grant_signing_key is None or not raw_auth.startswith(b"Bearer "):
            return None
        token = raw_auth[len(b"Bearer "):].decode("latin-1").strip()
        if not looks_like_brain_grant(token):
            return None
        return verify_brain_grant(token, self._grant_signing_key)

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] != "http":
            if scope["type"] == "websocket":
                await send({"type": "websocket.close", "code": 1008})
            return
        if self._configured is not None and not await self._configured():
            await _send_404(send)
            return
        headers = dict(scope.get("headers") or ())
        raw_auth = headers.get(b"authorization", b"")
        grant = self._verify(raw_auth)
        if grant is None:
            await _send_401(send)
            return
        # Sender binding, as on the credential broker: a pod presents its
        # projected ServiceAccount token, a runner a proof signed with its
        # device key. Without AGENT_IDENTITY_REQUIRED a request with neither
        # passes ("unverified"), but one that is presented must be valid.
        from app.infrastructure.auth.agent_identity import IdentityError, check_sender, request_url

        bearer = raw_auth[len(b"Bearer "):].decode("latin-1").strip()
        str_headers = {k.decode("latin-1").lower(): v.decode("latin-1") for k, v in headers.items()}
        method = scope.get("method", "POST")
        try:
            identity = await check_sender(grant, bearer, str_headers, method=method,
                                          url=request_url(scope), settings=self._settings())
        except IdentityError as exc:
            _brain_audit(grant, method, identity="", outcome=f"identity: {exc}")
            await _send_403(send)
            return
        _brain_audit(grant, method, identity=identity, outcome="ok")
        token = set_current_brain_grant(grant)
        try:
            await self._app(scope, receive, send)
        finally:
            reset_current_brain_grant(token)


class _ManagementAuthWrapper:
    """Pure-ASGI bearer-auth gate for the mounted ``/mcp/management`` app.

    Stricter than ``_DatasourcesAuthWrapper``: it always fails closed, because
    nothing inside this backend calls the management endpoint — it exists for
    external MCP clients only, and it can delete workflows and control runs.

    - ``api_key`` set and the request carries ``Authorization: Bearer <api_key>``
      → pass.
    - otherwise, ``oauth_enabled`` with a bearer token that ``auth_service``
      validates → pass.
    - everything else → 401.  In particular: no ``api_key`` and OAuth disabled
      means every request is rejected.  An empty / whitespace-only ``api_key``
      counts as *unset*, so ``MANAGEMENT_MCP_API_KEY=""`` cannot turn the bare
      header ``"Bearer "`` into a valid credential.

    Only ``http`` scopes can reach the inner app: anything else (websocket
    included) is refused here rather than forwarded unauthenticated.
    """

    def __init__(
        self,
        app,
        api_key: str | None,
        oauth_enabled: bool,
        auth_service: AuthService | None = None,
        policy: AuthorizationPolicy | None = None,
        login_service: LoginService | None = None,
    ) -> None:
        self._app = app
        self._policy = policy or AuthorizationPolicy()
        self._login_service = login_service
        # Strip surrounding whitespace (a Secret Manager value often carries a
        # trailing newline, which no HTTP header value can hold, so an unstripped
        # key could never match); empty / whitespace-only counts as unset.
        self._api_key = (api_key or "").strip() or None
        self._oauth_enabled = oauth_enabled and auth_service is not None
        self._auth_service = auth_service

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] != "http":
            if scope["type"] == "websocket":
                await send({"type": "websocket.close", "code": 1008})
            return

        headers = dict(scope.get("headers") or ())
        # Keep the raw bytes for the constant-time comparison: a latin-1 decode
        # turns any byte >= 0x80 into a non-ASCII character and
        # secrets.compare_digest raises TypeError on those (500 instead of 401).
        auth_bytes = headers.get(b"authorization", b"")

        if self._api_key is not None and secrets.compare_digest(
            auth_bytes, b"Bearer " + self._api_key.encode()
        ):
            # The static key is capped below ADMIN, so tools guarded on ADMIN
            # (unsandboxed python steps) refuse it regardless of role config.
            # A shared key is nobody in particular: it sees public resources only.
            await self._call_with_principal(
                self._policy.permissions_for_api_key(), Subject(), scope, receive, send
            )
            return

        auth_header = auth_bytes.decode("latin-1")

        if self._oauth_enabled and auth_header.startswith("Bearer "):
            token = auth_header.split(" ", 1)[1]
            # Mirror OAuthMiddleware: "Bearer " with no token is a plain 401.
            if not token.strip():
                await _send_401(send)
                return
            try:
                claims = await self._auth_service.validate_token(token)
            except AuthError as exc:
                logger.warning("management MCP auth rejected: %s", exc.message)
                await _send_401(send)
                return
            app = scope.get("app")
            container = getattr(getattr(app, "state", None), "container", None)
            directory = directory_of(container)
            decision = await login_decision(
                self._login_service, token, claims, directory, login_script_store_of(container)
            )
            roles = effective_roles(self._policy, claims, decision)
            permissions = self._policy.permissions_for_roles(roles)
            if Permission.ACCESS not in permissions:
                logger.warning(
                    "management MCP authorization rejected: subject %s holds no role "
                    "granting access (denied roles: %s)",
                    claims.get("sub"), sorted(self._policy.denied_roles(roles)),
                )
                await _send_403(send)
                return
            is_super_admin = (
                Permission.SUPER_ADMIN in self._policy.permissions_for_roles_strict(roles)
            )
            subject = await resolve_subject(
                directory,
                replace(
                    with_profile(subject_from_claims(claims, is_super_admin), decision),
                    roles=frozenset(roles),
                ),
            )
            await self._call_with_principal(permissions, subject, scope, receive, send)
            return

        await _send_401(send)


    async def _call_with_principal(self, permissions, subject, scope, receive, send) -> None:
        """Run the inner app with *permissions* bound for this request's task.

        FastMCP passes no request object to tool bodies, so a tool cannot ask who
        is calling; it reads the ambient principal instead. Set and reset around
        the call so nothing leaks between requests.
        """
        token = set_current_permissions(permissions)
        subject_token = set_current_subject(subject)
        try:
            await self._app(scope, receive, send)
        finally:
            reset_current_subject(subject_token)
            reset_current_permissions(token)


class _McpDispatcher:
    """Route ``/mcp/<name>`` to the matching mounted MCP app.

    Starlette matches mounts in registration order and ``Mount("/mcp")``
    swallows every ``/mcp/*`` path, so a second ``app.mount("/mcp", ...)``
    would be dead code.  This dispatcher sits behind the single ``/mcp`` mount
    and picks the inner app by path prefix instead.  Each inner FastMCP keeps
    its native ``streamable_http_path`` (``/datasources``, ``/management``), so
    the inner apps see exactly the paths they already expect.
    """

    def __init__(self, routes: dict) -> None:
        self._routes = routes

    async def __call__(self, scope, receive, send) -> None:
        # Starlette's Mount does not rewrite scope["path"] — it only sets
        # root_path ("/mcp"). get_route_path strips root_path, which is what the
        # inner-app prefixes ("/datasources", "/management") are relative to.
        path = get_route_path(scope) if scope.get("type") in ("http", "websocket") else ""
        for prefix, app in self._routes.items():
            if path == prefix or path.startswith(f"{prefix}/"):
                await app(scope, receive, send)
                return
        if scope["type"] == "http":
            await _send_404(send)


async def _send_401(send) -> None:
    await send({
        "type": "http.response.start",
        "status": 401,
        "headers": [(b"content-type", b"application/json")],
    })
    await send({
        "type": "http.response.body",
        "body": b'{"detail":"Missing or invalid Authorization header"}',
    })


async def _send_404(send) -> None:
    await send({
        "type": "http.response.start",
        "status": 404,
        "headers": [(b"content-type", b"application/json")],
    })
    await send({"type": "http.response.body", "body": b'{"detail":"Not Found"}'})


async def _send_403(send) -> None:
    await send({
        "type": "http.response.start",
        "status": 403,
        "headers": [(b"content-type", b"application/json")],
    })
    await send({
        "type": "http.response.body",
        "body": b'{"detail":"Not authorized to access this service"}',
    })


async def _send_404(send) -> None:
    await send({
        "type": "http.response.start",
        "status": 404,
        "headers": [(b"content-type", b"application/json")],
    })
    await send({
        "type": "http.response.body",
        "body": b'{"detail":"Not Found"}',
    })


def _langgraph_status(snap) -> str:
    return "waiting_approval" if snap.next else "completed"


def _config(thread_id: str) -> dict:
    return {"configurable": {"thread_id": thread_id}}


def _build_actions(container: ApplicationContainer) -> list[Action]:
    """Create CopilotKit backend actions backed by the application container."""

    def _visible_runner(graph_id: str):
        # A private workflow does not exist for anyone but its owner and admins
        # (app.application.visibility); runners carry the ownership fields.
        runner = container.yaml_graph_registry.get(graph_id)
        return runner if runner is not None and can_see(runner) else None

    async def list_graphs_handler() -> dict:
        runners = [
            gid for gid in container.yaml_graph_registry.list_ids() if _visible_runner(gid)
        ]
        return {
            "graphs": [
                {
                    "id": gid,
                    "name": container.yaml_graph_registry.get(gid).name,
                    "description": container.yaml_graph_registry.get(gid).description,
                }
                for gid in runners
            ]
        }

    async def start_graph_run_handler(graph_id: str, request: str) -> dict:
        runner = _visible_runner(graph_id)
        if runner is None:
            return {"error": f"Graph '{graph_id}' not found"}
        thread_id = str(uuid4())
        run = GraphRun(id=thread_id, graph_id=graph_id, status="running")
        await container.run_repository.create(run)
        try:
            await runner.graph.ainvoke({"request": request}, _config(thread_id))
        except Exception as exc:  # noqa: BLE001
            run.status = "failed"
            await container.run_repository.update(run)
            return {"error": str(exc)}
        snap = await runner.graph.aget_state(_config(thread_id))
        run.status = _langgraph_status(snap)
        run.state = snap.values
        await container.run_repository.update(run)
        return {"graph_id": graph_id, "thread_id": thread_id, "status": run.status}

    async def get_graph_run_handler(graph_id: str, thread_id: str) -> dict:
        run = await container.run_repository.get(thread_id)
        if run is None or not await workflow_visible(container.workflow_backend, run.graph_id):
            return {"error": "Run not found"}
        return {"graph_id": run.graph_id, "thread_id": run.id, "status": run.status}

    async def approve_graph_run_handler(graph_id: str, thread_id: str) -> dict:
        runner = _visible_runner(graph_id)
        if runner is None:
            return {"error": f"Graph '{graph_id}' not found"}
        run = await container.run_repository.get(thread_id)
        if run is None or not await workflow_visible(container.workflow_backend, run.graph_id):
            return {"error": "Run not found"}
        await runner.graph.ainvoke(Command(resume={"approved": True}), _config(thread_id))
        snap = await runner.graph.aget_state(_config(thread_id))
        run.status = _langgraph_status(snap)
        run.state = snap.values
        await container.run_repository.update(run)
        return {"graph_id": graph_id, "thread_id": thread_id, "status": run.status}

    async def reject_graph_run_handler(
        graph_id: str, thread_id: str, reason: str = ""
    ) -> dict:
        runner = _visible_runner(graph_id)
        if runner is None:
            return {"error": f"Graph '{graph_id}' not found"}
        run = await container.run_repository.get(thread_id)
        if run is None or not await workflow_visible(container.workflow_backend, run.graph_id):
            return {"error": "Run not found"}
        await runner.graph.ainvoke(
            Command(resume={"approved": False, "reason": reason or None}),
            _config(thread_id),
        )
        snap = await runner.graph.aget_state(_config(thread_id))
        run.status = _langgraph_status(snap)
        run.state = snap.values
        await container.run_repository.update(run)
        return {"graph_id": graph_id, "thread_id": thread_id, "status": run.status}

    return [
        Action(
            name="listGraphs",
            handler=list_graphs_handler,
            description="List all available workflow graphs with their IDs, names, and descriptions.",
            parameters=[],
        ),
        Action(
            name="startGraphRun",
            handler=start_graph_run_handler,
            description="Start a new run of a workflow graph.",
            parameters=[
                {"name": "graph_id", "type": "string", "description": "The workflow graph ID", "required": True},
                {"name": "request", "type": "string", "description": "The user request / task description", "required": True},
            ],
        ),
        Action(
            name="getGraphRun",
            handler=get_graph_run_handler,
            description="Get the current status of a workflow run.",
            parameters=[
                {"name": "graph_id", "type": "string", "description": "The workflow graph ID", "required": True},
                {"name": "thread_id", "type": "string", "description": "The run thread ID", "required": True},
            ],
        ),
        Action(
            name="approveGraphRun",
            handler=approve_graph_run_handler,
            description="Approve a workflow run that is waiting for human approval.",
            parameters=[
                {"name": "graph_id", "type": "string", "description": "The workflow graph ID", "required": True},
                {"name": "thread_id", "type": "string", "description": "The run thread ID", "required": True},
            ],
        ),
        Action(
            name="rejectGraphRun",
            handler=reject_graph_run_handler,
            description="Reject a workflow run that is waiting for human approval.",
            parameters=[
                {"name": "graph_id", "type": "string", "description": "The workflow graph ID", "required": True},
                {"name": "thread_id", "type": "string", "description": "The run thread ID", "required": True},
                {"name": "reason", "type": "string", "description": "Optional rejection reason"},
            ],
        ),
    ]


def _make_datasources_refresher(container: ApplicationContainer):
    """Return a coroutine that republishes data source MCP tools."""
    async def refresh() -> None:
        from app.api.routes.datasources import _refresh_datasource_tools
        await _refresh_datasource_tools(container)
    return refresh


@asynccontextmanager
async def lifespan(app: FastAPI):
    # create_app stashes the Settings it resolved; reuse it so the mount and the
    # tool registration below cannot disagree with it.
    settings = getattr(app.state, "settings", None) or get_settings()
    provider = settings.secret_provider()
    if provider.source == "gsm":
        # Warm the in-memory cache and report, by name only, what is readable.
        readable = await asyncio.to_thread(provider.prefetch)
        missing = sorted(k for k, ok in readable.items() if not ok)
        logger.info(
            "secrets: %d read from Secret Manager%s", len(readable) - len(missing),
            f"; unreadable: {', '.join(missing)}" if missing else "",
        )
    container = build_container(settings)
    # Broker, agent tool env and the backend MCP client mint GitHub App tokens
    # with the integration's effective App (UI settings over GITHUB_APP_*).
    from app.infrastructure.integrations.github_app import set_github_app_source

    if getattr(container, "github", None) is not None:
        set_github_app_source(container.github)
    await container.startup()
    app.state.container = container
    # Loading the data sources registers their stored credentials with the
    # secret masker, so they are masked from the first run on.
    try:
        await unwrap(container.data_source_backend).list()
    except Exception:
        logger.exception("failed to load data source credentials for masking")

    # Data sources MCP server: publish the current tool list, then keep its
    # streamable-http session manager running for the app's lifetime.
    datasources_mcp = get_datasources_mcp()
    try:
        await rebuild_datasource_tools(
            datasources_mcp, unwrap(container.data_source_backend), lambda: app.state.container
        )
    except Exception:
        logger.exception("failed to build initial datasources MCP tools")

    # Management MCP server: static tool set, registered once. Disabled by flag
    # means the server is never built and never mounted (404 at /mcp/management).
    management_mcp = None
    if settings.management_mcp_enabled:
        management_mcp = get_management_mcp(settings.management_mcp_allowed_hosts)
        register_management_tools(management_mcp, lambda: app.state.container)

    router_graph = build_router_graph(container.llm)

    # Load bundled chat agent config (always, regardless of workflow backend type)
    agent_config = load_chat_agent_config(
        getattr(settings, "chat_agent_config_path", None)
    )

    # Resolve the LLM for the chat agent — use llm_provider from YAML if set,
    # otherwise fall back to the container's default LLM.
    chat_llm = container.llm
    agent_provider = agent_config.get("llm_provider")
    if agent_provider and container.llm_factory:
        chat_llm = container.llm_factory(agent_provider, agent_config.get("model"))

    default_graph = build_default_workflow(
        chat_llm,
        container.yaml_graph_registry,
        container.run_repository,
        checkpointer=container.checkpointer,
        agent_config=agent_config,
        workflow_backend=container.workflow_backend,
        refresh_runner=container.refresh_runner,
        agent_backend=container.agent_backend,
        data_source_backend=container.data_source_backend,
        event_backend=container.event_backend,
        data_artifact_backend=container.data_artifact_backend,
        refresh_datasources=_make_datasources_refresher(container),
        # The chat agent is the platform's internal agent: it gets the same MCP
        # tools the workflow steps do, resolved per invocation.
        mcp_tools_provider=container.mcp_tools_provider,
        # Needed by the run-control tools (terminate/retry/restart/approve/reject).
        container=container,
    )
    sdk = CopilotKitRemoteEndpoint(
        agents=[
            LangGraphAGUIAgent(
                name="default",
                description=(
                    "Intelligent assistant that decides whether to reply directly "
                    "or route the request to the appropriate workflow."
                ),
                graph=default_graph,
            ),
            LangGraphAGUIAgent(
                name="router",
                description=(
                    "Conversational assistant that explains the workflow platform "
                    "and guides users through available workflows."
                ),
                graph=router_graph,
            ),
        ],
        actions=_build_actions(container),
    )
    app.state.default_graph = default_graph
    add_fastapi_endpoint(app, sdk, "/copilotkit")

    # add_fastapi_endpoint only registers /copilotkit/{path:path}.
    # FastAPI's redirect_slashes redirects POST /copilotkit → 307 /copilotkit/,
    # which breaks streaming. Register the bare path explicitly so no redirect fires.
    async def _ck_root(request: Request) -> None:
        request.scope.setdefault("path_params", {})["path"] = ""
        return await _ck_handler(request, sdk)

    app.add_api_route(
        "/copilotkit",
        _ck_root,
        methods=["GET", "POST", "PUT", "DELETE", "OPTIONS"],
        include_in_schema=False,
    )

    async with AsyncExitStack() as stack:
        # FastMCP's streamable-http app requires an active session manager.
        await stack.enter_async_context(datasources_mcp.session_manager.run())
        if management_mcp is not None:
            await stack.enter_async_context(management_mcp.session_manager.run())
        # Shared memory MCP: always mounted (gbrain can be configured at
        # runtime); its gate answers 404 while it is off.
        brain_mcp = getattr(app.state, "brain_mcp", None)
        if brain_mcp is not None:
            await stack.enter_async_context(brain_mcp.session_manager.run())
        proxy_manager = getattr(app.state, "mcp_proxy_manager", None)
        if proxy_manager is not None:
            await stack.enter_async_context(proxy_manager.run())
            from app.infrastructure.auth.agent_grant import get_revocations

            if settings.workflow_backend_type == "mongodb":
                try:
                    revocations = get_revocations()
                    revocations.attach(settings.resolved_mongodb_uri(), settings.mongodb_database)
                    await revocations.ensure_indexes()
                except Exception:  # noqa: BLE001
                    logger.exception("grant revocations: Mongo unavailable, keeping them in memory only")
            proxy_pool = getattr(app.state, "mcp_proxy_pool", None)
            if proxy_pool is not None:
                stack.push_async_callback(proxy_pool.close)
        yield
    set_github_app_source(None)
    await container.shutdown()


async def _visibility_error_response(request: Request, exc: VisibilityError) -> JSONResponse:
    return JSONResponse(status_code=exc.status_code, content={"detail": exc.detail})


def create_app() -> FastAPI:
    settings = get_settings()
    # Know the backend's secret values before anything can log or answer.
    get_secret_masker().load(settings=settings)
    install_log_masking()
    # Opt-in (SENTRY_DSN); after the masker, which scrubs every event.
    init_error_reporting(settings)
    app = FastAPI(title=settings.app_name, debug=settings.debug, lifespan=lifespan)
    app.state.settings = settings
    # Built once and shared by OAuthMiddleware and the management MCP gate.
    authz_policy = AuthorizationPolicy.from_settings(settings)
    app.state.authz_policy = authz_policy
    auth_service: AuthService | None = None
    login_service: LoginService | None = None
    if settings.oauth_enabled:
        auth_service = AuthService(
            jwks_url=settings.oauth_jwks_url,
            issuer=settings.oauth_issuer,
            algorithms=settings.oauth_algorithms,
            audience=settings.oauth_audience,
            userinfo_url=settings.oauth_userinfo_url,
            userinfo_claims=settings.oauth_userinfo_claims,
        )
        # Fails startup on a configured but unusable script. Without one, the
        # service still runs whatever script a super admin stores at runtime
        # (none until then: roles come from the token).
        login_service = LoginService(
            load_login_script(settings),
            policy=authz_policy,
            timeout_ms=settings.auth_login_script_timeout_ms,
        )
        app.add_middleware(
            OAuthMiddleware,
            auth_service=auth_service,
            policy=authz_policy,
            login_service=login_service,
        )
    elif settings.auth_login_script or settings.auth_login_script_path:
        logger.warning("A login script is configured but OAUTH_ENABLED is false; it never runs")
    app.state.login_service = login_service
    # Ownership/visibility refusals are raised from the scoped backends, below
    # every route; this turns them into the status each one names.
    app.add_exception_handler(VisibilityError, _visibility_error_response)
    # Every response body leaves with the backend's own secret values masked.
    app.add_middleware(SecretMaskingMiddleware)
    # CORSMiddleware must be outermost — added after OAuthMiddleware so it wraps it
    app.add_middleware(
        CORSMiddleware,
        allow_origins=settings.allowed_origins,
        allow_credentials=True,
        allow_methods=["*"],
        allow_headers=["*"],
    )
    # Observes only: the first real request tells the instance takeover that
    # traffic is routed here (app.api.middleware.traffic_seen). Outermost, so
    # requests the auth layer refuses count too.
    app.add_middleware(TrafficSeenMiddleware, probe_paths=settings.instance_takeover_probe_paths)
    app.include_router(health_router)
    app.include_router(me_router, prefix=settings.api_prefix)
    app.include_router(teams_router, prefix=settings.api_prefix)
    app.include_router(login_script_router, prefix=settings.api_prefix)
    app.include_router(workflows_router, prefix=settings.api_prefix)
    app.include_router(agents_router, prefix=settings.api_prefix)
    app.include_router(agent_runtimes_router, prefix=settings.api_prefix)
    app.include_router(runners_router, prefix=settings.api_prefix)
    app.include_router(runtime_pools_router, prefix=settings.api_prefix)
    app.include_router(datasources_router, prefix=settings.api_prefix)
    app.include_router(approvals_router, prefix=settings.api_prefix)
    app.include_router(events_router, prefix=settings.api_prefix)
    app.include_router(scripts_router, prefix=settings.api_prefix)
    app.include_router(llm_router, prefix=settings.api_prefix)
    app.include_router(chat_router, prefix=settings.api_prefix)
    app.include_router(definition_repos_router, prefix=settings.api_prefix)
    app.include_router(definition_repos_webhook_router, prefix=settings.api_prefix)
    app.include_router(webhooks_router, prefix=settings.api_prefix)
    app.include_router(integrations_router, prefix=settings.api_prefix)
    app.include_router(quota_locks_router, prefix=settings.api_prefix)
    app.include_router(github_router, prefix=settings.api_prefix)
    app.include_router(callbacks_router, prefix=settings.api_prefix)
    # Agent callback routes — registered after callbacks but the /runs prefix
    # means they don't conflict with the /{run_id} routes in workflows.
    app.include_router(agent_callbacks_router, prefix=settings.api_prefix)
    # Run data downloads — same /runs prefix, literal /data segments, so no
    # collision with the agent callbacks above or with workflows' /{run_id}.
    # Authorised by OAuthMiddleware exactly as reading the run is; see the
    # module docstring.
    app.include_router(run_data_router, prefix=settings.api_prefix)
    # Data sources MCP server — the streamable-http endpoint lands exactly on
    # /mcp/datasources (streamable_http_path="/datasources" inside the mount).
    # OAuthMiddleware exempts this prefix (see _UNPROTECTED_PREFIXES); the
    # actual gate is _DatasourcesAuthWrapper below.
    # Same normalization as _DatasourcesAuthWrapper: an empty / whitespace-only
    # key counts as unset (and fails closed), so it must warn too.
    # MCP servers used to be declared with MCP_<NAME>_ENABLED / _URL / _API_KEY.
    # Those vars are ignored now — warn instead of silently losing the server.
    legacy_mcp = settings.legacy_mcp_env_servers()
    if legacy_mcp:
        logger.warning(
            "MCP_%s_ENABLED is set but MCP servers are declared in MCP_INTEGRATIONS "
            "now — %s will not be offered to any agent until declared there "
            "(helm: mcpIntegrations).",
            "_ENABLED / MCP_".join(s.upper() for s in legacy_mcp),
            ", ".join(legacy_mcp),
        )
    if not (settings.mcp_datasources_api_key or "").strip() and settings.oauth_enabled:
        logger.warning(
            "OAUTH_ENABLED is true but MCP_DATASOURCES_API_KEY is not set — "
            "/mcp/datasources will reject every request (fail closed). Set "
            "MCP_DATASOURCES_API_KEY so the backend's own agents can reach it."
        )
    mcp_routes: dict = {
        "/datasources": _DatasourcesAuthWrapper(
            get_datasources_mcp().streamable_http_app(),
            api_key=settings.mcp_datasources_api_key,
            oauth_enabled=settings.oauth_enabled,
            grant_signing_key=settings.resolved_datasource_grant_signing_key(),
            static_key_loopback_only=settings.mcp_datasources_api_key_loopback_only,
        ),
    }
    # Management MCP — the platform's own CRUD + run control tools for external
    # MCP clients. Flag off means it is not mounted at all (404).
    if settings.management_mcp_enabled:
        # Same normalization as _ManagementAuthWrapper: an empty / whitespace-only
        # key counts as unset, so it must warn too instead of silently 401-ing.
        if not (settings.management_mcp_api_key or "").strip() and not settings.oauth_enabled:
            logger.warning(
                "MANAGEMENT_MCP_ENABLED is true but MANAGEMENT_MCP_API_KEY is not "
                "set and OAuth is disabled — /mcp/management will reject every "
                "request (fail closed). Set MANAGEMENT_MCP_API_KEY to use it."
            )
        mcp_routes["/management"] = _ManagementAuthWrapper(
            get_management_mcp(settings.management_mcp_allowed_hosts).streamable_http_app(),
            api_key=settings.management_mcp_api_key,
            oauth_enabled=settings.oauth_enabled,
            auth_service=auth_service,
            policy=authz_policy,
            login_service=login_service,
        )
    # Shared memory (gbrain) MCP — curated, grant-scoped proxy for agents.
    # Always mounted, because gbrain can be configured in the UI at runtime;
    # while it is not configured (no UI override, no GBRAIN_URL) the gate
    # answers 404 as if nothing were mounted.
    if settings.gbrain_configured() and not settings.resolved_brain_grant_signing_key():
        logger.warning(
            "GBRAIN_URL is set but no grant signing key resolves "
            "(BRAIN_GRANT_SIGNING_KEY / DATASOURCE_GRANT_SIGNING_KEY / "
            "MCP_DATASOURCES_API_KEY) — /mcp/brain will reject every request "
            "and no agent gets shared memory access."
        )

    def _brain_integration():
        from app.infrastructure.brain.integration import GbrainIntegration

        integ = getattr(getattr(app.state, "container", None), "brain", None)
        return integ if isinstance(integ, GbrainIntegration) else None

    async def _brain_configured() -> bool:
        integ = _brain_integration()
        if integ is not None:
            # A team brain alone is enough: /mcp/brain picks one per grant.
            return await integ.any_configured()
        container = getattr(app.state, "container", None)
        return getattr(container, "brain_client", None) is not None or settings.gbrain_configured()

    async def _brain_namespace(team_id: str | None = None) -> str:
        integ = _brain_integration()
        if integ is not None:
            return await (await integ.resolve(team_id)).write_namespace()
        return (settings.gbrain_write_namespace or "carrier").strip("/") or "carrier"

    brain_mcp = build_brain_mcp(
        lambda: getattr(app.state, "container", None),
        write_namespace=_brain_namespace,
        allowed_hosts=settings.brain_mcp_allowed_hosts(),
    )
    app.state.brain_mcp = brain_mcp
    mcp_routes["/brain"] = _BrainAuthWrapper(
        brain_mcp.streamable_http_app(),
        grant_signing_key=settings.resolved_brain_grant_signing_key(),
        configured=_brain_configured,
    )
    # Credential broker (MCP_BROKER_ENABLED): agents hold a run-bound grant,
    # carrier holds the credentials (app.api.broker).
    app.state.mcp_proxy_manager = None
    app.state.mcp_proxy_pool = None
    if settings.mcp_broker_enabled:
        from app.api.broker import LLM_PROXY_PATH, PROXY_PREFIX, build_mcp_proxy, llm_proxy

        if not (settings.agent_grant_kms_key_version or settings.agent_grant_signing_key):
            logger.warning(
                "MCP_BROKER_ENABLED is true but neither AGENT_GRANT_KMS_KEY_VERSION nor "
                "AGENT_GRANT_SIGNING_KEY is set: agents get no brokered access."
            )
        proxy_app, proxy_manager, proxy_pool = build_mcp_proxy(settings.datasources_mcp_allowed_hosts())
        app.state.mcp_proxy_manager = proxy_manager
        app.state.mcp_proxy_pool = proxy_pool
        mcp_routes[PROXY_PREFIX] = proxy_app
        app.add_route(
            f"{LLM_PROXY_PATH}/{{provider}}/{{path:path}}", llm_proxy,
            methods=["GET", "POST"], include_in_schema=False,
        )
    app.mount("/mcp", _McpDispatcher(mcp_routes))
    return app
