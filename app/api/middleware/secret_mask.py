"""Mask the backend's own secret values out of every HTTP response body.

The last line of defence behind the masking done where data is stored: a run
document written before masking existed, an error string that quotes a
connection URI, an MCP tool result -- whatever a route hands back, a value the
backend holds as a secret leaves as ``****``.

Only textual bodies are touched (JSON, text, event streams, NDJSON, CSV), and
only when they are not content-encoded. A body sent in one piece is masked
whole and its ``content-length`` corrected; a streamed body is masked chunk by
chunk and sent without a length.
"""
from __future__ import annotations

from typing import Any

from starlette.types import ASGIApp, Message, Receive, Scope, Send

from app.infrastructure.net.secret_mask import get_secret_masker

_TEXTUAL = (
    "application/json", "text/", "application/x-ndjson", "application/ndjson",
    "application/jsonl", "application/problem+json", "application/javascript",
    "application/xml", "application/x-yaml", "application/yaml",
)


def _is_textual(headers: list[tuple[bytes, bytes]]) -> bool:
    ctype = b""
    for k, v in headers:
        lk = k.lower()
        if lk == b"content-encoding" and v.strip().lower() not in (b"", b"identity"):
            return False
        if lk == b"content-type":
            ctype = v.lower()
    if not ctype:
        return False
    text = ctype.decode("latin-1")
    return any(text.startswith(t) or t in text for t in _TEXTUAL)


class SecretMaskingMiddleware:
    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope.get("type") != "http" or scope.get("method") == "HEAD":
            await self.app(scope, receive, send)
            return

        masker = get_secret_masker()
        held: dict[str, Any] = {"start": None, "active": False, "started": False}

        async def _send(message: Message) -> None:
            mtype = message.get("type")
            if mtype == "http.response.start":
                headers = list(message.get("headers") or [])
                if _is_textual(headers):
                    held["start"] = message
                    held["active"] = True
                    return
                await send(message)
                return
            if mtype == "http.response.body" and held["active"]:
                body = message.get("body", b"") or b""
                more = bool(message.get("more_body", False))
                if not held["started"]:
                    start = held["start"]
                    # A streamed body with a promised length (a file download)
                    # is masked length-preserving and keeps its headers.
                    held["fixed_length"] = more and any(
                        k.lower() == b"content-length" for k, _ in (start.get("headers") or [])
                    )
                masked = (
                    masker.mask_bytes(body, preserve_length=bool(held.get("fixed_length")))
                    if body else body
                )
                if not held["started"]:
                    if held["fixed_length"] or (not more and masked is body):
                        # Nothing to correct: headers stand as they are.
                        await send(start)
                    else:
                        headers = [
                            (k, v) for k, v in (start.get("headers") or [])
                            if k.lower() != b"content-length"
                        ]
                        if not more:
                            headers.append((b"content-length", str(len(masked)).encode()))
                        await send({**start, "headers": headers})
                    held["started"] = True
                await send({**message, "body": masked})
                return
            await send(message)

        await self.app(scope, receive, _send)
