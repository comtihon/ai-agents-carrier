"""Credential broker for agents: ``/mcp/proxy/<server>`` and ``/llm-proxy/<provider>``.

With ``MCP_BROKER_ENABLED`` an agent holds no MCP token and no LLM provider
key. It holds one run-bound grant (``app.infrastructure.auth.agent_grant``) and
reaches every credentialed service through carrier:

* ``/mcp/proxy/<server>`` — a streamable-HTTP MCP endpoint per brokered
  ``MCP_INTEGRATIONS`` entry. Carrier lists the upstream's tools (filtered to
  the grant's allow-list) and forwards each allowed call, adding the upstream
  credential itself: the bearer token, a GitHub App installation token, or —
  for stdio servers — the environment of a process carrier runs.
* ``POST /mcp/proxy/<server>/git-credentials`` — for a GitHub App server with
  ``git_read`` on: a read-only installation token for the step's
  ``github_repositories``, as git credential helper output, so an agent can
  clone without holding any long-lived credential (:func:`git_credentials`).
* ``/llm-proxy/<provider>/<path>`` — a pass-through for the Anthropic Messages
  and OpenAI-compatible APIs. The agent's SDK is pointed here with
  ``ANTHROPIC_BASE_URL`` / ``OPENAI_BASE_URL`` and the grant as its API key;
  carrier checks the requested model against the grant and swaps in the real
  key.

Every request: the grant must verify (signature, expiry, not revoked), its
sender binding must hold (``agent_identity.check_sender``), and one
``broker_audit`` line is logged (run, agent, server/provider, tool/model,
outcome — never arguments or bodies).
"""
from __future__ import annotations

import asyncio
import contextlib
import contextvars
import fnmatch
import json
import logging
import os
import time
from typing import Any

import httpx
from mcp import types
from mcp.client.session import ClientSession
from mcp.server.lowlevel import Server
from mcp.server.streamable_http_manager import StreamableHTTPSessionManager
from starlette.requests import Request
from starlette.responses import JSONResponse, Response, StreamingResponse

from app.core.config import LLMIntegrationConfig, McpIntegrationConfig, get_settings
from app.infrastructure.auth.agent_grant import AgentGrant, GrantError, looks_like_grant, verify_agent_grant
from app.infrastructure.auth.agent_identity import IdentityError, check_sender

logger = logging.getLogger(__name__)

PROXY_PREFIX = "/proxy"
LLM_PROXY_PATH = "/llm-proxy"

_ctx: contextvars.ContextVar[dict[str, Any] | None] = contextvars.ContextVar("broker_ctx", default=None)


def audit(kind: str, *, grant: AgentGrant | None, target: str, item: str, outcome: str,
          started: float, identity: str = "", status: int | None = None) -> None:
    record: dict[str, Any] = {
        "kind": kind,
        "run_id": grant.run_id if grant else None,
        "scope": grant.scope if grant else None,
        "agent_id": grant.agent_id if grant else None,
        "grant": grant.jti[:12] if grant else None,
        "identity": identity or None,
        "target": target,
        "item": item,
        "outcome": outcome,
        "duration_ms": int((time.monotonic() - started) * 1000),
    }
    if status is not None:
        record["status"] = status
    logger.info("broker_audit %s", json.dumps(record, sort_keys=True, default=str))


def _mask(*values: str | None) -> None:
    try:
        from app.infrastructure.net.secret_mask import get_secret_masker

        get_secret_masker().add(*[v for v in values if v])
    except Exception:  # noqa: BLE001 - masking is best effort
        pass


def _bearer(headers: dict[str, str]) -> str | None:
    auth = headers.get("authorization", "")
    if auth.lower().startswith("bearer "):
        return auth[7:].strip()
    return headers.get("x-api-key", "").strip() or None


# ── upstream MCP connections ──────────────────────────────────────────────


def _integration(name: str, settings: Any) -> McpIntegrationConfig | None:
    for intg in settings.get_mcp_integrations():
        if intg.name == name and intg.enabled and intg.brokered():
            return intg
    return None


_BASE_ENV = ("PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR", "UV_CACHE_DIR", "SSL_CERT_FILE", "REQUESTS_CA_BUNDLE")


def stdio_env(intg: McpIntegrationConfig, settings: Any) -> dict[str, str]:
    """A minimal environment for a carrier-run stdio server: no backend secrets
    except the ones this server's ``env_from_config`` names."""
    env = {k: os.environ[k] for k in _BASE_ENV if k in os.environ}
    env.update({k: str(v) for k, v in (intg.env or {}).items()})
    for target, source in (intg.env_from_config or {}).items():
        value = settings.get_config_value(source)
        if value:
            env[target] = value
            _mask(value)
    return env


