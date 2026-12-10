"""Stateless, HMAC-signed grants for the agent callback routes.

An HTTP-protocol agent server (``client/agent_server``) reports back to carrier
through ``/api/v1/runs/{run_id}/agent/{output,question,input,progress}``. Those
routes sit outside user authentication: the agent holds no user credential.
Before this grant existed the run id in the path was the only thing a caller
had to know.

Carrier now mints one grant per agent step, at spawn time
(``app.steps.agent_executor``), and hands it to the agent inside its
``agent_config`` (``callback_grant``). The agent sends it as
``Authorization: Bearer <grant>`` on every callback, and
``app.api.routes.agent_callbacks`` checks it: the run in the path must be the
run in the grant, the callback kind must be one the grant allows, and the
caller must be the pod the grant is bound to (``cnf``, checked by
``app.infrastructure.auth.agent_identity.check_sender``).

The token shape is the one the data source (``dsg1``) and shared memory
(``brg1``) grants use, under its own prefix (``cbg1``) so none of them can be
presented as another. Verification fails closed: no key, bad signature,
malformed payload, unknown version or a missing/elapsed expiry all yield
``None``.
"""
from __future__ import annotations

import logging
import time
from typing import Any

from pydantic import BaseModel, Field

from app.infrastructure.auth._signed_token import looks_like, sign_payload, verify_payload

logger = logging.getLogger(__name__)

GRANT_PREFIX = "cbg1"

DEFAULT_TTL_SECONDS = 24 * 60 * 60

# Every callback an agent server makes. ``/agent/reply`` is not one of them: the
# frontend answers there, as an authenticated user.
CALLBACK_KINDS: tuple[str, ...] = ("output", "question", "input", "progress")


class CallbackGrant(BaseModel):
    """What one agent step may report back about one run."""

    version: int = 1
    run_id: str = ""
    step_id: str = ""
    # The step visit the grant was minted for (``<run>_<step>_<visit>``).
    scope: str = ""
    agent_id: str = ""
    kinds: list[str] = Field(default_factory=lambda: list(CALLBACK_KINDS))
    # The agent identity the grant is bound to, the same ``cnf`` broker grants
    # carry. Empty = unbound (a docker or local agent).
    cnf: dict[str, Any] = Field(default_factory=dict)
    # Unix seconds; 0 ("no expiry stated") is rejected by verification.
    expires_at: int = 0


def looks_like_callback_grant(token: str) -> bool:
    return looks_like(token, GRANT_PREFIX)


def mint_callback_grant(
    grant: CallbackGrant,
    signing_key: str | None,
    *,
    ttl_seconds: int | None = None,
    now: float | None = None,
) -> str | None:
    """Sign *grant* into a bearer token, or ``None`` when there is no key."""
    key = (signing_key or "").strip()
    if not key:
        logger.warning(
            "cannot mint an agent callback grant: no signing key is configured "
            "(CALLBACK_GRANT_SIGNING_KEY or DATASOURCE_GRANT_SIGNING_KEY); the agent "
            "will call back with its run id only"
        )
        return None
    payload = grant.model_copy()
    if not payload.expires_at:
        ttl = DEFAULT_TTL_SECONDS if ttl_seconds is None else max(1, int(ttl_seconds))
        payload.expires_at = int((now if now is not None else time.time()) + ttl)
    return sign_payload(GRANT_PREFIX, payload.model_dump(mode="json"), key)


def verify_callback_grant(
    token: str,
    signing_key: str | None,
    *,
    now: float | None = None,
) -> CallbackGrant | None:
    """Return the grant *token* carries, or ``None`` if it is not a valid one."""
    data = verify_payload(GRANT_PREFIX, token, signing_key, label="callback grant")
    if data is None:
        return None
    try:
        grant = CallbackGrant.model_validate(data)
    except Exception:  # noqa: BLE001
        logger.warning("callback grant rejected: payload does not match the schema")
        return None
    if grant.version != 1:
        logger.warning("callback grant rejected: unsupported version %r", grant.version)
        return None
    if not grant.expires_at or grant.expires_at <= int(now if now is not None else time.time()):
        logger.warning("callback grant rejected: missing or elapsed expiry (run '%s')", grant.run_id)
        return None
    return grant
