"""Agent identity as the clients send it (acp-web-proxy: agent pods and runners).

The vectors below were produced by acp-web-proxy's ``DeviceKey.proof``
(src/broker.ts); they pin the wire format both sides must agree on.
"""
from __future__ import annotations

import pytest

from app.infrastructure.auth import agent_identity as ai

IAT = 1765360000
JWK = {"kty": "EC", "crv": "P-256", "x": "kulrsmeUxljS1nozVGpnnqvBWB5tLMriWh0AeVPaacI", "y": "VuWo6vG5m78sE-lkGe12io2mHNuSzzjyfJiXhYxVEqc"}
THUMBPRINT = '1tJ0SA5SndJ_bMoZKyG6uHAdPKrUnED1WT2R8SyIqbQ'
# POST https://carrier.example/mcp/proxy/github, grant "GRANT-TOKEN"
MCP_PROOF = (
    'eyJ0eXAiOiJjYXJyaWVyLXByb29mK2p3dCIsImFsZyI6IkVTMjU2IiwiandrIjp7Imt0eSI6IkVDIiwiY3J2IjoiUC0yNTYiLCJ4'
    'Ijoia3VscnNtZVV4bGpTMW5velZHcG5ucXZCV0I1dExNcmlXaDBBZVZQYWFjSSIsInkiOiJWdVdvNnZHNW03OHNFLWxrR2UxMmlv'
    'Mm1ITnVTenpqeWZKaVhoWXhWRXFjIn19.eyJodG0iOiJQT1NUIiwiaHR1IjoiaHR0cHM6Ly9jYXJyaWVyLmV4YW1wbGUvbWNwL3B'
    'yb3h5L2dpdGh1YiIsImlhdCI6MTc2NTM2MDAwMCwianRpIjoidmVjdG9yLTEiLCJhdGgiOiI0bjMyc1pMREZuUnBGWUEzRE5WcG9'
    'QUFYxRzlOZ1oteVZ0dm02MElQQk00In0.nEGuP8egj0UYN6LBKD6XOfBhJx_vlcEe-4yOhM4UC1s8QR-uVBUMbHepHaVDqmotyHp'
    'aADZVwIjOsTchuAQKZA'
)
# POST https://carrier.example/llm-proxy/anthropic/v1/messages?beta=true, grant "GRANT-TOKEN"
LLM_PROOF = (
    'eyJ0eXAiOiJjYXJyaWVyLXByb29mK2p3dCIsImFsZyI6IkVTMjU2IiwiandrIjp7Imt0eSI6IkVDIiwiY3J2IjoiUC0yNTYiLCJ4'
    'Ijoia3VscnNtZVV4bGpTMW5velZHcG5ucXZCV0I1dExNcmlXaDBBZVZQYWFjSSIsInkiOiJWdVdvNnZHNW03OHNFLWxrR2UxMmlv'
    'Mm1ITnVTenpqeWZKaVhoWXhWRXFjIn19.eyJodG0iOiJQT1NUIiwiaHR1IjoiaHR0cHM6Ly9jYXJyaWVyLmV4YW1wbGUvbGxtLXB'
    'yb3h5L2FudGhyb3BpYy92MS9tZXNzYWdlcyIsImlhdCI6MTc2NTM2MDAwMCwianRpIjoidmVjdG9yLTIiLCJhdGgiOiI0bjMyc1p'
    'MREZuUnBGWUEzRE5WcG9QUFYxRzlOZ1oteVZ0dm02MElQQk00In0.71IbZBc1WPnaOvrgtXFNpEFXm2acP2pWkC4tvkD8au_aiwB'
    'gdx_s-sPe99x2OfVrF5oGogiV8J8V0QHD63NR-Q'
)
# PUT https://carrier.example/api/v1/acp/runners/self/device-key, runner token "rnr-1.secret"
PUT_PROOF = (
    'eyJ0eXAiOiJjYXJyaWVyLXByb29mK2p3dCIsImFsZyI6IkVTMjU2IiwiandrIjp7Imt0eSI6IkVDIiwiY3J2IjoiUC0yNTYiLCJ4'
    'Ijoia3VscnNtZVV4bGpTMW5velZHcG5ucXZCV0I1dExNcmlXaDBBZVZQYWFjSSIsInkiOiJWdVdvNnZHNW03OHNFLWxrR2UxMmlv'
    'Mm1ITnVTenpqeWZKaVhoWXhWRXFjIn19.eyJodG0iOiJQVVQiLCJodHUiOiJodHRwczovL2NhcnJpZXIuZXhhbXBsZS9hcGkvdjE'
    'vYWNwL3J1bm5lcnMvc2VsZi9kZXZpY2Uta2V5IiwiaWF0IjoxNzY1MzYwMDAwLCJqdGkiOiJ2ZWN0b3ItMyIsImF0aCI6Ii1QdjV'
    'SZ1B2S2lWeVJmS0RERFJGZVMwbml2Sm1jM3hack1lMXhZNkFzd2MifQ.THkN2Vhxv026MuGtBEhkIVnLDEiOGXKBOod-I2nyjLpL'
    '9xlu7yvXBGQEsD6Xliz95qNQrC9n9zgP9xiL3-5fCw'
)


