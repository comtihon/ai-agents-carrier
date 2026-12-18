"""Definition repositories: settings, credentials, syncing, webhooks and write-back.

See docs/definition-repos.md. Every public method here assumes the caller is a
super admin (the routes and tools check it); the sync itself runs as no one.
"""

from __future__ import annotations

import hashlib
import hmac
import logging
import re
import secrets
import uuid
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any, Awaitable, Callable, Literal

from pydantic import BaseModel, Field, ValidationError, field_validator

from app.application.definition_repos import parser, sync
from app.domain.models.definition_repo import (
    MAX_POLL_S,
    MIN_POLL_S,
    DefinitionRepo,
    ItemKind,
    ItemSource,
    RepoAuth,
    RepoProblem,
    RepoStatus,
    RunnerKey,
)
from app.infrastructure.git.client import (
    GitAuth,
    GitError,
    GitPushRejected,
    GitSession,
    check_ref,
    parse_url,
    resolve_target,
)

logger = logging.getLogger(__name__)

WEBHOOK_MIN_INTERVAL_S = 10.0
_PATH_RE = re.compile(r"^[A-Za-z0-9._/-]{0,200}$")
_SHA_RE = re.compile(r"^[0-9a-f]{40}$|^[0-9a-f]{64}$")


class RepoError(Exception):
    """A request the caller has to fix; ``status_code`` maps it to HTTP."""

    def __init__(self, message: str, status_code: int = 422) -> None:
        super().__init__(message)
        self.status_code = status_code


# ── request bodies ───────────────────────────────────────────────────────────


class SecretInput(BaseModel):
    """A secret as given by a caller: exactly one of the three."""

    value: str | None = None
    secret_ref: str | None = None
    from_config: str | None = None


class AuthInput(BaseModel):
    kind: Literal["none", "token", "ssh"] = "none"
    username: str | None = Field(default=None, max_length=200)
    # None: keep the stored secret (update) / none (create).
    token: SecretInput | None = None
    private_key: SecretInput | None = None
    known_hosts: str | None = Field(default=None, max_length=20000)


class RepoInput(BaseModel):
    id: str | None = None
    name: str = Field(default="", max_length=120)
    url: str = Field(max_length=500)
    ref: str = "main"
    path: str = ""
    mode: Literal["read_only", "read_write"] = "read_only"
    visibility: Literal["public", "team", "private"] = "public"
    team_id: str | None = None
    owner_id: str | None = None
    trusted: bool = False
    prune: bool = True
    enabled: bool = True
    poll_interval_s: int = Field(default=300, ge=MIN_POLL_S, le=MAX_POLL_S)
    auth: AuthInput = Field(default_factory=AuthInput)

    @field_validator("path")
    @classmethod
    def _path(cls, value: str) -> str:
        value = (value or "").strip().strip("/")
        if not _PATH_RE.match(value) or any(part in ("", ".", "..") for part in value.split("/") if value):
            raise ValueError("path: a relative folder inside the repository, without '..'")
        return value


# ── the service ──────────────────────────────────────────────────────────────


@dataclass
class Author:
    id: str | None
    name: str


