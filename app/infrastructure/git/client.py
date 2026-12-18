"""A hardened git client for definition repositories (docs/definition-repos.md).

Everything runs ``git`` as a child process with an argument list (never a
shell) in a private temporary directory, and reads the fetched commit with
plumbing commands only: no working tree is ever checked out, so a symlink,
a ``.gitattributes`` filter, a hook or a submodule in the repository can do
nothing. Write-back builds the new commit with plumbing too (hash-object,
an index file, write-tree, commit-tree) and pushes it.

Hardening, on every invocation:

* only the ``https`` and ``ssh`` protocols (``GIT_ALLOW_PROTOCOL``), no
  redirects, no credential helpers, no prompts, no system/global config, hooks
  pointed at an empty directory, fsck on received objects;
* the URL host is resolved and checked like any outbound request (loopback,
  private and link-local addresses refused unless the host is allowed in
  ``DEFINITION_REPO_PRIVATE_HOSTS``; metadata names and link-local always), and
  the connection is pinned to the checked address (``http.curloptResolve``,
  ssh ``HostName`` + ``HostKeyAlias``) so DNS cannot change between check and
  connect;
* an HTTPS token travels as an ``Authorization`` header set through
  ``GIT_CONFIG_*`` environment variables, never on the command line or in the
  URL; an SSH key is written to a 0600 file in the private directory and the
  server's host key must match the pinned ``known_hosts``;
* every command has a timeout and bounded output; error text is cut short and
  secrets are masked before it is shown.
"""

from __future__ import annotations

import asyncio
import base64
import logging
import os
import re
import shlex
import shutil
import stat
import tempfile
from dataclasses import dataclass, field
from typing import Iterable
from urllib.parse import urlsplit

logger = logging.getLogger(__name__)

# Tests widen this to "https:ssh:file" to use a local bare repository.
ALLOWED_PROTOCOLS = "https:ssh"
_SCP_RE = re.compile(r"^(?P<user>[A-Za-z0-9._-]+)@(?P<host>[A-Za-z0-9.-]+):(?P<path>[^\s]+)$")
_REF_RE = re.compile(r"^(?!-)(?!.*\.\.)(?!.*//)[A-Za-z0-9._/-]{1,200}$")
_SHA_RE = re.compile(r"^[0-9a-f]{40}$|^[0-9a-f]{64}$")
MAX_STDERR = 600


class GitError(Exception):
    """A git operation failed; the message is safe to show to an admin."""


class GitPushRejected(GitError):
    """The host refused the push (protected branch, no write access, not fast-forward)."""


@dataclass(frozen=True)
class GitTarget:
    """A parsed repository URL."""

    url: str
    scheme: str  # "https" | "ssh" | "file" (tests)
    host: str
    port: int | None


@dataclass
class GitAuth:
    """Resolved (plaintext) credentials, held only for the duration of one operation."""

    kind: str = "none"  # none | token | ssh
    username: str | None = None
    token: str | None = None
    private_key: str | None = None
    known_hosts: str | None = None

    def secrets(self) -> list[str]:
        return [s for s in (self.token, self.private_key) if s]


@dataclass
class TreeEntry:
    path: str
    mode: str
    blob: str
    size: int


@dataclass
class Snapshot:
    """One fetched commit, read without a working tree."""

    commit: str
    entries: list[TreeEntry] = field(default_factory=list)
    contents: dict[str, bytes] = field(default_factory=dict)


def parse_url(url: str) -> GitTarget:
    """Validate a repository URL; raise :class:`GitError` for anything else."""
    url = (url or "").strip()
    if not url or url.startswith("-") or any(c.isspace() or ord(c) < 32 for c in url):
        raise GitError("the repository URL is empty or contains spaces/control characters")
    m = _SCP_RE.match(url)
    if m:
        if m.group("path").startswith("-"):
            raise GitError("invalid repository path")
        return GitTarget(url=url, scheme="ssh", host=m.group("host").lower(), port=None)
    parts = urlsplit(url)
    scheme = parts.scheme.lower()
    allowed = ALLOWED_PROTOCOLS.split(":")
    if scheme not in allowed:
        raise GitError(f"URL scheme '{scheme or '?'}' is not allowed; use https:// or ssh://")
    if scheme == "file":
        return GitTarget(url=url, scheme="file", host="", port=None)
    if parts.password or (scheme == "https" and parts.username):
        raise GitError("put credentials in the repository's auth settings, not in the URL")
    if not parts.hostname:
        raise GitError("the repository URL has no host")
    if parts.query or parts.fragment:
        raise GitError("the repository URL may not have a query or fragment")
    return GitTarget(url=url, scheme=scheme, host=parts.hostname.lower(), port=parts.port)


