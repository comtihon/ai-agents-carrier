"""Keep a stored data source secret on the host it was entered for.

A bearer/basic/header secret is stored with the data source. Without a binding,
anyone allowed to edit (or try) the source could point ``base_url`` at their
own server and the executor would send the secret there. So:

* on save, the backend records ``auth.bound_host`` -- the host of ``base_url``
  when a new secret is entered, the stored binding when the secret is reused;
* definitions read from storage without a binding (written before this
  existed) are bound to the host they were stored with;
* the executor refuses to send a secret to any other host.

The caller can never choose ``bound_host``: every save overwrites it.
"""
from __future__ import annotations

from typing import Any

import httpx

from app.infrastructure.net.egress import EgressBlockedError

SECRET_FIELDS: dict[str, tuple[str, ...]] = {
    "bearer": ("token",),
    "basic": ("username", "password"),
    "header": ("header_name", "value"),
    "query": ("param_name", "value"),
}


def url_host(url: str | None) -> str:
    try:
        return (httpx.URL(str(url or "")).host or "").lower()
    except Exception:  # noqa: BLE001 — an unparsable URL binds to nothing
        return ""


def _auth_dict(auth: Any) -> dict[str, Any] | None:
    if auth is None:
        return None
    if isinstance(auth, dict):
        return auth
    dump = getattr(auth, "model_dump", None)
    return dump() if dump else None


def has_secret(auth: Any) -> bool:
    data = _auth_dict(auth)
    return bool(data) and data.get("type") in SECRET_FIELDS


def same_secret(a: Any, b: Any) -> bool:
    da, db = _auth_dict(a), _auth_dict(b)
    if not da or not db or da.get("type") != db.get("type"):
        return False
    fields = SECRET_FIELDS.get(da.get("type", ""), ())
    # A stored reference / ciphertext counts as the secret too.
    fields = fields + ("from_config", "secret_ref", "secret_enc")
    return bool(fields) and all(da.get(f) == db.get(f) for f in fields)


def bind_on_save(new_defn: Any, stored_defn: Any | None) -> Any:
    """Return *new_defn* with ``auth.bound_host`` set by the rules above."""
    auth = getattr(new_defn, "auth", None)
    if not has_secret(auth):
        return new_defn
    stored_auth = getattr(stored_defn, "auth", None) if stored_defn is not None else None
    if stored_defn is not None and same_secret(auth, stored_auth):
        bound = getattr(stored_auth, "bound_host", None) or url_host(stored_defn.base_url)
    else:
        bound = url_host(new_defn.base_url)
    new_auth = auth.model_copy(update={"bound_host": bound})
    return new_defn.model_copy(update={"auth": new_auth})


def bind_legacy_doc(data: dict[str, Any]) -> dict[str, Any]:
    """Bind a stored document that predates bound_host to its stored host."""
    auth = data.get("auth")
    if isinstance(auth, dict) and auth.get("type") in SECRET_FIELDS and not auth.get("bound_host"):
        data["auth"] = {**auth, "bound_host": url_host(data.get("base_url"))}
    return data


def check_secret_target(auth: Any, url: str) -> None:
    """Refuse to send a stored secret to a host other than its binding."""
    if not has_secret(auth):
        return
    bound = (_auth_dict(auth) or {}).get("bound_host")
    if not bound:
        return  # never saved: the caller typed the secret in themselves
    host = url_host(url)
    if host != bound.lower():
        raise EgressBlockedError(
            f"this data source's credential was entered for {bound}; it is not sent "
            f"to {host or 'an unparsable URL'}. Enter the credential again to use it "
            "with the new address."
        )
