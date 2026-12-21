"""Fakes shared by the GitHub integration tests: GitHub itself (App API and
installation client, behind the integration's protocols) and a KMS."""
from __future__ import annotations

import json
from typing import Any

from app.core.config import Settings
from app.infrastructure.github.client import GitHubApiError
from app.infrastructure.github.integration import GitHubIntegration
from app.infrastructure.persistence.github_installation_backend import InMemoryInstallationStore
from app.infrastructure.integration_settings import InMemoryIntegrationSettingsStore
from app.infrastructure.persistence.claims import InMemoryClaimStore

KMS = "projects/p/locations/l/keyRings/r/cryptoKeys/k"
KMS_VERSION = "projects/p/locations/l/keyRings/r/cryptoKeys/github-app/cryptoKeyVersions/1"
WEBHOOK_SECRET = "gh-webhook-secret-value"
CLIENT_SECRET = "gh-client-secret-value"


def fake_kms():
    async def encrypt(key: str, data: bytes, aad: bytes) -> bytes:
        return json.dumps({"k": key, "aad": aad.decode(), "d": data[::-1].decode()}).encode()

    async def decrypt(key: str, data: bytes, aad: bytes) -> bytes:
        blob = json.loads(data)
        if blob["k"] != key or blob["aad"] != aad.decode():
            raise PermissionError("bad aad")
        return blob["d"][::-1].encode()

    return encrypt, decrypt


def settings(**kw) -> Settings:
    base = dict(
        mcp_datasources_enabled=False, GITHUB_APP_ID="", GITHUB_APP_KMS_KEY_VERSION="", GITHUB_APP_PRIVATE_KEY="",
        GITHUB_APP_WEBHOOK_SECRET="", GITHUB_APP_CLIENT_SECRET="", GITHUB_APP_SLUG="",
    )
    base.update(kw)
    return Settings(**base)


class FakeAppApi:
    def __init__(self, installs: dict[int, dict[str, Any]] | None = None, repos: dict[int, list[str]] | None = None,
                 status: int | None = None) -> None:
        self.installs = installs if installs is not None else {
            42: {"id": 42, "account": {"login": "acme", "type": "Organization"},
                 "repository_selection": "selected", "html_url": "https://github.com/organizations/acme/settings/installations/42"},
        }
        self.repos = repos if repos is not None else {42: ["acme/api", "acme/web"]}
        self.status = status

    def _fail(self) -> None:
        if self.status:
            raise GitHubApiError(f"GitHub GET /app failed: HTTP {self.status}", self.status)

    async def get_app(self) -> dict[str, Any]:
        self._fail()
        return {"slug": "carrier-test", "name": "carrier test"}

    async def list_installations(self) -> list[dict[str, Any]]:
        self._fail()
        return list(self.installs.values())

    async def get_installation(self, installation_id) -> dict[str, Any]:
        inst = self.installs.get(int(installation_id))
        if inst is None:
            raise GitHubApiError("GitHub reading the installation failed: HTTP 404", 404)
        return inst

    async def list_installation_repositories(self, installation_id) -> list[str]:
        return list(self.repos.get(int(installation_id), []))


def pull(number=7, *, author="dependabot[bot]", base="staging", head="dependabot/uv/httpx-0.28.1",
         sha="abc123", title="Bump httpx from 0.28.0 to 0.28.1", state="open", draft=False, mergeable=True):
    return {
        "number": number, "title": title, "state": state, "draft": draft, "merged": False, "mergeable": mergeable,
        "html_url": f"https://github.com/acme/api/pull/{number}", "user": {"login": author},
        "base": {"ref": base}, "head": {"ref": head, "sha": sha}, "labels": [{"name": "dependencies"}],
    }


GREEN = [{"name": "cloud-build", "status": "completed", "conclusion": "success"}]
NO_STATUS = {"state": "pending", "total_count": 0, "statuses": []}


