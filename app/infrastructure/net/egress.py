"""Egress guard for outbound HTTP whose URL a workflow author controls.

Why this exists (Nov 2026 incident): a data source pointed at
``http://169.254.169.254`` and an ``http_call`` step read the backend's
service-account token straight from the GKE metadata server, and the response
landed in run state where the attacker read it back. The namespace's
NetworkPolicy already excepted 169.254.0.0/16, and it did not help: GKE answers
metadata requests on the node before NetworkPolicy applies, and the backend
itself needs the metadata server for its own Google credentials. So the block
has to live here, in-process, on every request whose target comes from a
definition rather than from this codebase.

What :class:`GuardedTransport` enforces, per request (redirects included,
because httpx sends each hop through the transport):

* scheme is http or https;
* the host is not a metadata name (``metadata.google.internal`` & co.);
* every address the host resolves to is public -- loopback, link-local,
  private, CGNAT, unique-local, multicast, reserved and unspecified addresses
  are refused, IPv4-mapped IPv6 is unwrapped first;
* the connection is pinned to the address that was checked (the URL host is
  replaced by the IP, the ``Host`` header and TLS SNI keep the name), so a DNS
  answer that changes between check and connect cannot slip through.

Hosts listed in ``EGRESS_ALLOWED_INTERNAL_HOSTS`` may resolve to private
addresses (e.g. ``rc-auto-automate.default.svc.cluster.local``). Link-local and
metadata targets stay blocked even for those.

:func:`check_auth_target` binds credentials to hosts: a Google token only goes
to ``*.googleapis.com``, the service identity only to
``SERVICE_IDENTITY_ALLOWED_HOSTS``.
"""
from __future__ import annotations

import asyncio
import ipaddress
import socket
from typing import Any, Iterable

import httpx
import httpx2

METADATA_HOSTNAMES = frozenset({
    "metadata",
    "metadata.google.internal",
    "metadata.goog",
    "instance-data",
    "instance-data.ec2.internal",
})

# Ranges ``ipaddress`` does not flag on every Python version.
_EXTRA_BLOCKED = (
    ipaddress.ip_network("100.64.0.0/10"),   # CGNAT
    ipaddress.ip_network("192.0.0.0/24"),    # IETF protocol assignments
    ipaddress.ip_network("198.18.0.0/15"),   # benchmarking
    ipaddress.ip_network("fd00:ec2::254/128"),  # AWS IMDS over IPv6
)

GOOGLE_API_SUFFIX = "googleapis.com"


class EgressBlockedError(PermissionError):
    """The request target is not allowed by the egress policy."""


def _norm_host(host: str) -> str:
    return (host or "").strip().rstrip(".").lower().strip("[]")


def host_matches(host: str, patterns: Iterable[str]) -> bool:
    """True when *host* equals a pattern or is a subdomain of it.

    A pattern ``airteam.cloud`` matches ``airteam.cloud`` and
    ``afp.airteam.cloud``; a leading ``.`` or ``*.`` is accepted and ignored.
    """
    h = _norm_host(host)
    for raw in patterns:
        p = _norm_host(str(raw)).lstrip("*").lstrip(".")
        if p and (h == p or h.endswith("." + p)):
            return True
    return False


def _unwrap(ip: ipaddress._BaseAddress) -> ipaddress._BaseAddress:
    if isinstance(ip, ipaddress.IPv6Address):
        if ip.ipv4_mapped is not None:
            return ip.ipv4_mapped
        if ip.sixtofour is not None:
            return ip.sixtofour
    return ip


def is_public(ip: ipaddress._BaseAddress) -> bool:
    ip = _unwrap(ip)
    if (
        ip.is_private or ip.is_loopback or ip.is_link_local or ip.is_multicast
        or ip.is_reserved or ip.is_unspecified
    ):
        return False
    if any(ip.version == n.version and ip in n for n in _EXTRA_BLOCKED):
        return False
    return bool(getattr(ip, "is_global", True))