def _verify(proof: str, token: str, method: str, url: str, replay=None) -> str:
    return ai.verify_runner_proof(proof, token, {THUMBPRINT}, method=method, url=url, max_age=300,
                                  replay=replay or ai.ProofReplayCache(), now=IAT + 1)


def test_client_jwk_thumbprint_matches():
    assert ai.jwk_thumbprint(ai.normalize_public_jwk(JWK)) == THUMBPRINT


def test_client_proofs_verify():
    assert _verify(MCP_PROOF, "GRANT-TOKEN", "POST", "https://carrier.example/mcp/proxy/github") == THUMBPRINT
    assert _verify(LLM_PROOF, "GRANT-TOKEN", "POST",
                   "https://carrier.example/llm-proxy/anthropic/v1/messages?beta=true") == THUMBPRINT
    assert _verify(PUT_PROOF, "rnr-1.secret", "PUT",
                   "https://carrier.example/api/v1/acp/runners/self/device-key") == THUMBPRINT


@pytest.mark.parametrize("token,method,url,error", [
    ("OTHER", "POST", "https://carrier.example/mcp/proxy/github", "another grant"),
    ("GRANT-TOKEN", "GET", "https://carrier.example/mcp/proxy/github", "another method"),
    ("GRANT-TOKEN", "POST", "http://carrier.example/mcp/proxy/github", "another URL"),
    ("GRANT-TOKEN", "POST", "https://carrier.example/mcp/proxy/jira", "another URL"),
])
def test_client_proof_is_bound(token, method, url, error):
    with pytest.raises(ai.IdentityError, match=error):
        _verify(MCP_PROOF, token, method, url)


def test_client_proof_replay_and_age():
    replay = ai.ProofReplayCache()
    _verify(MCP_PROOF, "GRANT-TOKEN", "POST", "https://carrier.example/mcp/proxy/github", replay)
    with pytest.raises(ai.IdentityError, match="replayed"):
        _verify(MCP_PROOF, "GRANT-TOKEN", "POST", "https://carrier.example/mcp/proxy/github", replay)
    with pytest.raises(ai.IdentityError, match="stale"):
        ai.verify_runner_proof(MCP_PROOF, "GRANT-TOKEN", {THUMBPRINT}, method="POST",
                               url="https://carrier.example/mcp/proxy/github", max_age=300,
                               replay=ai.ProofReplayCache(), now=IAT + 3600)


def _scope(headers: dict[str, str], scheme: str = "http") -> dict:
    return {"type": "http", "scheme": scheme, "root_path": "", "path": "/llm-proxy/anthropic/v1/messages",
            "headers": [(k.encode(), v.encode()) for k, v in headers.items()]}


def test_request_url_uses_the_forwarded_scheme_and_host():
    # Behind the ingress the backend sees plain HTTP; the client signed the https URL.
    assert ai.request_url(_scope({"host": "carrier.internal:8000", "x-forwarded-proto": "https",
                                  "x-forwarded-host": "carrier.example"})) == \
        "https://carrier.example/llm-proxy/anthropic/v1/messages"
    assert ai.request_url(_scope({"host": "carrier.example", "x-forwarded-proto": "https, http"})) == \
        "https://carrier.example/llm-proxy/anthropic/v1/messages"
    assert ai.request_url(_scope({"host": "svc:8000"})) == "http://svc:8000/llm-proxy/anthropic/v1/messages"
