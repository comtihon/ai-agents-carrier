from __future__ import annotations

import hashlib
import logging
from datetime import datetime, timedelta, timezone

import httpx
import jwt
from jwt.algorithms import RSAAlgorithm

logger = logging.getLogger(__name__)

# Userinfo response TTL before re-validating with the provider
_USERINFO_CACHE_TTL = timedelta(minutes=5)


class AuthError(Exception):
    def __init__(self, message: str = "Unauthenticated"):
        self.message = message
        super().__init__(message)


class AuthService:
    def __init__(
        self,
        jwks_url: str,
        issuer: str | None = None,
        algorithms: list[str] | None = None,
        audience: str | list[str] | None = None,
        userinfo_url: str | None = None,
        userinfo_claims: bool = False,
    ):
        self.jwks_url = jwks_url
        self.issuer = issuer
        self.algorithms = algorithms or ["RS256"]
        # Accepted audiences: a JWT passes when its "aud" holds any one of them.
        # A string may list several, comma-separated (OAUTH_AUDIENCE), e.g. the
        # issuer for this backend's own clients plus the Zitadel project id carried
        # by user tokens forwarded from another service.
        if isinstance(audience, str):
            audience = audience.split(",")
        self.audience: list[str] | None = [a.strip() for a in audience or [] if a.strip()] or None
        self._kid_cache: dict[str, dict] = {}
        self._last_updated: datetime | None = None

        # Cache for opaque-token userinfo responses: {token_hash: (claims, expires_at)}
        self._userinfo_cache: dict[str, tuple[dict, datetime]] = {}

        # The userinfo URL: configured (OAUTH_USERINFO_URL), else derived from
        # the issuer the Zitadel way (<issuer>/oidc/v1/userinfo).
        self._userinfo_url: str | None = (userinfo_url or "").strip() or (
            issuer.rstrip("/") + "/oidc/v1/userinfo" if issuer else None
        )
        # Add userinfo claims to validated JWTs (OAUTH_USERINFO_CLAIMS).
        self.userinfo_claims = bool(userinfo_claims)
        self._enrich_cache: dict[str, tuple[dict, datetime]] = {}

    # ── JWKS helpers ─────────────────────────────────────────────────────────

    async def _fetch_jwks(self) -> None:
        async with httpx.AsyncClient() as client:
            response = await client.get(self.jwks_url)
        if response.status_code != 200:
            logger.error("JWKS endpoint returned status %d", response.status_code)
            raise AuthError("Failed to fetch JWKS")
        for key in response.json()["keys"]:
            self._kid_cache[key["kid"]] = key
        self._last_updated = datetime.now(timezone.utc)

    async def _get_public_key(self, kid: str):
        if (
            self._last_updated is None
            or self._last_updated + timedelta(days=1) < datetime.now(timezone.utc)
        ):
            await self._fetch_jwks()

        key = self._kid_cache.get(kid)
        if not key:
            await self._fetch_jwks()
            key = self._kid_cache.get(kid)
            if not key:
                raise AuthError(f"No matching key found for KID: {kid}")

        return RSAAlgorithm.from_jwk(key)

    # ── Opaque-token fallback ─────────────────────────────────────────────────

    async def _validate_via_userinfo(self, token: str) -> dict:
        """Validate an opaque (non-JWT) token by calling the OIDC userinfo endpoint.

        Zitadel issues opaque access tokens by default when no API audience
        scope is requested.  The userinfo endpoint accepts them and returns
        user claims, effectively acting as token introspection.
        """
        if not self._userinfo_url:
            raise AuthError("Token is not a JWT and userinfo URL cannot be derived (issuer not set)")

        # Short-lived cache keyed on a hash of the token
        cache_key = hashlib.sha256(token.encode()).hexdigest()[:24]
        now = datetime.now(timezone.utc)
        if cache_key in self._userinfo_cache:
            claims, expires_at = self._userinfo_cache[cache_key]
            if now < expires_at:
                return claims

        async with httpx.AsyncClient(timeout=5.0) as client:
            resp = await client.get(
                self._userinfo_url,
                headers={"Authorization": f"Bearer {token}"},
            )

        if resp.status_code in (401, 403):
            raise AuthError("Token rejected by userinfo endpoint")
        if resp.status_code != 200:
            raise AuthError(f"Userinfo endpoint returned unexpected status {resp.status_code}")

        claims = resp.json()
        self._userinfo_cache[cache_key] = (claims, now + _USERINFO_CACHE_TTL)
        logger.debug("Validated opaque token via userinfo for sub=%s", claims.get("sub", "?"))
        return claims

    # ── Main entry point ──────────────────────────────────────────────────────

    async def validate_token(self, token: str) -> dict:
        # An inbound Authorization header is latin-1 decoded, so any header byte
        # >= 0x80 becomes a non-ASCII character.  Such a token can never be a
        # valid credential, and putting it in the *outbound* userinfo
        # Authorization header makes httpx raise UnicodeEncodeError while
        # ascii-encoding it — an unauthenticated 500 (plus a logged traceback)
        # instead of a 401.  Reject it here, before any outbound call, so every
        # caller of validate_token keeps turning it into a clean 401.
        if not token.isascii():
            raise AuthError("Invalid token: non-ASCII characters in bearer token")
        # An empty / whitespace-only token (``Authorization: Bearer ``) is no
        # credential either; sent on to userinfo it does not come back as a clean
        # 401/403, so the caller used to answer 500.  Reject it up front too.
        if not token.strip():
            raise AuthError("Invalid token: empty bearer token")

        # Fast path: try standard JWT validation
        try:
            header = jwt.get_unverified_header(token)
        except jwt.DecodeError:
            # Not a JWT — Zitadel issued an opaque access token.
            # Fall back to userinfo endpoint introspection.
            logger.debug("Token is not a JWT; falling back to userinfo introspection")
            return await self._validate_via_userinfo(token)

        kid = header.get("kid")
        if not kid:
            raise AuthError("KID not found in token header")

        public_key = await self._get_public_key(kid)

        decode_kwargs: dict = {
            "algorithms": self.algorithms,
            "options": {"verify_aud": self.audience is not None},
        }
        if self.issuer:
            decode_kwargs["issuer"] = self.issuer
        if self.audience:
            decode_kwargs["audience"] = self.audience

        try:
            claims = jwt.decode(token, public_key, **decode_kwargs)
        except jwt.ExpiredSignatureError:
            raise AuthError("Token has expired")
        except jwt.InvalidTokenError as e:
            raise AuthError(f"Invalid token: {e}")
        if self.userinfo_claims:
            claims = await self._with_userinfo(token, claims)
        return claims

    # Claims a userinfo response may never set or replace on a validated JWT:
    # they are what the signature vouches for.
    _PROTECTED_CLAIMS = frozenset({"iss", "sub", "aud", "azp", "exp", "nbf", "iat", "jti", "client_id", "scope", "scp"})

    async def _with_userinfo(self, token: str, claims: dict) -> dict:
        """*claims* plus the userinfo claims it lacks (groups, email, name...).

        Only for an already validated token. Never replaces a claim the token
        carries, and refuses a response for another subject. A failed call is
        logged and leaves the token's own claims: enrichment can only add
        information, never authenticate.
        """
        if not self._userinfo_url:
            return claims
        cache_key = hashlib.sha256(token.encode()).hexdigest()[:24]
        now = datetime.now(timezone.utc)
        cached = self._enrich_cache.get(cache_key)
        if cached is not None and now < cached[1]:
            extra = cached[0]
        else:
            try:
                async with httpx.AsyncClient(timeout=5.0) as client:
                    resp = await client.get(self._userinfo_url, headers={"Authorization": f"Bearer {token}"})
                if resp.status_code != 200:
                    logger.warning("userinfo enrichment: status %d; using the token's claims", resp.status_code)
                    return claims
                body = resp.json()
            except Exception as exc:  # noqa: BLE001
                logger.warning("userinfo enrichment failed (%s); using the token's claims", type(exc).__name__)
                return claims
            if not isinstance(body, dict) or (body.get("sub") and body.get("sub") != claims.get("sub")):
                logger.warning("userinfo enrichment: response is not about the token's subject; ignored")
                return claims
            extra = {k: v for k, v in body.items() if k not in self._PROTECTED_CLAIMS}
            if len(self._enrich_cache) > 1024:
                self._enrich_cache = {k: v for k, v in self._enrich_cache.items() if now < v[1]}
            self._enrich_cache[cache_key] = (extra, now + _USERINFO_CACHE_TTL)
        return {**extra, **claims}