def _check_host_name(host: str) -> None:
    h = _norm_host(host)
    if not h:
        raise EgressBlockedError("request URL has no host")
    if h in METADATA_HOSTNAMES or (h.startswith("metadata.") and h.endswith(".internal")):
        raise EgressBlockedError(f"requests to the metadata server ({h}) are not allowed")


def _check_scheme(scheme: str) -> None:
    if scheme not in ("http", "https"):
        raise EgressBlockedError(f"URL scheme '{scheme}' is not allowed")


def check_ip(ip: ipaddress._BaseAddress, host: str, allowed_internal: Iterable[str]) -> None:
    """Raise unless *ip* (resolved for *host*) may be contacted."""
    unwrapped = _unwrap(ip)
    if unwrapped.is_link_local or (
        unwrapped.version == 6 and unwrapped in ipaddress.ip_network("fd00:ec2::254/128")
    ):
        raise EgressBlockedError(
            f"{host} resolves to link-local address {ip}; the metadata server and "
            "other link-local targets are never reachable from workflows"
        )
    if is_public(unwrapped):
        return
    if host_matches(host, allowed_internal):
        return
    raise EgressBlockedError(
        f"{host} resolves to non-public address {ip}; add the host to "
        "EGRESS_ALLOWED_INTERNAL_HOSTS if it is a trusted internal service"
    )


async def _resolve(host: str, port: int) -> list[ipaddress._BaseAddress]:
    try:
        return [ipaddress.ip_address(_norm_host(host))]
    except ValueError:
        pass
    loop = asyncio.get_running_loop()
    try:
        infos = await loop.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except socket.gaierror as exc:
        raise httpx.ConnectError(f"could not resolve {host}: {exc}") from exc
    out: list[ipaddress._BaseAddress] = []
    for info in infos:
        addr = info[4][0].split("%", 1)[0]
        ip = ipaddress.ip_address(addr)
        if ip not in out:
            out.append(ip)
    if not out:
        raise httpx.ConnectError(f"could not resolve {host}")
    return out


async def resolve_checked(url: httpx.URL | httpx2.URL, allowed_internal: Iterable[str]) -> ipaddress._BaseAddress:
    """Validate *url* and return the address the request must connect to."""
    _check_scheme(url.scheme)
    host = url.host
    _check_host_name(host)
    port = url.port or (443 if url.scheme == "https" else 80)
    ips = await _resolve(host, port)
    allowed = list(allowed_internal)
    for ip in ips:  # every answer must pass: a mixed answer is a rebinding attempt
        check_ip(ip, host, allowed)
    return ips[0]


async def check_url(url: str | httpx.URL, allowed_internal: Iterable[str] | None = None) -> None:
    """Validate a URL up front (used to fail fast with a clear error)."""
    if allowed_internal is None:
        allowed_internal = _settings_allowed_internal()
    await resolve_checked(httpx.URL(str(url)), allowed_internal)


def _settings_allowed_internal() -> list[str]:
    from app.core.config import get_settings
    return list(get_settings().egress_allowed_internal_hosts or [])


async def _pin_request(
    request: httpx.Request | httpx2.Request, allowed_internal: Iterable[str],
) -> None:
    url = request.url
    ip = await resolve_checked(url, allowed_internal)
    host = url.host
    if _norm_host(host) != str(ip):
        # Pin the connection to the address that passed the check. Host
        # header was set from the original URL when the request was built;
        # SNI (and certificate verification) keep using the name.
        request.url = url.copy_with(host=str(ip))
        if "host" not in request.headers:
            request.headers["Host"] = url.netloc.decode("ascii")
        if url.scheme == "https":
            request.extensions = {**request.extensions, "sni_hostname": host}