def check_ref(ref: str) -> str:
    ref = (ref or "").strip()
    if not _REF_RE.match(ref) or ref.endswith((".lock", "/", ".")):
        raise GitError(f"invalid branch/tag '{ref}'")
    return ref


async def resolve_target(target: GitTarget, allowed_private: Iterable[str]) -> str | None:
    """Check the host like any outbound request; return the address to pin to."""
    if target.scheme == "file":
        return None
    from app.infrastructure.net.egress import EgressBlockedError, _check_host_name, _resolve, check_ip

    try:
        _check_host_name(target.host)
        port = target.port or (443 if target.scheme == "https" else 22)
        ips = await _resolve(target.host, port)
        for ip in ips:
            check_ip(ip, target.host, list(allowed_private))
    except EgressBlockedError as exc:
        raise GitError(str(exc).replace("EGRESS_ALLOWED_INTERNAL_HOSTS", "DEFINITION_REPO_PRIVATE_HOSTS")) from None
    except Exception as exc:  # noqa: BLE001 - resolution errors become a readable message
        raise GitError(f"cannot resolve {target.host}: {exc}") from None
    return str(ips[0])


class GitSession:
    """A private temporary git directory for one operation (fetch, or fetch + push)."""

    def __init__(self, target: GitTarget, auth: GitAuth, *, pinned_ip: str | None, timeout_s: float,
                 git_binary: str = "git") -> None:
        self.target = target
        self.auth = auth
        self.pinned_ip = pinned_ip
        self.timeout_s = timeout_s
        self.git = git_binary
        self.dir = tempfile.mkdtemp(prefix="carrier-repo-")
        os.chmod(self.dir, stat.S_IRWXU)
        self.gitdir = os.path.join(self.dir, "repo.git")
        self.hooks = os.path.join(self.dir, "no-hooks")
        os.mkdir(self.hooks)
        self.home = os.path.join(self.dir, "home")
        os.mkdir(self.home)

    async def __aenter__(self) -> "GitSession":
        await self._run(["init", "-q", "--bare", self.gitdir], in_repo=False)
        return self

    async def __aexit__(self, *exc: object) -> None:
        self.close()

    def close(self) -> None:
        shutil.rmtree(self.dir, ignore_errors=True)

    # ── environment ──────────────────────────────────────────────────────

    def _config(self) -> list[tuple[str, str]]:
        cfg = [
            ("core.hooksPath", self.hooks),
            ("core.fsmonitor", "false"),
            ("core.symlinks", "false"),
            ("credential.helper", ""),
            ("http.followRedirects", "false"),
            ("protocol.allow", "never"),
            *((f"protocol.{p}.allow", "always") for p in ALLOWED_PROTOCOLS.split(":")),
            ("transfer.fsckObjects", "true"),
            ("submodule.recurse", "false"),
            ("fetch.recurseSubmodules", "false"),
            ("commit.gpgSign", "false"),
            ("gc.auto", "0"),
        ]
        if self.target.scheme == "https" and self.pinned_ip:
            port = self.target.port or 443
            ip = f"[{self.pinned_ip}]" if ":" in self.pinned_ip else self.pinned_ip
            cfg.append(("http.curloptResolve", f"{self.target.host}:{port}:{ip}"))
        if self.auth.kind == "token" and self.auth.token:
            user = self.auth.username or "x-access-token"
            basic = base64.b64encode(f"{user}:{self.auth.token}".encode()).decode()
            cfg.append(("http.extraHeader", f"Authorization: Basic {basic}"))
        return cfg

    def _env(self) -> dict[str, str]:
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": self.home,
            "LC_ALL": "C",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_ASKPASS": "",
            "SSH_ASKPASS": "",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_ALLOW_PROTOCOL": ALLOWED_PROTOCOLS,
            "GIT_PROTOCOL_FROM_USER": "0",
            "GIT_LFS_SKIP_SMUDGE": "1",
        }
        if os.name == "nt":  # tests on Windows need these to start processes
            for key in ("SYSTEMROOT", "TEMP", "TMP", "USERPROFILE"):
                if key in os.environ:
                    env[key] = os.environ[key]
        cfg = self._config()
        env["GIT_CONFIG_COUNT"] = str(len(cfg))
        for i, (k, v) in enumerate(cfg):
            env[f"GIT_CONFIG_KEY_{i}"] = k
            env[f"GIT_CONFIG_VALUE_{i}"] = v
        if self.target.scheme == "ssh":
            env["GIT_SSH_COMMAND"] = self._ssh_command()
            env["GIT_SSH_VARIANT"] = "ssh"
        return env

    def _ssh_command(self) -> str:
        kh = os.path.join(self.dir, "known_hosts")
        with open(kh, "w", encoding="utf-8") as fh:
            fh.write((self.auth.known_hosts or "").strip() + "\n")
        args = [
            "ssh", "-F", os.devnull,
            "-o", "BatchMode=yes",
            "-o", "StrictHostKeyChecking=yes",
            "-o", f"UserKnownHostsFile={kh}",
            "-o", "GlobalKnownHostsFile=" + os.devnull,
            "-o", "IdentitiesOnly=yes",
            "-o", "ConnectTimeout=15",
            "-o", "ForwardAgent=no",
            "-o", "ClearAllForwardings=yes",
            "-o", "PermitLocalCommand=no",
            "-o", "UpdateHostKeys=no",
        ]
        if self.pinned_ip:
            args += ["-o", f"HostName={self.pinned_ip}", "-o", f"HostKeyAlias={self.target.host}"]
        if self.auth.kind == "ssh" and self.auth.private_key:
            key = os.path.join(self.dir, "id_key")
            fd = os.open(key, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(self.auth.private_key.strip() + "\n")
            args += ["-i", key]
        return " ".join(shlex.quote(a) for a in args)

    # ── running git ──────────────────────────────────────────────────────

    def _clean(self, text: str) -> str:
        for secret in self.auth.secrets():
            text = text.replace(secret, "********")
        text = re.sub(r"Authorization: Basic \S+", "Authorization: ********", text)
        text = text.strip()
        return text[:MAX_STDERR] + ("…" if len(text) > MAX_STDERR else "")

    async def _run(self, args: list[str], *, in_repo: bool = True, stdin: bytes | None = None,
                   max_out: int = 64 * 1024 * 1024, env_extra: dict[str, str] | None = None) -> bytes:
        cmd = [self.git] + (["--git-dir", self.gitdir] if in_repo else []) + args
        env = {**self._env(), **(env_extra or {})}
        try:
            proc = await asyncio.create_subprocess_exec(
                *cmd, cwd=self.dir, env=env,
                stdin=asyncio.subprocess.PIPE if stdin is not None else asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
            )
        except FileNotFoundError:
            raise GitError("git is not installed in this carrier image") from None
        try:
            out, err = await asyncio.wait_for(proc.communicate(stdin), timeout=self.timeout_s)
        except asyncio.TimeoutError:
            proc.kill()
            await proc.wait()
            raise GitError(f"git {args[0]} timed out after {int(self.timeout_s)}s") from None
        if proc.returncode != 0:
            message = self._clean(err.decode("utf-8", "replace")) or f"exit code {proc.returncode}"
            if args[0] == "push":
                raise GitPushRejected(f"git push failed: {message}")
            raise GitError(f"git {args[0]} failed: {message}")
        if len(out) > max_out:
            raise GitError(f"git {args[0]} returned more than {max_out} bytes")
        return out

    async def fetch(self, ref: str) -> str:
        """Fetch *ref* (branch, tag or full SHA), shallow; return the commit."""
        ref = ref.strip()
        refspec = f"{ref}:refs/carrier/fetched" if _SHA_RE.match(ref) else f"+{check_ref(ref)}:refs/carrier/fetched"
        await self._run(["fetch", "-q", "--depth", "1", "--no-tags", "--no-recurse-submodules",
                         "--no-write-fetch-head", "--", self.target.url, refspec])
        commit = (await self._run(["rev-parse", "--verify", "refs/carrier/fetched^{commit}"])).decode().strip()
        if not _SHA_RE.match(commit):
            raise GitError("could not read the fetched commit")
        return commit

    async def snapshot(self, commit: str, root: str, *, max_files: int, max_file_bytes: int,
                       max_total_bytes: int, suffixes: tuple[str, ...]) -> tuple[Snapshot, list[tuple[str, str]]]:
        """Regular files under *root* with one of *suffixes*; problems for the rest."""
        root = root.strip("/")
        spec = [root] if root else []
        raw = await self._run(["ls-tree", "-r", "-l", "-z", "--full-tree", commit, "--", *spec])
        snap = Snapshot(commit=commit)
        problems: list[tuple[str, str]] = []
        total = 0
        for rec in raw.split(b"\0"):
            if not rec:
                continue
            meta, _, path_b = rec.partition(b"\t")
            parts = meta.decode().split()
            if len(parts) < 4:
                continue
            mode, kind, blob, size = parts[0], parts[1], parts[2], parts[3]
            path = path_b.decode("utf-8", "replace")
            if not path.lower().endswith(suffixes):
                continue
            if kind != "blob" or mode not in ("100644", "100755"):
                problems.append((path, "not a regular file (symlink or submodule); skipped"))
                continue
            n = int(size) if size.isdigit() else 0
            if n > max_file_bytes:
                problems.append((path, f"larger than {max_file_bytes // 1024} KiB; skipped"))
                continue
            if len(snap.entries) >= max_files:
                problems.append((path, f"more than {max_files} files; skipped"))
                continue
            if total + n > max_total_bytes:
                problems.append((path, f"repository content over {max_total_bytes // (1024 * 1024)} MiB; skipped"))
                continue
            total += n
            snap.entries.append(TreeEntry(path=path, mode=mode, blob=blob, size=n))
        if snap.entries:
            batch = await self._run(["cat-file", "--batch"], stdin="".join(e.blob + "\n" for e in snap.entries).encode(),
                                    max_out=max_total_bytes + 1024 * len(snap.entries) + 1024)
            pos = 0
            for entry in snap.entries:
                nl = batch.index(b"\n", pos)
                header = batch[pos:nl].decode().split()
                if len(header) != 3 or header[0] != entry.blob or header[1] != "blob":
                    raise GitError(f"unexpected object for {entry.path}")
                size = int(header[2])
                snap.contents[entry.path] = batch[nl + 1:nl + 1 + size]
                pos = nl + 1 + size + 1
        return snap, problems

    async def blob_of(self, commit: str, path: str) -> str | None:
        out = await self._run(["ls-tree", "-z", "--full-tree", commit, "--", path])
        rec = out.split(b"\0")[0]
        if not rec:
            return None
        meta = rec.partition(b"\t")[0].decode().split()
        return meta[2] if len(meta) >= 3 and meta[1] == "blob" else None

    async def commit_change(self, parent: str, path: str, content: bytes | None, *, message: str,
                            author_name: str, author_email: str) -> str:
        """A new commit on *parent* with *path* set to *content* (None: deleted)."""
        index = os.path.join(self.dir, "index")
        env_extra = {"GIT_INDEX_FILE": index}
        await self._run(["read-tree", parent], env_extra=env_extra)
        if content is None:
            # Mode 0 removes the entry; works without a working tree.
            await self._run(["update-index", "-z", "--index-info"], env_extra=env_extra,
                            stdin=f"0 {'0' * 40}\t{path}\0".encode())
        else:
            blob = (await self._run(["hash-object", "-w", "--stdin"], stdin=content)).decode().strip()
            await self._run(["update-index", "--add", "--cacheinfo", f"100644,{blob},{path}"], env_extra=env_extra)
        tree = (await self._run(["write-tree"], env_extra=env_extra)).decode().strip()
        who = {
            "GIT_AUTHOR_NAME": author_name, "GIT_AUTHOR_EMAIL": author_email,
            "GIT_COMMITTER_NAME": "carrier", "GIT_COMMITTER_EMAIL": author_email,
        }
        out = await self._run(["commit-tree", tree, "-p", parent, "-F", "-"], env_extra={**env_extra, **who},
                              stdin=message.encode())
        return out.decode().strip()

    async def push(self, commit: str, branch: str) -> None:
        branch = check_ref(branch)
        await self._run(["push", "-q", "--no-verify", "--", self.target.url, f"{commit}:refs/heads/{branch}"])