class _StdioHolder:
    """One long-lived carrier-side process per stdio server, calls serialized."""

    def __init__(self, intg: McpIntegrationConfig, settings: Any) -> None:
        self.intg = intg
        self.settings = settings
        self._session: ClientSession | None = None
        self._task: asyncio.Task | None = None
        self._ready = asyncio.Event()
        self._stop = asyncio.Event()
        self._error: BaseException | None = None
        self.lock = asyncio.Lock()

    async def _run(self) -> None:
        from mcp.client.stdio import StdioServerParameters, stdio_client

        params = StdioServerParameters(
            command=self.intg.command or "", args=list(self.intg.args or []),
            env=stdio_env(self.intg, self.settings),
        )
        try:
            async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
                await session.initialize()
                self._session = session
                self._ready.set()
                await self._stop.wait()
        except BaseException as exc:  # noqa: BLE001
            self._error = exc
        finally:
            self._session = None
            self._ready.set()

    async def session(self) -> ClientSession:
        if self._task is None or self._task.done():
            self._ready = asyncio.Event()
            self._error = None
            self._task = asyncio.create_task(self._run(), name=f"broker-stdio-{self.intg.name}")
        await asyncio.wait_for(self._ready.wait(), timeout=300)
        if self._session is None:
            raise RuntimeError(f"stdio MCP server '{self.intg.name}' is not running ({type(self._error).__name__})")
        return self._session

    def reset(self) -> None:
        self._stop.set()
        self._task = None
        self._stop = asyncio.Event()

    async def close(self) -> None:
        self._stop.set()
        if self._task is not None:
            with contextlib.suppress(Exception):
                await asyncio.wait_for(self._task, timeout=10)


class UpstreamPool:
    def __init__(self) -> None:
        self._stdio: dict[str, _StdioHolder] = {}
        self._tools: dict[str, tuple[list[types.Tool], float]] = {}

    async def _http_headers(self, intg: McpIntegrationConfig, grant: AgentGrant, settings: Any) -> dict[str, str]:
        if intg.auth == "github_app":
            from app.infrastructure.integrations.github_app import github_app_tokens

            opts = grant.mcp_opts.get(intg.name) or {}
            token = await github_app_tokens(settings).installation_token(
                repositories=opts.get("repositories") or None,
                permissions=opts.get("permissions") or None,
            )
            return {"Authorization": f"Bearer {token}"}
        if intg.auth == "bearer":
            token = intg.resolved_api_key()
            if token:
                _mask(token)
                return {"Authorization": f"Bearer {token}"}
        return {}

    @contextlib.asynccontextmanager
    async def session(self, intg: McpIntegrationConfig, grant: AgentGrant, settings: Any):
        if intg.transport == "stdio":
            holder = self._stdio.get(intg.name)
            if holder is None:
                holder = self._stdio[intg.name] = _StdioHolder(intg, settings)
            async with holder.lock:
                try:
                    yield await holder.session()
                except (BrokenPipeError, ConnectionError, RuntimeError):
                    holder.reset()
                    raise
            return
        headers = await self._http_headers(intg, grant, settings)
        url = intg.url or ""
        if intg.url_from == "self_datasources":
            url = settings.resolved_mcp_datasources_url()
        if intg.transport == "sse":
            from mcp.client.sse import sse_client

            async with sse_client(url, headers=headers) as (read, write), ClientSession(read, write) as s:
                await s.initialize()
                yield s
        else:
            from mcp.client.streamable_http import streamablehttp_client

            async with streamablehttp_client(url, headers=headers) as (read, write, _), ClientSession(read, write) as s:
                await s.initialize()
                yield s

    async def list_tools(self, intg: McpIntegrationConfig, grant: AgentGrant, settings: Any) -> list[types.Tool]:
        cached = self._tools.get(intg.name)
        if cached and cached[1] > time.monotonic():
            return cached[0]
        async with self.session(intg, grant, settings) as s:
            tools = (await s.list_tools()).tools
        self._tools[intg.name] = (tools, time.monotonic() + float(settings.mcp_proxy_tools_cache_seconds))
        return tools

    async def call_tool(self, intg: McpIntegrationConfig, grant: AgentGrant, settings: Any,
                        name: str, arguments: dict[str, Any]) -> types.CallToolResult:
        async with self.session(intg, grant, settings) as s:
            return await s.call_tool(name, arguments)

    async def close(self) -> None:
        for holder in self._stdio.values():
            await holder.close()