class GuardedTransport(httpx.AsyncBaseTransport):
    """An httpx transport that applies the egress policy to every request."""

    def __init__(
        self,
        allowed_internal: Iterable[str] | None = None,
        inner: httpx.AsyncBaseTransport | None = None,
        **transport_kwargs: Any,
    ) -> None:
        self._allowed = list(allowed_internal) if allowed_internal is not None else None
        self._inner = inner or httpx.AsyncHTTPTransport(**transport_kwargs)

    def _allowed_internal(self) -> list[str]:
        return self._allowed if self._allowed is not None else _settings_allowed_internal()

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        await _pin_request(request, self._allowed_internal())
        return await self._inner.handle_async_request(request)

    async def aclose(self) -> None:
        await self._inner.aclose()


class GuardedMcpTransport(httpx2.AsyncBaseTransport):
    """Apply the same egress policy to the MCP SDK's HTTP transport."""

    def __init__(
        self, allowed_internal: Iterable[str], inner: httpx2.AsyncBaseTransport | None = None,
    ) -> None:
        self._allowed_internal = tuple(allowed_internal)
        self._inner = inner if inner is not None else httpx2.AsyncHTTPTransport()

    async def handle_async_request(self, request: httpx2.Request) -> httpx2.Response:
        url, extensions = request.url, request.extensions
        try:
            await _pin_request(request, self._allowed_internal)
            return await self._inner.handle_async_request(request)
        except httpx.ConnectError as exc:
            raise httpx2.ConnectError(str(exc), request=request) from exc
        finally:
            # Redirect resolution and origin checks use the logical URL.
            request.url, request.extensions = url, extensions

    async def aclose(self) -> None:
        await self._inner.aclose()


def guarded_client(
    *,
    allowed_internal: Iterable[str] | None = None,
    inner: httpx.AsyncBaseTransport | None = None,
    **client_kwargs: Any,
) -> httpx.AsyncClient:
    """An ``httpx.AsyncClient`` whose every request passes the egress policy."""
    transport = GuardedTransport(allowed_internal=allowed_internal, inner=inner)
    return httpx.AsyncClient(transport=transport, **client_kwargs)


def check_auth_target(auth: Any, url: str | httpx.URL, settings: Any = None) -> None:
    """Refuse to attach a backend-minted credential to a host it is not meant for.

    * ``google`` (impersonated Google token): only ``*.googleapis.com``.
    * ``service_identity`` (the backend's own OAuth token):
      only ``SERVICE_IDENTITY_ALLOWED_HOSTS``.

    Stored secrets (bearer/basic/header) are bound when the data source is
    written (see ``config_secrets`` and the data source update path).
    """
    kind = auth if isinstance(auth, str) else getattr(auth, "type", None)
    if isinstance(auth, dict):
        kind = auth.get("type")
    if kind not in ("google", "service_identity"):
        return
    host = httpx.URL(str(url)).host
    if kind == "google":
        if not host_matches(host, [GOOGLE_API_SUFFIX]):
            raise EgressBlockedError(
                f"Google credentials are only sent to *.{GOOGLE_API_SUFFIX}, not {host}"
            )
        return
    if settings is None:
        from app.core.config import get_settings
        settings = get_settings()
    allowed = list(getattr(settings, "service_identity_allowed_hosts", None) or [])
    if not host_matches(host, allowed):
        raise EgressBlockedError(
            f"the service identity token is only sent to SERVICE_IDENTITY_ALLOWED_HOSTS "
            f"({', '.join(allowed) or 'none configured'}), not {host}"
        )


async def definition_url_error(kind: str | None, base_url: str | None) -> str | None:
    """Why a data source's ``base_url`` can never be reached, or ``None``.

    Save-time counterpart of :class:`GuardedTransport` (which still checks every
    request): a definition aimed at the metadata server or a private address
    the egress policy refuses is rejected when it is created or updated, not
    only when it first runs. A host that does not resolve (yet) or a templated
    URL is left to the request-time check.
    """
    if (kind or "http") not in ("http", "graphql") or not (base_url or "").strip():
        return None
    if "{" in base_url:
        return None
    try:
        await check_url(base_url.strip())
    except EgressBlockedError as exc:
        return f"base_url refused by the egress policy: {exc}"
    except Exception:  # noqa: BLE001 - unresolvable / malformed: request time decides
        return None
    return None
