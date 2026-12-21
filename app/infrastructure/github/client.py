"""GitHub REST calls of the GitHub integration, behind three protocols.

* :class:`GitHubAppApi` — the App itself, authenticated with the App JWT:
  ``GET /app``, its installations and their repositories. Used by the
  connection test and the installation flow.
* :class:`GitHubManifestApi` — the one unauthenticated call of the App
  manifest flow: exchange its ``code`` for the new App's credentials.
* :class:`GitHubClient` — what carrier does *in* one installation, with a
  short-lived installation token: read pull requests, commits and checks;
  list open pull requests; merge, comment, label, create a branch and a
  pull request.

Tokens come from :class:`~app.infrastructure.integrations.github_app.GitHubAppTokenProvider`
(cached until five minutes before expiry, registered with the secret masker)
and are never logged; neither are response bodies, beyond GitHub's short
``message`` field of a refused call.
"""
from __future__ import annotations

from typing import Any, Protocol

import httpx

from app.infrastructure.integrations.github_app import GitHubAppTokenProvider

API_VERSION = "2022-11-28"
_MAX_PAGES = 10


class GitHubApiError(RuntimeError):
    def __init__(self, message: str, status_code: int | None = None) -> None:
        super().__init__(message)
        self.status_code = status_code


class GitHubAppApi(Protocol):
    async def get_app(self) -> dict[str, Any]: ...

    async def list_installations(self) -> list[dict[str, Any]]: ...

    async def get_installation(self, installation_id: int | str) -> dict[str, Any]: ...

    async def list_installation_repositories(self, installation_id: int | str) -> list[str]: ...


class GitHubManifestApi(Protocol):
    """Turns a manifest flow's temporary ``code`` into the new App's
    credentials. No authentication: the code (one hour, single use) is it."""

    async def convert_manifest(self, code: str) -> dict[str, Any]: ...


class GitHubClient(Protocol):
    """Actions in one installation. *repo* is ``owner/name``."""

    async def get_pull(self, repo: str, number: int) -> dict[str, Any]: ...

    async def get_commit(self, repo: str, sha: str) -> dict[str, Any]: ...

    async def list_check_runs(self, repo: str, sha: str) -> list[dict[str, Any]]: ...

    async def combined_status(self, repo: str, sha: str, *, page: int = 1) -> dict[str, Any]: ...

    async def merge_pull(self, repo: str, number: int, *, sha: str, method: str = "squash") -> dict[str, Any]: ...

    async def get_issue(self, repo: str, number: int) -> dict[str, Any]: ...

    async def comment(self, repo: str, number: int, body: str) -> dict[str, Any]: ...

    async def add_labels(self, repo: str, number: int, labels: list[str]) -> list[dict[str, Any]]: ...

    async def remove_label(self, repo: str, number: int, label: str) -> bool: ...

    async def list_pulls(self, repo: str, *, state: str = "open", base: str | None = None) -> list[dict[str, Any]]: ...

    async def branch_sha(self, repo: str, branch: str) -> str: ...

    async def create_branch(self, repo: str, branch: str, sha: str) -> dict[str, Any]: ...

    async def create_pull(
        self, repo: str, *, title: str, head: str, base: str, body: str = "", draft: bool = False,
    ) -> dict[str, Any]: ...


def _headers(token: str) -> dict[str, str]:
    return {
        "Authorization": f"Bearer {token}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": API_VERSION,
    }


def _error(resp: httpx.Response, what: str) -> GitHubApiError:
    message = ""
    try:
        data = resp.json()
        if isinstance(data, dict):
            message = str(data.get("message") or "")[:200]
    except ValueError:
        pass
    suffix = f": {message}" if message else ""
    return GitHubApiError(f"GitHub {what} failed: HTTP {resp.status_code}{suffix}", resp.status_code)


def _check_repo(repo: str) -> str:
    owner, _, name = (repo or "").partition("/")
    if not owner or not name or "/" in name or ".." in repo:
        raise GitHubApiError(f"not an owner/name repository: {repo!r}")
    return repo


class _Rest:
    def __init__(self, provider: GitHubAppTokenProvider, timeout_seconds: float = 15.0) -> None:
        self._provider = provider
        self._timeout = timeout_seconds

    async def _send(
        self, method: str, path: str, token: str, what: str, body: Any = None, params: dict | None = None,
    ) -> httpx.Response:
        client, owned = self._provider.http_client()
        try:
            return await client.request(
                method, f"{self._provider.api_url}{path}", headers=_headers(token),
                json=body, params=params, timeout=self._timeout,
            )
        except (httpx.ConnectError, httpx.ConnectTimeout) as exc:
            raise GitHubApiError(f"GitHub {what} failed: {type(exc).__name__}") from exc
        finally:
            if owned:
                await client.aclose()