def tool_allowed(intg: McpIntegrationConfig, grant: AgentGrant, tool: str) -> bool:
    if intg.allowed_tools is not None and not any(fnmatch.fnmatchcase(tool, p) for p in intg.allowed_tools):
        return False
    return grant.tool_allowed(intg.name, tool)


# ── the MCP proxy server ──────────────────────────────────────────────────


def build_proxy_server(pool: UpstreamPool) -> Server:
    server: Server = Server("carrier-mcp-proxy")

    @server.list_tools()
    async def _list_tools() -> list[types.Tool]:
        ctx = _ctx.get()
        assert ctx is not None
        intg, grant = ctx["intg"], ctx["grant"]
        tools = await pool.list_tools(intg, grant, ctx["settings"])
        return [t for t in tools if tool_allowed(intg, grant, t.name)]

    @server.call_tool(validate_input=False)
    async def _call_tool(name: str, arguments: dict[str, Any]) -> types.CallToolResult:
        ctx = _ctx.get()
        assert ctx is not None
        intg, grant = ctx["intg"], ctx["grant"]
        started = time.monotonic()
        if not tool_allowed(intg, grant, name):
            audit("mcp", grant=grant, target=intg.name, item=name, outcome="denied",
                  started=started, identity=ctx["identity"])
            return types.CallToolResult(
                content=[types.TextContent(type="text", text=f"tool '{name}' is not granted to this agent")],
                isError=True,
            )
        try:
            result = await pool.call_tool(intg, grant, ctx["settings"], name, arguments or {})
        except Exception as exc:
            audit("mcp", grant=grant, target=intg.name, item=name, outcome="error",
                  started=started, identity=ctx["identity"])
            raise RuntimeError(f"upstream MCP call failed ({type(exc).__name__})") from None
        audit("mcp", grant=grant, target=intg.name, item=name,
              outcome="error" if result.isError else "ok", started=started, identity=ctx["identity"])
        return result

    return server


# ── read-only git credentials ─────────────────────────────────────────────

GIT_CREDENTIALS_PATH = "git-credentials"
# Not a textual type on purpose: SecretMaskingMiddleware would turn the token
# (which the GitHub App provider registers as a secret) into "****". This body
# goes to a git credential helper only, never into a run transcript.
GIT_CREDENTIALS_TYPE = b"application/x-git-credentials"
GIT_READ_PERMISSIONS = {"contents": "read"}


async def git_credentials(send, *, intg: McpIntegrationConfig, grant: AgentGrant, identity: str,
                          settings: Any, started: float) -> None:
    """``POST /mcp/proxy/<server>/git-credentials``: a read-only clone token.

    On top of the proxy's checks (valid, unrevoked grant naming this server),
    all of these must hold, independent of ``AGENT_IDENTITY_REQUIRED``:

    * the caller proved it is the agent the grant is bound to (runner device
      key proof or pod token); a bare grant is never enough;
    * the server is a GitHub App server with ``git_read`` on;
    * the grant names the repositories (the step's ``github_repositories``);
    * the grant's access level allows it (``mcp_opts[server]`` has no
      ``git_read: false`` and, if it narrows ``permissions``, keeps
      ``contents`` readable).

    The token is ``contents: read`` on exactly those repositories, whatever the
    caller asks for. The body is git credential helper output.
    """
    def _audit(outcome: str) -> None:
        audit("git", grant=grant, target=intg.name, item="read-token", outcome=outcome,
              started=started, identity=identity)

    if identity == "unverified":
        _audit("denied: unverified sender")
        await _deny(send, 403, "Not authorized to access this service")
        return
    if not intg.git_read_enabled():
        _audit("denied: git_read off")
        await _deny(send, 404, "Not found")
        return
    opts = grant.mcp_opts.get(intg.name) or {}
    permissions = opts.get("permissions")
    if opts.get("git_read") is False or (
        isinstance(permissions, dict) and permissions.get("contents") not in ("read", "write")
    ):
        # The agent's access level (or the step's) withholds clone access.
        _audit("denied: git_read not granted")
        await _deny(send, 403, "Read-only git access is not granted to this agent")
        return
    repositories = [str(r) for r in (opts.get("repositories") or []) if str(r)]
    if not repositories:
        _audit("denied: no repositories")
        await _deny(send, 403, "This step lists no github_repositories")
        return
    from app.infrastructure.integrations.github_app import github_app_tokens

    try:
        token = await github_app_tokens(settings).installation_token(
            repositories=repositories, permissions=dict(GIT_READ_PERMISSIONS),
        )
    except Exception as exc:  # noqa: BLE001 - boundary: log the type, never the detail
        _audit(f"error: {type(exc).__name__}")
        await _deny(send, 502, "Could not mint a GitHub token")
        return
    _mask(token)
    _audit("ok")
    body = f"username=x-access-token\npassword={token}\n".encode()
    await send({"type": "http.response.start", "status": 200, "headers": [
        (b"content-type", GIT_CREDENTIALS_TYPE),
        (b"content-length", str(len(body)).encode()),
        (b"cache-control", b"no-store"),
    ]})
    await send({"type": "http.response.body", "body": body})


