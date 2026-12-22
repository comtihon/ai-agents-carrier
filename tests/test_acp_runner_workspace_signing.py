"""Exercise workspace URL signing through the installed Storage SDK."""
from __future__ import annotations

from urllib.parse import parse_qs, urlsplit

import pytest
import requests
from google.api_core.client_options import ClientOptions
from google.auth.compute_engine.credentials import Credentials
from google.auth.transport.requests import Request
from google.cloud import storage

from app.steps.acp_runner_workspace import _sign_urls


def test_workspace_iam_signing_uses_storage_client_universe(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    email = "workspace@example.iam.gserviceaccount.com"
    universe = "example.invalid"
    credentials = Credentials(service_account_email=email, universe_domain=universe)
    client = storage.Client(
        project="carrier-test",
        credentials=credentials,
        client_options=ClientOptions(universe_domain=universe),
    )
    iam_requests: list[tuple[str, str]] = []

    def refresh(self: Credentials, request: Request) -> None:
        self.token = "unit-test-token"

    def request(
        session: requests.Session, method: str, url: str, **kwargs: object
    ) -> requests.Response:
        iam_requests.append((method, url))
        response = requests.Response()
        response.status_code = 200
        response._content = b'{"signedBlob": "c2ln"}'
        return response

    monkeypatch.setattr(Credentials, "refresh", refresh)
    monkeypatch.setattr(storage, "Client", lambda: client)
    monkeypatch.setattr(requests.Session, "request", request)

    get_url, put_url = _sign_urls("workspace-bucket", "run/workspace.tar.gz", 60)

    iam_url = f"https://iamcredentials.{universe}/v1/projects/-/serviceAccounts/{email}:signBlob?alt=json"
    assert iam_requests == [("POST", iam_url), ("POST", iam_url)]
    for url, headers in ((get_url, ["host"]), (put_url, ["content-type;host"])):
        parsed = urlsplit(url)
        assert parsed.netloc == f"storage.{universe}"
        assert parsed.path == "/workspace-bucket/run/workspace.tar.gz"
        query = parse_qs(parsed.query)
        assert query["X-Goog-Algorithm"] == ["GOOG4-RSA-SHA256"]
        assert query["X-Goog-SignedHeaders"] == headers
