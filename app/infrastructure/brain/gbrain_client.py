"""Thin async adapter over gbrain's MCP streamable-http endpoint.

gbrain *is* an MCP server, so this is an MCP client: one short session per
call, authenticated with ``Authorization: Bearer GBRAIN_API_KEY``.  Agents
never talk to gbrain directly — they talk to ``/mcp/brain`` with a scoped grant,
and the curated tools there call through this client with the carrier's own
credential (see ``app.api.mcp.brain_server``).

Two promises:

* :meth:`GbrainClient.call_tool` returns the tool's parsed content or raises a
  :class:`GbrainError` with a clear message — on a tool error, a timeout, or a
  transport failure alike.
* :meth:`GbrainClient.status` never raises and never reveals the URL or the key.
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import logging
import time
from contextvars import ContextVar
from dataclasses import dataclass
from typing import Any, Iterator

import httpx

logger = logging.getLogger(__name__)

# How long a status probe result is reused. /health/brain is unauthenticated
# and may be polled; this keeps that from turning into load on gbrain.
STATUS_CACHE_SECONDS = 30.0


_CONNECT_RETRY_DELAY_S = 1.0
# Idle keep-alive connections stay open this long, so the next call (most
# triggers poll every minute or more often) reuses one instead of opening a
# new TCP connection, and a NAT gateway is not drained of ports.
KEEPALIVE_EXPIRY_S = 120.0
MAX_KEEPALIVE_CONNECTIONS = 8

# The headers (credential, run id) and timeout of the call in progress. The
# pooled httpx client is shared by every call of a GbrainClient, so they are
# applied per request by a hook instead of being fixed on the client. The MCP
# SDK starts its request tasks inside the call, so they see this value.
_CALL: ContextVar[tuple[dict[str, str], float] | None] = ContextVar("gbrain_call", default=None)


def pool_limits() -> Any:
    """Connection-pool limits for gbrain traffic; also for a custom transport
    (httpx applies a client's limits only to its default transport)."""
    import httpx

    return httpx.Limits(max_keepalive_connections=MAX_KEEPALIVE_CONNECTIONS, keepalive_expiry=KEEPALIVE_EXPIRY_S)


# How long and how much of a half-read response is read to its end when it
# is closed, so its connection can be reused (see _KeepAliveTransport).
DRAIN_TIMEOUT_S = 2.0
DRAIN_MAX_BYTES = 1 << 20


class _DrainOnClose(httpx.AsyncByteStream):
    """A response body that, when closed before its end, first reads the rest.

    The MCP SDK stops reading a server-sent-events response as soon as the
    reply it waits for has arrived; gbrain ends that stream right after it.
    Closing it unread makes httpcore drop the connection, so every MCP request
    would open a new one. Reading the few remaining bytes lets the connection
    go back to the pool. Bounded by time and size: past either, the
    connection is closed as before.
    """

    def __init__(self, inner: Any) -> None:
        self._inner = inner
        self._chunks = inner.__aiter__()
        self._done = False

    async def __aiter__(self) -> Any:
        while True:
            try:
                chunk = await self._chunks.__anext__()
            except StopAsyncIteration:
                self._done = True
                return
            yield chunk

    async def aclose(self) -> None:
        import anyio

        try:
            if not self._done:
                read = 0
                with anyio.move_on_after(DRAIN_TIMEOUT_S):
                    async for chunk in self._chunks:
                        read += len(chunk)
                        if read > DRAIN_MAX_BYTES:
                            break
        except Exception:  # noqa: BLE001 - a broken stream is closed below either way
            pass
        finally:
            await self._inner.aclose()


class _KeepAliveTransport(httpx.AsyncBaseTransport):
    """Wraps an httpx transport so responses closed early still free their
    connection for reuse (:class:`_DrainOnClose`)."""

    def __init__(self, inner: Any) -> None:
        self._inner = inner

    async def handle_async_request(self, request: Any) -> Any:
        response = await self._inner.handle_async_request(request)
        response.stream = _DrainOnClose(response.stream)
        return response

    async def aclose(self) -> None:
        await self._inner.aclose()


async def _apply_call(request: Any) -> None:
    import httpx

    call = _CALL.get()
    if call is None:
        return
    headers, timeout = call
    for name, value in headers.items():
        request.headers[name] = value
    request.extensions["timeout"] = httpx.Timeout(timeout).as_dict()


class GbrainError(RuntimeError):
    """A gbrain call failed. The message is safe to show to an agent."""


class GbrainTimeout(GbrainError):
    """A gbrain call did not finish within ``GBRAIN_TIMEOUT_SECONDS``."""


class GbrainAuthError(GbrainError):
    """gbrain refused the credential (HTTP 401)."""


class GbrainConnectError(GbrainError):
    """The connection failed before a request reached gbrain (safe to retry)."""


class GbrainToolError(GbrainError):
    """A gbrain tool answered with a structured error (``{code, ...}``).

    *code* is gbrain's error code (``maintenance_busy``, ``executor_external``
    …) and *data* the whole error object, e.g. ``retry_after_ms``.
    """

    def __init__(self, message: str, code: str | None = None, data: dict[str, Any] | None = None) -> None:
        super().__init__(message)
        self.code = code
        self.data = data or {}


# The carrier run a gbrain call is made for, sent as ``X-Carrier-Run-Id`` so
# gbrain's audit log names it. Set around calls made inside a run (gbrain
# steps, the per-run /mcp/brain bridge); unset elsewhere.
_RUN_ID: ContextVar[str | None] = ContextVar("gbrain_carrier_run_id", default=None)
RUN_ID_HEADER = "X-Carrier-Run-Id"


@contextlib.contextmanager
def carrier_run(run_id: str | None) -> Iterator[None]:
    """Make gbrain calls in this context carry ``X-Carrier-Run-Id: run_id``."""
    token = _RUN_ID.set((run_id or "").strip() or None)
    try:
        yield
    finally:
        _RUN_ID.reset(token)


def _tool_error_object(message: Any) -> dict[str, Any] | None:
    """gbrain's structured error, from ``{code}`` or ``{error: {code}}``."""
    if isinstance(message, dict):
        if isinstance(message.get("code"), str):
            return message
        inner = message.get("error")
        if isinstance(inner, dict) and isinstance(inner.get("code"), str):
            return inner
    return None


@dataclass(frozen=True)
class BrainStatus:
    status: str  # "not_configured" | "unavailable" | "ok"
    detail: str | None = None

    def as_dict(self) -> dict[str, str | None]:
        return {"status": self.status, "detail": self.detail}


def _leaf(exc: BaseException) -> BaseException:
    """The first non-group exception inside an (anyio) exception group."""
    while isinstance(exc, BaseExceptionGroup) and exc.exceptions:
        exc = exc.exceptions[0]
    return exc


def _safe_reason(exc: BaseException) -> str:
    """A short failure reason that cannot carry the URL or the bearer.

    httpx and the MCP SDK put the request URL into their messages, so only
    the exception's *kind* (plus an HTTP status code) is ever reported.
    """
    import httpx

    exc = _leaf(exc)
    if isinstance(exc, GbrainError):
        return str(exc)
    if isinstance(exc, TimeoutError):
        return "timed out"
    if isinstance(exc, httpx.HTTPStatusError):
        return f"HTTP {exc.response.status_code}"
    if type(exc).__name__ == "TokenError":
        return str(exc)
    if isinstance(exc, httpx.TimeoutException):
        return "timed out"
    if isinstance(exc, httpx.HTTPError):
        # The class name (ConnectError, ReadError, RemoteProtocolError, ...)
        # carries no URL or credential and tells transient from broken.
        return f"connection failed: {type(exc).__name__}"
    return type(exc).__name__


def _parse_result(result: Any) -> Any:
    """Turn a ``CallToolResult`` into plain data: JSON if the text is JSON."""
    texts = [
        getattr(item, "text", "")
        for item in (getattr(result, "content", None) or [])
        if getattr(item, "type", None) == "text"
    ]
    text = "\n".join(t for t in texts if t)
    if not text:
        structured = getattr(result, "structuredContent", None)
        return structured if structured is not None else ""
    try:
        return json.loads(text)
    except (TypeError, ValueError):
        return text


class GbrainClient:
    def __init__(
        self,
        url: str,
        api_key: str | None = None,
        *,
        tool_prefix: str = "",
        timeout_seconds: float = 15.0,
        transport: Any = None,
        token_source: Any = None,
    ) -> None:
        self._url = url.strip()
        # OAuth client_credentials (app.infrastructure.brain.oauth): when set,
        # every call carries a short-lived token from it instead of api_key.
        self._token_source = token_source
        # An httpx transport for every request, e.g. the egress-guarded one a
        # URL configured in the UI must go through. ``None``: plain httpx.
        self._http_transport = transport
        self._api_key = (api_key or "").strip() or None
        self._prefix = tool_prefix or ""
        self._timeout = float(timeout_seconds)
        self._status_cache: tuple[float, BrainStatus] | None = None
        self._http: Any = None  # pooled httpx.AsyncClient, created on first use

    @classmethod
    def from_settings(cls, settings: Any) -> "GbrainClient | None":
        """A client for the configured gbrain, or ``None`` when it is off."""
        if not settings.gbrain_configured():
            return None
        return cls(
            settings.gbrain_url,
            settings.gbrain_api_key,
            tool_prefix=settings.gbrain_tool_prefix,
            timeout_seconds=settings.gbrain_timeout_seconds,
        )

    async def _headers(self) -> dict[str, str]:
        headers: dict[str, str] = {}
        if self._token_source is not None:
            from app.infrastructure.brain.oauth import TokenError

            try:
                headers["Authorization"] = f"Bearer {await self._token_source.token()}"
            except TokenError as exc:
                raise GbrainAuthError(str(exc)) from None
        elif self._api_key:
            headers["Authorization"] = f"Bearer {self._api_key}"
        run_id = _RUN_ID.get()
        if run_id:
            headers[RUN_ID_HEADER] = run_id
        return headers

    def upstream_name(self, name: str) -> str:
        return f"{self._prefix}{name}"

    def _transport(self, headers: dict[str, str], timeout: float):
        """The SDK's streamable-http client context, newest API first."""
        try:
            from mcp.client.streamable_http import streamable_http_client
        except ImportError:  # mcp < 1.24
            from mcp.client.streamable_http import streamablehttp_client

            if self._http_transport is not None:
                raise GbrainError("this gbrain URL needs mcp >= 1.24 (egress-guarded transport)")

            return streamablehttp_client(
                self._url, headers=headers, timeout=timeout
            )
        # The SDK leaves an injected client open: one pooled client serves
        # every call, so its connections are kept alive and reused.
        return streamable_http_client(self._url, http_client=self._pooled_http())

    def _pooled_http(self) -> Any:
        import httpx

        if self._http is None or self._http.is_closed:
            self._http = httpx.AsyncClient(
                timeout=httpx.Timeout(self._timeout),
                follow_redirects=True,
                transport=_KeepAliveTransport(
                    self._http_transport or httpx.AsyncHTTPTransport(limits=pool_limits())
                ),
                event_hooks={"request": [_apply_call]},
            )
        return self._http

    async def aclose(self) -> None:
        """Close the pooled connections. Safe to call more than once."""
        http, self._http = self._http, None
        if http is not None:
            await http.aclose()

    async def _with_session(self, fn, timeout: float | None = None):
        """Open one MCP session, run ``fn(session)``, close it, under the timeout.

        With OAuth, a refused token (HTTP 401) is dropped and the call tried
        once more with a fresh one: gbrain may have revoked it early.
        """
        limit = self._timeout if timeout is None else float(timeout)
        try:
            return await self._with_session_once(fn, limit)
        except GbrainAuthError:
            if self._token_source is None:
                raise
            self._token_source.invalidate()
            return await self._with_session_once(fn, limit)
        except GbrainConnectError:
            # Nothing reached gbrain, so one more attempt cannot run a call twice.
            await asyncio.sleep(_CONNECT_RETRY_DELAY_S)
            return await self._with_session_once(fn, limit)

    async def _with_session_once(self, fn, timeout: float):
        import anyio
        import httpx
        from mcp import ClientSession

        headers = await self._headers()
        token = _CALL.set((headers, timeout))
        try:
            with anyio.fail_after(timeout):
                async with self._transport(headers, timeout) as (read, write, _):
                    async with ClientSession(read, write) as session:
                        await session.initialize()
                        return await fn(session)
        except GbrainError:
            raise
        except (KeyboardInterrupt, SystemExit, asyncio.CancelledError):
            # The caller's own cancellation must propagate unchanged.
            raise
        except BaseException as exc:  # noqa: BLE001 — includes anyio exception groups
            leaf = _leaf(exc)
            if isinstance(leaf, GbrainError):
                raise leaf from None
            if isinstance(leaf, httpx.HTTPStatusError) and leaf.response.status_code == 401:
                raise GbrainAuthError("gbrain refused the credential (HTTP 401)") from None
            if isinstance(leaf, (httpx.ConnectError, httpx.ConnectTimeout)):
                raise GbrainConnectError(f"gbrain is unreachable ({_safe_reason(exc)})") from None
            if isinstance(leaf, TimeoutError):
                raise GbrainTimeout(
                    f"gbrain did not answer within {timeout:g}s"
                ) from None
            raise GbrainError(f"gbrain is unreachable ({_safe_reason(exc)})") from None
        finally:
            _CALL.reset(token)

    async def call_tool(
        self, name: str, arguments: dict[str, Any] | None = None, *, timeout: float | None = None,
    ) -> Any:
        """Call gbrain tool *name* (unprefixed) and return its parsed content.

        *timeout* (seconds) overrides the client's default for this call, e.g.
        for maintenance slices, which gbrain may work on for about a minute.
        """
        upstream = self.upstream_name(name)
        args = {k: v for k, v in (arguments or {}).items() if v is not None}

        async def _call(session):
            result = await session.call_tool(upstream, args)
            if getattr(result, "isError", False):
                message = _parse_result(result)
                error = _tool_error_object(message)
                if not isinstance(message, str):
                    message = json.dumps(message, default=str)
                text = f"gbrain tool '{name}' failed: {message[:2000] or 'no detail'}"
                if error is not None:
                    raise GbrainToolError(text, code=str(error["code"]), data=error)
                raise GbrainError(text)
            return _parse_result(result)

        return await self._with_session(_call, timeout)

    async def list_tool_names(self) -> list[str]:
        async def _list(session):
            listed = await session.list_tools()
            return [t.name for t in listed.tools]

        return await self._with_session(_list)

    async def status(self) -> BrainStatus:
        """Probe gbrain, cached for :data:`STATUS_CACHE_SECONDS`. Never raises."""
        now = time.monotonic()
        cached = self._status_cache
        if cached is not None and now - cached[0] < STATUS_CACHE_SECONDS:
            return cached[1]
        result = await self._probe()
        self._status_cache = (time.monotonic(), result)
        return result

    async def _probe(self) -> BrainStatus:
        try:
            await self.call_tool("get_brain_health", {})
            return BrainStatus("ok")
        except Exception as exc:  # noqa: BLE001
            first = _safe_reason(exc)
        # The health tool may be absent or not granted to this key; a session
        # that can at least list tools still means gbrain is up.
        try:
            await self.list_tool_names()
            return BrainStatus("ok", "get_brain_health unavailable; tool listing succeeded")
        except Exception as exc:  # noqa: BLE001
            logger.warning("gbrain status probe failed: %s / %s", first, _safe_reason(exc))
            return BrainStatus("unavailable", _safe_reason(exc)[:200])