async def _deny(send, status: int, detail: str) -> None:
    body = json.dumps({"detail": detail}).encode()
    await send({"type": "http.response.start", "status": status,
                "headers": [(b"content-type", b"application/json"), (b"content-length", str(len(body)).encode())]})
    await send({"type": "http.response.body", "body": body})


def _request_url(scope: dict[str, Any]) -> str:
    from app.infrastructure.auth.agent_identity import request_url

    return request_url(scope)


class McpProxyApp:
    """ASGI app behind ``/mcp/proxy``: authenticate, then hand to the session manager."""

    def __init__(self, manager: StreamableHTTPSessionManager, settings_getter=get_settings) -> None:
        self.manager = manager
        self._settings = settings_getter

    async def __call__(self, scope, receive, send) -> None:
        if scope["type"] != "http":
            if scope["type"] == "websocket":
                await send({"type": "websocket.close", "code": 1008})
            return
        from starlette.routing import get_route_path

        settings = self._settings()
        started = time.monotonic()
        path = get_route_path(scope)
        parts = path[len(PROXY_PREFIX):].strip("/").split("/", 1)
        server_name = parts[0]
        sub_path = parts[1] if len(parts) > 1 else ""
        if sub_path == GIT_CREDENTIALS_PATH and scope.get("method") != "POST":
            await _deny(send, 405, "Method not allowed")
            return
        headers = {k.decode("latin-1").lower(): v.decode("latin-1") for k, v in scope.get("headers") or ()}
        token = _bearer(headers)
        if not settings.mcp_broker_enabled or not token or not looks_like_grant(token):
            await _deny(send, 401, "Missing or invalid Authorization header")
            return
        try:
            grant = await verify_agent_grant(token, settings)
        except GrantError as exc:
            audit("mcp", grant=None, target=server_name, item="-", outcome=f"rejected: {exc}", started=started)
            await _deny(send, 401, "Missing or invalid Authorization header")
            return
        intg = _integration(server_name, settings)
        if intg is None or server_name not in grant.mcp:
            audit("mcp", grant=grant, target=server_name, item="-", outcome="server not granted", started=started)
            await _deny(send, 403, "Not authorized to access this service")
            return
        try:
            identity = await check_sender(grant, token, headers, method=scope.get("method", "POST"),
                                          url=_request_url(scope), settings=settings)
        except IdentityError as exc:
            audit("mcp", grant=grant, target=server_name, item="-", outcome=f"identity: {exc}", started=started)
            await _deny(send, 403, "Not authorized to access this service")
            return
        if sub_path == GIT_CREDENTIALS_PATH:
            await git_credentials(send, intg=intg, grant=grant, identity=identity, settings=settings,
                                  started=started)
            return
        ctx_token = _ctx.set({"grant": grant, "intg": intg, "identity": identity, "settings": settings})
        try:
            await self.manager.handle_request(scope, receive, send)
        finally:
            _ctx.reset(ctx_token)


def build_mcp_proxy(allowed_hosts: list[str] | None = None) -> tuple[McpProxyApp, StreamableHTTPSessionManager, UpstreamPool]:
    from app.api.mcp.datasources_server import _transport_security

    pool = UpstreamPool()
    manager = StreamableHTTPSessionManager(
        app=build_proxy_server(pool), stateless=True, json_response=False,
        security_settings=_transport_security(allowed_hosts),
    )
    return McpProxyApp(manager), manager, pool


# ── LLM proxy ─────────────────────────────────────────────────────────────

_FORWARD_HEADERS = ("content-type", "accept", "anthropic-version", "anthropic-beta", "openai-beta", "user-agent")
_HOP = {"content-length", "transfer-encoding", "connection", "content-encoding", "keep-alive"}


def _llm_integration(name: str, settings: Any) -> LLMIntegrationConfig | None:
    return next((i for i in settings.get_llm_integrations() if i.name == name), None)