class DefinitionRepoService:
    def __init__(
        self,
        backend: Any,
        settings: Any,
        stores: Callable[[], sync.Stores],
        *,
        team_exists: Callable[[str], Awaitable[bool]] | None = None,
        codec: Any = None,
    ) -> None:
        from app.infrastructure.integration_settings import SecretCodec

        self.backend = backend
        self.settings = settings
        self._stores = stores
        self._team_exists = team_exists
        self.codec = codec or SecretCodec("definition-repo", settings, kms_setting="definition_repo_secret_kms_key")
        self.holder = uuid.uuid4().hex

    # ── presentation ─────────────────────────────────────────────────────

    def webhook_path(self, repo_id: str) -> str:
        return f"{self.settings.api_prefix}/webhooks/definition-repos/{repo_id}"

    def present(self, repo: DefinitionRepo) -> dict[str, Any]:
        """The API view: no secret, only whether each is set."""
        from app.infrastructure.integration_settings import secret_kind

        auth = repo.auth
        return {
            "id": repo.id, "name": repo.name, "url": repo.url, "ref": repo.ref, "path": repo.path,
            "mode": repo.mode, "visibility": repo.visibility, "team_id": repo.team_id,
            "owner_id": repo.owner_id, "owner_name": repo.owner_name, "trusted": repo.trusted,
            "prune": repo.prune, "enabled": repo.enabled, "poll_interval_s": repo.poll_interval_s,
            "auth": {
                "kind": auth.kind, "username": auth.username, "known_hosts": auth.known_hosts,
                "token_set": bool(auth.token), "token_kind": secret_kind(auth.token) or _ref_kind(auth.token),
                "private_key_set": bool(auth.private_key),
                "private_key_kind": secret_kind(auth.private_key) or _ref_kind(auth.private_key),
            },
            "webhook_url": self.webhook_path(repo.id),
            "webhook_secret_set": bool(repo.webhook_secret),
            "status": repo.status.model_dump(mode="json"),
            "runners": [{"name": k.name, "runner_id": k.runner_id, "thumbprint": k.thumbprint} for k in repo.runner_keys],
            "created_by": repo.created_by,
            "created_at": repo.created_at.isoformat() if repo.created_at else None,
            "updated_at": repo.updated_at.isoformat() if repo.updated_at else None,
        }

    async def list(self) -> list[DefinitionRepo]:
        return await self.backend.list()

    async def get(self, repo_id: str) -> DefinitionRepo:
        repo = await self.backend.get(repo_id)
        if repo is None:
            raise RepoError(f"definition repository '{repo_id}' not found", 404)
        return repo

    # ── settings ─────────────────────────────────────────────────────────

    async def _validate(self, body: RepoInput) -> None:
        try:
            target = parse_url(body.url)
            ref = body.ref.strip()
            if not _SHA_RE.match(ref):
                check_ref(ref)
        except GitError as exc:
            raise RepoError(str(exc)) from None
        if body.mode == "read_write" and _SHA_RE.match(body.ref.strip()):
            raise RepoError("a read-write repository must follow a branch, not a commit")
        if body.visibility == "team":
            if not body.team_id:
                raise RepoError("visibility 'team' needs team_id")
            if self._team_exists is not None and not await self._team_exists(body.team_id):
                raise RepoError(f"team '{body.team_id}' not found")
        if body.auth.kind == "token" and target.scheme != "https":
            raise RepoError("token authentication needs an https:// URL")
        if body.auth.kind == "ssh":
            if target.scheme != "ssh":
                raise RepoError("SSH authentication needs an ssh:// or git@host:path URL")
            if not (body.auth.known_hosts or "").strip():
                raise RepoError("SSH needs known_hosts: the server's host key line(s), e.g. from `ssh-keyscan <host>`")
        if target.scheme == "ssh" and body.auth.kind != "ssh":
            raise RepoError("an SSH URL needs SSH authentication (a deploy key and known_hosts)")

    async def _protect(self, repo_id: str, field: str, given: SecretInput, url: str) -> dict[str, Any]:
        from app.infrastructure.integration_settings import IntegrationConfigError, check_ref_binding

        label = f"{repo_id}:{field}"
        filled = [k for k in ("value", "secret_ref", "from_config") if (getattr(given, k) or "").strip()]
        if len(filled) != 1:
            raise RepoError(f"{field.replace('_', ' ')}: give exactly one of value, secret_ref or from_config")
        try:
            if given.from_config:
                name = given.from_config.strip()
                check_ref_binding(name, _binding_url(url), self.settings)
                if name not in self.settings.get_forwardable_config():
                    raise RepoError(f"{field}: backend config key '{name}' is not set (it must end in _TOKEN, _SECRET, _API_KEY …)")
                return {"from_config": name}
            if given.secret_ref:
                return await self.codec.protect(label, {"secret_ref": given.secret_ref}, _binding_url(url))
            return await self.codec.protect(label, {"value": given.value}, _binding_url(url))
        except IntegrationConfigError as exc:
            raise RepoError(str(exc), getattr(exc, "status_code", 422)) from None

    async def _reveal(self, repo: DefinitionRepo, field: str, stored: dict[str, Any] | None) -> str:
        from app.infrastructure.integration_settings import IntegrationSecretError, mask

        if not stored:
            return ""
        if stored.get("from_config"):
            value = (self.settings.get_forwardable_config().get(stored["from_config"]) or "").strip()
            if not value:
                raise RepoError(f"{field}: backend config key '{stored['from_config']}' is not set", 502)
            mask(value)
            return value
        try:
            return await self.codec.reveal(f"{repo.id}:{field}", stored, _binding_url(repo.url))
        except IntegrationSecretError as exc:
            raise RepoError(str(exc), 502) from None

    async def _auth_for(self, repo: DefinitionRepo) -> GitAuth:
        a = repo.auth
        if a.kind == "token":
            return GitAuth(kind="token", username=a.username, token=await self._reveal(repo, "token", a.token))
        if a.kind == "ssh":
            return GitAuth(kind="ssh", private_key=await self._reveal(repo, "private_key", a.private_key),
                           known_hosts=a.known_hosts)
        return GitAuth()

    async def _auth(self, repo_id: str, body: RepoInput, current: RepoAuth | None, url_changed: bool) -> RepoAuth:
        a = body.auth
        out = RepoAuth(kind=a.kind, username=(a.username or None) if a.kind == "token" else None,
                       known_hosts=(a.known_hosts or "").strip() or None if a.kind == "ssh" else None)
        for field, needed in (("token", a.kind == "token"), ("private_key", a.kind == "ssh")):
            if not needed:
                continue
            given: SecretInput | None = getattr(a, field)
            if given is not None:
                setattr(out, field, await self._protect(repo_id, field, given, body.url))
                continue
            stored = getattr(current, field, None) if current is not None and current.kind == a.kind else None
            if stored and stored.get("secret_enc") and url_changed:
                raise RepoError(f"the host changed: enter the {field.replace('_', ' ')} again (it is bound to the old host)")
            if not stored:
                raise RepoError(f"{field.replace('_', ' ')} is required for {a.kind} authentication")
            setattr(out, field, stored)
        return out

    async def _new_webhook_secret(self, repo_id: str, url: str) -> tuple[dict[str, Any] | None, str | None]:
        """A fresh secret: KMS ciphertext when a key is configured, else derived
        from WEBHOOK_SECRET with a stored nonce; neither → no webhook."""
        value = secrets.token_urlsafe(32)
        if self.codec.kms_key():
            stored = await self._protect(repo_id, "webhook_secret", SecretInput(value=value), url)
            return stored, value
        if self.settings.webhook_secret:
            nonce = secrets.token_hex(16)
            return {"derived": nonce}, self._derive(repo_id, nonce)
        return None, None

    def _derive(self, repo_id: str, nonce: str) -> str:
        key = (self.settings.webhook_secret or "").encode()
        return hmac.new(key, f"definition-repo:{repo_id}:{nonce}".encode(), hashlib.sha256).hexdigest()

    async def _webhook_secret(self, repo: DefinitionRepo) -> str | None:
        stored = repo.webhook_secret or {}
        if stored.get("derived"):
            return self._derive(repo.id, stored["derived"]) if self.settings.webhook_secret else None
        if stored.get("secret_enc"):
            return await self._reveal(repo, "webhook_secret", stored)
        return None

    async def create(self, body: RepoInput, author: Author) -> tuple[DefinitionRepo, str | None]:
        if not body.id:
            raise RepoError("id is required")
        await self._validate(body)
        now = datetime.now(timezone.utc)
        repo = DefinitionRepo(
            id=body.id, name=body.name or body.id, url=body.url.strip(), ref=body.ref.strip(), path=body.path,
            mode=body.mode, visibility=body.visibility, team_id=body.team_id if body.visibility == "team" else None,
            owner_id=(body.owner_id or author.id) if body.visibility == "private" else None,
            owner_name=(author.name if not body.owner_id or body.owner_id == author.id else None)
            if body.visibility == "private" else None,
            trusted=body.trusted, prune=body.prune, enabled=body.enabled, poll_interval_s=body.poll_interval_s,
            auth=await self._auth(body.id, body, None, False),
            created_by=author.id, created_at=now, updated_at=now,
        )
        if repo.visibility == "private" and not repo.owner_id:
            raise RepoError("visibility 'private' needs owner_id (no signed-in user to default to)")
        repo.webhook_secret, secret = await self._new_webhook_secret(repo.id, repo.url)
        if not await self.backend.create(repo):
            raise RepoError(f"definition repository '{repo.id}' already exists", 409)
        logger.info("definition repo %s added (%s, %s, trusted=%s)", repo.id, repo.url, repo.mode, repo.trusted)
        return repo, secret

    async def update(self, repo_id: str, body: RepoInput) -> DefinitionRepo:
        current = await self.get(repo_id)
        await self._validate(body)
        url_changed = parse_url(body.url).host != parse_url(current.url).host
        repo = current.model_copy(update={
            "name": body.name or current.name, "url": body.url.strip(), "ref": body.ref.strip(), "path": body.path,
            "mode": body.mode, "visibility": body.visibility,
            "team_id": body.team_id if body.visibility == "team" else None,
            "owner_id": (body.owner_id or current.owner_id) if body.visibility == "private" else None,
            "owner_name": current.owner_name if body.visibility == "private" and (body.owner_id or current.owner_id) == current.owner_id else None,
            "trusted": body.trusted, "prune": body.prune, "enabled": body.enabled,
            "poll_interval_s": body.poll_interval_s,
            "auth": await self._auth(repo_id, body, current.auth, url_changed),
            "updated_at": datetime.now(timezone.utc),
        })
        if repo.visibility == "private" and not repo.owner_id:
            raise RepoError("visibility 'private' needs owner_id")
        if url_changed and (current.webhook_secret or {}).get("secret_enc"):
            repo.webhook_secret = None  # bound to the old host; rotate to get a new one
        await self.backend.save(repo)
        return repo

    async def rotate_webhook_secret(self, repo_id: str) -> str:
        repo = await self.get(repo_id)
        stored, secret = await self._new_webhook_secret(repo.id, repo.url)
        if secret is None:
            raise RepoError("webhooks need a KMS key (DEFINITION_REPO_SECRET_KMS_KEY / INTEGRATION_SECRET_KMS_KEY) "
                            "or WEBHOOK_SECRET to be configured", 409)
        repo.webhook_secret = stored
        await self.backend.save(repo)
        return secret

    async def delete(self, repo_id: str, *, keep_items: bool) -> list[str]:
        repo = await self.get(repo_id)
        if not await self.backend.claim_sync(repo_id, self.holder, self._lease_s()):
            raise RepoError("the repository is syncing; try again in a moment", 409)
        try:
            changed = await sync.remove_all(repo, self._stores(), keep_items=keep_items)
            await self.backend.delete(repo_id)
        finally:
            await self.backend.release_sync(repo_id, self.holder)
        logger.info("definition repo %s removed (%d items %s)", repo_id, len(changed), "detached" if keep_items else "deleted")
        return changed

    # ── syncing ──────────────────────────────────────────────────────────

    def _lease_s(self) -> float:
        return float(self.settings.definition_repo_git_timeout_s) * 3 + 60

    def _session(self, repo: DefinitionRepo, auth: GitAuth, pinned: str | None) -> GitSession:
        return GitSession(parse_url(repo.url), auth, pinned_ip=pinned,
                          timeout_s=float(self.settings.definition_repo_git_timeout_s))

    async def _open(self, repo: DefinitionRepo) -> GitSession:
        target = parse_url(repo.url)
        pinned = await resolve_target(target, self.settings.definition_repo_private_hosts or [])
        return self._session(repo, await self._auth_for(repo), pinned)

    async def sync(self, repo_id: str, *, force: bool = True) -> RepoStatus:
        """Fetch and apply; returns the new status. ``force`` False skips an
        unchanged commit whose settings have not changed since the last sync."""
        repo = await self.get(repo_id)
        if not await self.backend.claim_sync(repo_id, self.holder, self._lease_s()):
            return repo.status
        status = repo.status.model_copy(deep=True)
        try:
            status.state = "syncing"
            await self.backend.set_status(repo_id, status)
            session = await self._open(repo)
            async with session as s:
                commit = await s.fetch(repo.ref)
                unchanged = (
                    not force and repo.status.state == "ok" and repo.status.commit == commit
                    and repo.status.synced_at is not None
                    and (repo.updated_at is None or repo.updated_at <= repo.status.synced_at)
                )
                if unchanged:
                    status = repo.status.model_copy(update={"synced_at": datetime.now(timezone.utc)})
                    await self.backend.set_status(repo_id, status)
                    return status
                snap, fetch_problems = await s.snapshot(
                    commit, repo.path, max_files=parser.MAX_FILES, max_file_bytes=parser.MAX_FILE_BYTES,
                    max_total_bytes=parser.MAX_TOTAL_BYTES, suffixes=parser.SUFFIXES,
                )
            parsed = parser.parse_snapshot(repo, snap.contents, {e.path: e.blob for e in snap.entries})
            parsed.problems[:0] = fetch_problems
            outcome = await sync.apply(repo, commit, parsed, self._stores())
            status = RepoStatus(
                state="ok", commit=commit, synced_at=datetime.now(timezone.utc), counts=outcome.counts,
                problems=[RepoProblem(path=p, error=e) for p, e in outcome.problems][:200],
            )
            await self.backend.set_status(repo_id, status, outcome.runner_keys)
            if outcome.changed:
                logger.info("definition repo %s synced at %s: %s", repo_id, commit[:12], ", ".join(outcome.changed[:50]))
            return status
        except (GitError, RepoError) as exc:
            status = status.model_copy(update={"state": "error", "error": str(exc), "synced_at": datetime.now(timezone.utc)})
            await self.backend.set_status(repo_id, status)
            logger.warning("definition repo %s: sync failed: %s", repo_id, exc)
            return status
        except Exception as exc:
            status = status.model_copy(update={"state": "error", "error": f"internal error ({type(exc).__name__})",
                                               "synced_at": datetime.now(timezone.utc)})
            await self.backend.set_status(repo_id, status)
            logger.exception("definition repo %s: sync failed", repo_id)
            return status
        finally:
            await self.backend.release_sync(repo_id, self.holder)

    async def tick(self) -> None:
        """The system schedule: sync every enabled repository that is due."""
        now = datetime.now(timezone.utc)
        for repo in await self.backend.list():
            last = repo.status.synced_at
            if not repo.enabled or (last is not None and (now - last).total_seconds() < repo.poll_interval_s):
                continue
            await self.sync(repo.id, force=False)

    # ── webhooks ─────────────────────────────────────────────────────────

    async def webhook(self, repo_id: str, headers: dict[str, str], body: bytes) -> bool:
        """Verify a push notification; ``True`` when a sync should start."""
        repo = await self.backend.get(repo_id)
        secret = await self._webhook_secret(repo) if repo is not None else None
        if repo is None or not secret or not verify_signature(secret, headers, body):
            raise RepoError("invalid webhook signature", 401)
        if not repo.enabled:
            return False
        return await self.backend.note_webhook(repo_id, WEBHOOK_MIN_INTERVAL_S)

    # ── runners ──────────────────────────────────────────────────────────

    async def runner_key(self, thumbprint: str) -> tuple[DefinitionRepo, RunnerKey] | None:
        """The enabled, trusted repository that pre-authorises this device key."""
        for repo in await self.backend.list():
            if not (repo.enabled and repo.trusted):
                continue
            for key in repo.runner_keys:
                if hmac.compare_digest(key.thumbprint, thumbprint):
                    return repo, key
        return None

    # ── edits of synced items ────────────────────────────────────────────

    async def write_back(self, kind: ItemKind, existing: Any, new: Any | None, author: Author) -> ItemSource | None:
        """An edit (``new``) or deletion (``None``) of an item from a repository.

        Returns the item's new source; ``None`` when its repository is gone
        (the item is then an ordinary one). Raises :class:`RepoError` when the
        change is not allowed or git refuses it.
        """
        src: ItemSource = existing.source
        repo = await self.backend.get(src.repo_id)
        if repo is None:
            return None
        what = f"{kind} '{existing.id}'"
        if repo.mode != "read_write" or kind not in ("agent", "workflow"):
            raise RepoError(
                f"{what} is managed by repository '{repo.name or repo.id}' (read-only): duplicate it to customise it"
                if kind in ("agent", "workflow") else
                f"{what} is managed by repository '{repo.name or repo.id}': change it in git", 403)
        if not await self.backend.claim_sync(repo.id, self.holder, self._lease_s()):
            raise RepoError(f"repository '{repo.name or repo.id}' is syncing; try again in a moment", 409)
        try:
            session = await self._open(repo)
            async with session as s:
                head = await s.fetch(repo.ref)
                blob = await s.blob_of(head, src.path)
                if blob != src.blob:
                    raise RepoError(
                        f"{src.path} changed in git since the last sync: sync repository '{repo.name or repo.id}' "
                        "and edit again", 409)
                action = "delete" if new is None else "update"
                content = None if new is None else parser.render(kind, new, src.path)
                message = (f"carrier: {action} {kind} {existing.id}\n\n"
                           f"Changed in carrier by {author.name}.\n\nCarrier-User: {author.id or 'unknown'}\n")
                commit = await s.commit_change(head, src.path, content, message=message,
                                               author_name=author.name[:100] or "carrier user",
                                               author_email=self.settings.definition_repo_commit_email)
                await s.push(commit, repo.ref)
                new_blob = "" if new is None else (await s.blob_of(commit, src.path) or "")
        except GitPushRejected as exc:
            raise RepoError(f"repository '{repo.name or repo.id}' refused the change: {exc}", 502) from None
        except GitError as exc:
            raise RepoError(f"repository '{repo.name or repo.id}': {exc}", 502) from None
        finally:
            await self.backend.release_sync(repo.id, self.holder)
        logger.info("definition repo %s: %s %s written back as %s", repo.id, kind, existing.id, commit[:12])
        return repo.source(src.path, commit, new_blob)


def _ref_kind(stored: dict[str, Any] | None) -> str | None:
    return "from_config" if stored and stored.get("from_config") else None


def _binding_url(url: str) -> str:
    """An http(s) URL with the repository's host, for host binding and AAD."""
    target = parse_url(url)
    return f"https://{target.host}/"


def verify_signature(secret: str, headers: dict[str, str], body: bytes) -> bool:
    h = {k.lower(): v for k, v in headers.items()}
    expected = "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
    for name in ("x-hub-signature-256", "x-hub-signature"):
        given = h.get(name)
        if given and hmac.compare_digest(given.strip().encode(), expected.encode()):
            return True
    token = h.get("x-gitlab-token")
    return bool(token) and hmac.compare_digest(token.encode(), secret.encode())


def parse_input(data: Any) -> RepoInput:
    try:
        return RepoInput.model_validate(data)
    except ValidationError as exc:
        first = exc.errors()[0]
        loc = ".".join(str(p) for p in first.get("loc", ()))
        raise RepoError(f"{loc}: {first.get('msg')}" if loc else str(first.get("msg"))) from None