class FakeClient:
    """An installation's repositories, as far as the routing code looks."""

    def __init__(self, prs=None, commits=None, check_runs=None, statuses=None) -> None:
        self.prs: dict[tuple[str, int], dict] = prs or {("acme/api", 7): pull()}
        self.commits: dict[str, str] = commits or {}
        self.check_runs: dict[str, list] = check_runs if check_runs is not None else {"abc123": list(GREEN)}
        self.statuses: dict[str, dict] = statuses or {}
        self.merged: list[tuple] = []
        self.comments: list[tuple] = []
        self.labelled: list[tuple] = []
        self.unlabelled: list[tuple] = []

    async def get_pull(self, repo, number):
        try:
            return dict(self.prs[(repo, int(number))])
        except KeyError:
            raise GitHubApiError("GitHub reading the pull request failed: HTTP 404", 404) from None

    async def get_commit(self, repo, sha):
        return {"sha": sha, "commit": {"message": self.commits.get(sha, "Bump something")}}

    async def list_check_runs(self, repo, sha):
        return list(self.check_runs.get(sha, []))

    async def combined_status(self, repo, sha, *, page=1):
        full = dict(self.statuses.get(sha, NO_STATUS))
        full["statuses"] = list(full.get("statuses") or [])[(page - 1) * 100: page * 100]
        return full

    async def merge_pull(self, repo, number, *, sha, method="squash"):
        self.merged.append((repo, number, sha, method))
        return {"merged": True}

    async def get_issue(self, repo, number):
        return {"number": int(number), "title": "An issue", "state": "open", "labels": [],
                "html_url": f"https://github.com/{repo}/issues/{number}"}

    async def comment(self, repo, number, body):
        self.comments.append((repo, number, body))
        return {"id": len(self.comments), "html_url": f"https://github.com/{repo}/issues/{number}#c"}

    async def add_labels(self, repo, number, labels):
        self.labelled.append((repo, number, list(labels)))
        return [{"name": n} for n in labels]

    async def remove_label(self, repo, number, label):
        self.unlabelled.append((repo, number, label))
        return True

    async def list_pulls(self, repo, *, state="open", base=None):
        return [dict(p) for (r, _), p in sorted(self.prs.items()) if r == repo and p.get("state", "open") == state
                and (base is None or (p.get("base") or {}).get("ref") == base)]

    async def branch_sha(self, repo, branch):
        return "base-sha"

    async def create_branch(self, repo, branch, sha):
        return {}

    async def create_pull(self, repo, *, title, head, base, body="", draft=False):
        return {"number": 99}


def integration(cfg_settings=None, *, app_api=None, client=None, clock=None, **kw):
    """A GitHubIntegration over in-memory stores and fake GitHub/KMS."""
    enc, dec = fake_kms()
    app_api = app_api or FakeAppApi()
    client = client or FakeClient()
    extra = {"clock": clock} if clock else {}
    integ = GitHubIntegration(
        cfg_settings or settings(GITHUB_SECRET_KMS_KEY=KMS),
        InMemoryIntegrationSettingsStore(),
        installations=InMemoryInstallationStore(),
        policy_store=InMemoryIntegrationSettingsStore(),
        claims=InMemoryClaimStore(),
        encrypt=enc, decrypt=dec,
        app_api_factory=lambda cfg, provider: app_api,
        client_factory=lambda cfg, inst: client,
        **extra, **kw,
    )
    return integ, app_api, client


async def configured(**kw):
    """An integration configured in the UI (KMS-held App key), with
    installation 42 connected."""
    integ, app_api, client = integration(**kw)
    await integ.save({
        "app_id": "1234", "app_slug": "carrier-test", "kms_key_version": KMS_VERSION,
        "webhook_secret": {"value": WEBHOOK_SECRET},
    }, actor="admin@example.com")
    await integ.installations.upsert(42, {"account": "acme", "repository_selection": "selected",
                                          "repositories": ["acme/api"], "suspended": False})
    return integ, app_api, client