def upstream_url(base_url: str, path: str) -> str:
    base = base_url.rstrip("/")
    path = path.lstrip("/")
    if base.endswith("/v1") and (path == "v1" or path.startswith("v1/")):
        path = path[2:].lstrip("/")
    return f"{base}/{path}" if path else base


async def llm_proxy(request: Request) -> Response:
    settings = get_settings()
    started = time.monotonic()
    provider = request.path_params["provider"]
    path = request.path_params.get("path", "")
    headers = {k.lower(): v for k, v in request.headers.items()}
    token = _bearer(headers)
    if not settings.mcp_broker_enabled or not token or not looks_like_grant(token):
        return JSONResponse({"error": {"type": "authentication_error", "message": "invalid grant"}}, status_code=401)
    try:
        grant = await verify_agent_grant(token, settings)
    except GrantError as exc:
        audit("llm", grant=None, target=provider, item="-", outcome=f"rejected: {exc}", started=started)
        return JSONResponse({"error": {"type": "authentication_error", "message": "invalid grant"}}, status_code=401)
    intg = _llm_integration(provider, settings)
    if intg is None or provider not in grant.llm:
        audit("llm", grant=grant, target=provider, item="-", outcome="provider not granted", started=started)
        return JSONResponse({"error": {"type": "permission_error", "message": "provider not granted"}}, status_code=403)
    try:
        identity = await check_sender(grant, token, headers, method=request.method,
                                      url=_request_url(request.scope), settings=settings)
    except IdentityError as exc:
        audit("llm", grant=grant, target=provider, item="-", outcome=f"identity: {exc}", started=started)
        return JSONResponse({"error": {"type": "permission_error", "message": "identity not verified"}}, status_code=403)
    body = await request.body()
    model = "-"
    if body and "json" in headers.get("content-type", "json"):
        try:
            model = str((json.loads(body) or {}).get("model") or "-")
        except (ValueError, AttributeError):
            model = "-"
    if model != "-":
        allowed = grant.model_allowed(provider, model) and any(
            fnmatch.fnmatchcase(model, p) for p in (intg.allowed_models or ["*"])
        )
        if not allowed:
            audit("llm", grant=grant, target=provider, item=model, outcome="model denied",
                  started=started, identity=identity)
            return JSONResponse({"error": {"type": "permission_error", "message": f"model '{model}' not granted"}},
                                status_code=403)
    elif request.method == "POST":
        audit("llm", grant=grant, target=provider, item="-", outcome="no model", started=started, identity=identity)
        return JSONResponse({"error": {"type": "invalid_request_error", "message": "request names no model"}},
                            status_code=400)
    if intg.uses_google_adc():
        from app.infrastructure.auth.google_adc_token import GoogleAdcError, get_google_adc_token_source

        try:
            key: str | None = await get_google_adc_token_source().atoken()
        except GoogleAdcError:
            key = None
    else:
        key = intg.resolved_api_key()
    if not key:
        audit("llm", grant=grant, target=provider, item=model, outcome="no upstream key", started=started,
              identity=identity)
        return JSONResponse({"error": {"type": "api_error", "message": "provider not configured"}}, status_code=503)
    _mask(key)
    out_headers = {k: v for k, v in headers.items() if k in _FORWARD_HEADERS}
    if intg.resolved_api_style() == "anthropic":
        out_headers["x-api-key"] = key
    else:
        out_headers["authorization"] = f"Bearer {key}"
    url = upstream_url(intg.base_url, path)
    client = httpx.AsyncClient(timeout=httpx.Timeout(600, connect=15))
    try:
        upstream = await client.send(
            client.build_request(request.method, url, headers=out_headers, content=body or None,
                                 params=dict(request.query_params)),
            stream=True,
        )
    except httpx.HTTPError as exc:
        await client.aclose()
        audit("llm", grant=grant, target=provider, item=model, outcome=f"upstream {type(exc).__name__}",
              started=started, identity=identity)
        return JSONResponse({"error": {"type": "api_error", "message": "upstream unreachable"}}, status_code=502)
    audit("llm", grant=grant, target=provider, item=model, outcome="ok" if upstream.status_code < 400 else "error",
          started=started, identity=identity, status=upstream.status_code)

    async def _body():
        try:
            async for chunk in upstream.aiter_bytes():
                yield chunk
        finally:
            await upstream.aclose()
            await client.aclose()

    resp_headers = {k: v for k, v in upstream.headers.items() if k.lower() not in _HOP}
    return StreamingResponse(_body(), status_code=upstream.status_code, headers=resp_headers)