class GitHubAppRestApi(_Rest):
    """:class:`GitHubAppApi` over REST with the App JWT."""

    async def _app(self, path: str, what: str, params: dict | None = None) -> Any:
        resp = await self._send("GET", path, await self._provider.app_jwt(), what, params=params)
        if resp.status_code != 200:
            raise _error(resp, what)
        return resp.json()

    async def get_app(self) -> dict[str, Any]:
        return await self._app("/app", "GET /app")

    async def list_installations(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for page in range(1, _MAX_PAGES + 1):
            batch = await self._app("/app/installations", "listing installations", {"per_page": 100, "page": page})
            out.extend(batch)
            if len(batch) < 100:
                break
        return out

    async def get_installation(self, installation_id: int | str) -> dict[str, Any]:
        return await self._app(f"/app/installations/{int(installation_id)}", "reading the installation")

    async def list_installation_repositories(self, installation_id: int | str) -> list[str]:
        token = await self._provider.installation_token(installation_id=str(int(installation_id)))
        what = "listing the installation's repositories"
        names: list[str] = []
        for page in range(1, _MAX_PAGES + 1):
            resp = await self._send(
                "GET", "/installation/repositories", token, what, params={"per_page": 100, "page": page},
            )
            if resp.status_code != 200:
                raise _error(resp, what)
            batch = resp.json().get("repositories") or []
            names.extend(str(r.get("full_name")) for r in batch if r.get("full_name"))
            if len(batch) < 100:
                break
        return sorted(names)


class GitHubRestClient(_Rest):
    """:class:`GitHubClient` over REST with one installation's tokens.

    A 401 drops the cached token and retries once with a fresh one.
    """

    def __init__(self, provider: GitHubAppTokenProvider, installation_id: int | str, timeout_seconds: float = 15.0) -> None:
        super().__init__(provider, timeout_seconds)
        self.installation_id = str(int(installation_id))

    async def _call(self, method: str, path: str, what: str, body: Any = None, params: dict | None = None,
                    ok: tuple[int, ...] = (200,)) -> Any:
        resp = None
        for attempt in range(2):
            token = await self._provider.installation_token(installation_id=self.installation_id)
            resp = await self._send(method, path, token, what, body, params)
            if resp.status_code != 401 or attempt:
                break
            self._provider.invalidate(installation_id=self.installation_id)
        assert resp is not None
        if resp.status_code not in ok:
            raise _error(resp, what)
        return resp.json() if resp.content else {}

    async def get_pull(self, repo: str, number: int) -> dict[str, Any]:
        return await self._call("GET", f"/repos/{_check_repo(repo)}/pulls/{int(number)}", "reading the pull request")

    async def get_commit(self, repo: str, sha: str) -> dict[str, Any]:
        return await self._call("GET", f"/repos/{_check_repo(repo)}/commits/{sha}", "reading the commit")

    async def list_check_runs(self, repo: str, sha: str) -> list[dict[str, Any]]:
        runs: list[dict[str, Any]] = []
        for page in range(1, _MAX_PAGES + 1):
            data = await self._call(
                "GET", f"/repos/{_check_repo(repo)}/commits/{sha}/check-runs", "listing check runs",
                params={"per_page": 100, "page": page, "filter": "latest"},
            )
            batch = data.get("check_runs") or []
            runs.extend(batch)
            if len(batch) < 100:
                break
        return runs

    async def combined_status(self, repo: str, sha: str, *, page: int = 1) -> dict[str, Any]:
        return await self._call(
            "GET", f"/repos/{_check_repo(repo)}/commits/{sha}/status", "reading the commit status",
            params={"per_page": 100, "page": int(page)},
        )

    async def merge_pull(self, repo: str, number: int, *, sha: str, method: str = "squash") -> dict[str, Any]:
        # ``sha``: GitHub refuses the merge if the head moved since it was checked.
        return await self._call(
            "PUT", f"/repos/{_check_repo(repo)}/pulls/{int(number)}/merge", "merging the pull request",
            body={"sha": sha, "merge_method": method},
        )

    async def get_issue(self, repo: str, number: int) -> dict[str, Any]:
        return await self._call("GET", f"/repos/{_check_repo(repo)}/issues/{int(number)}", "reading the issue")

    async def comment(self, repo: str, number: int, body: str) -> dict[str, Any]:
        return await self._call(
            "POST", f"/repos/{_check_repo(repo)}/issues/{int(number)}/comments", "commenting",
            body={"body": body}, ok=(201,),
        )

    async def add_labels(self, repo: str, number: int, labels: list[str]) -> list[dict[str, Any]]:
        return await self._call(
            "POST", f"/repos/{_check_repo(repo)}/issues/{int(number)}/labels", "adding labels",
            body={"labels": list(labels)},
        )

    async def remove_label(self, repo: str, number: int, label: str) -> bool:
        """Remove one label; ``False`` when the issue did not carry it."""
        from urllib.parse import quote

        try:
            await self._call(
                "DELETE", f"/repos/{_check_repo(repo)}/issues/{int(number)}/labels/{quote(label, safe='')}",
                "removing a label",
            )
        except GitHubApiError as exc:
            if exc.status_code == 404:
                return False
            raise
        return True

    async def list_pulls(self, repo: str, *, state: str = "open", base: str | None = None) -> list[dict[str, Any]]:
        pulls: list[dict[str, Any]] = []
        params: dict[str, Any] = {"state": state, "per_page": 100}
        if base:
            params["base"] = base
        for page in range(1, _MAX_PAGES + 1):
            batch = await self._call(
                "GET", f"/repos/{_check_repo(repo)}/pulls", "listing pull requests", params={**params, "page": page},
            )
            pulls.extend(batch or [])
            if len(batch or []) < 100:
                break
        return pulls

    async def branch_sha(self, repo: str, branch: str) -> str:
        data = await self._call("GET", f"/repos/{_check_repo(repo)}/git/ref/heads/{branch}", "reading the branch")
        return str((data.get("object") or {}).get("sha") or "")

    async def create_branch(self, repo: str, branch: str, sha: str) -> dict[str, Any]:
        return await self._call(
            "POST", f"/repos/{_check_repo(repo)}/git/refs", "creating the branch",
            body={"ref": f"refs/heads/{branch}", "sha": sha}, ok=(201,),
        )

    async def create_pull(
        self, repo: str, *, title: str, head: str, base: str, body: str = "", draft: bool = False,
    ) -> dict[str, Any]:
        return await self._call(
            "POST", f"/repos/{_check_repo(repo)}/pulls", "creating the pull request",
            body={"title": title, "head": head, "base": base, "body": body, "draft": draft}, ok=(201,),
        )


class GitHubManifestRestApi:
    """:class:`GitHubManifestApi` over REST: ``POST /app-manifests/{code}/conversions``.

    The answer holds the App's private key, webhook secret and client
    secret; nothing of it is logged, and a refusal reports only GitHub's
    short ``message``.
    """

    def __init__(self, api_url: str, timeout_seconds: float = 15.0, http: httpx.AsyncClient | None = None) -> None:
        self._api_url = api_url.rstrip("/")
        self._timeout = timeout_seconds
        self._http = http

    async def convert_manifest(self, code: str) -> dict[str, Any]:
        code = (code or "").strip()
        if not code or len(code) > 200 or not all(c.isascii() and (c.isalnum() or c in "-_") for c in code):
            raise GitHubApiError("not a GitHub manifest code")
        client = self._http or httpx.AsyncClient(timeout=self._timeout)
        try:
            resp = await client.post(
                f"{self._api_url}/app-manifests/{code}/conversions",
                headers={"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": API_VERSION},
            )
        finally:
            if self._http is None:
                await client.aclose()
        if resp.status_code != 201:
            raise _error(resp, "converting the App manifest code")
        data = resp.json()
        if not isinstance(data, dict):
            raise GitHubApiError("GitHub converting the App manifest code: unexpected answer")
        return data


async def user_sees_installation(cfg: Any, code: str, installation_id: int, http: httpx.AsyncClient | None = None) -> bool:
    """Whether the user who just installed the App can see *installation_id*.

    Used by the setup callback when the App has OAuth credentials ("Request
    user authorization during installation"): the ``code`` GitHub appended
    is exchanged for a user token, which lists the installations that user
    can access. The user token is used for this one check and dropped.
    """
    client = http or httpx.AsyncClient(timeout=15)
    try:
        resp = await client.post(
            f"{cfg.web_url}/login/oauth/access_token",
            data={"client_id": cfg.client_id, "client_secret": cfg.client_secret, "code": code},
            headers={"Accept": "application/json"},
        )
        user_token = (resp.json() or {}).get("access_token") if resp.status_code == 200 else None
        if not user_token:
            return False
        for page in range(1, _MAX_PAGES + 1):
            listed = await client.get(
                f"{cfg.api_url}/user/installations", headers=_headers(user_token),
                params={"per_page": 100, "page": page},
            )
            if listed.status_code != 200:
                return False
            batch = listed.json().get("installations") or []
            if any(int(i.get("id") or 0) == int(installation_id) for i in batch):
                return True
            if len(batch) < 100:
                return False
        return False
    finally:
        if http is None:
            await client.aclose()
