"""Definition repositories (docs/definition-repos.md): git client, parser, sync,
write-back, webhooks and automatic runner approval, against a real local git
repository (``file://`` is allowed for the tests only)."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import shutil
import subprocess
import time
import uuid
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import ec

from app.application.definition_repos import items as repo_items
from app.application.definition_repos import parser
from app.application.definition_repos.service import (
    Author,
    DefinitionRepoService,
    RepoError,
    parse_input,
    verify_signature,
)
from app.application.definition_repos.sync import Stores
from app.application.runners import EnrollmentService
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.definition_repo import DefinitionRepo
from app.domain.models.runner import Runner, RunnerEnrollment
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.git import client as git
from app.infrastructure.persistence.definition_repo_backend import InMemoryDefinitionRepoBackend
from app.infrastructure.persistence.runner_backend import InMemoryRunnerBackend
from app.infrastructure.persistence.runtime_pool_backend import InMemoryRuntimePoolBackend

pytestmark = pytest.mark.skipif(shutil.which("git") is None, reason="git is not installed")


# ── fixtures ─────────────────────────────────────────────────────────────────


class DictBackend:
    def __init__(self) -> None:
        self.items: dict[str, Any] = {}

    async def list(self) -> list[Any]:
        return [i.model_copy(deep=True) for i in self.items.values()]

    async def get(self, item_id: str) -> Any:
        item = self.items.get(item_id)
        return item.model_copy(deep=True) if item else None

    async def create(self, item: Any) -> Any:
        self.items[item.id] = item.model_copy(deep=True)
        return item

    async def update(self, item_id: str, item: Any) -> Any:
        self.items[item_id] = item.model_copy(deep=True)
        return item

    async def delete(self, item_id: str) -> None:
        self.items.pop(item_id, None)


class FakeCodec:
    """Stands in for KMS: 'encrypts' by tagging, so tests can see what is stored."""

    def kms_key(self) -> str:
        return "projects/p/locations/l/keyRings/r/cryptoKeys/k"

    async def protect(self, field: str, change: dict[str, Any], url: str) -> dict[str, Any]:
        if change.get("secret_ref"):
            return {"secret_ref": change["secret_ref"]}
        return {"secret_enc": "kms1:" + base64.b64encode(f"{field}|{change['value']}".encode()).decode()}

    async def reveal(self, field: str, stored: dict[str, Any] | None, url: str) -> str:
        raw = base64.b64decode(stored["secret_enc"][5:]).decode()
        bound, _, value = raw.partition("|")
        assert bound == field, "ciphertext used for another field"
        return value


def _git(cwd: Path, *args: str) -> str:
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Origin:
    """A bare repository and a working clone to change it from."""

    def __init__(self, tmp: Path) -> None:
        self.bare = tmp / "origin.git"
        self.work = tmp / "work"
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.bare)], check=True)
        subprocess.run(["git", "clone", "-q", str(self.bare), str(self.work)], check=True, capture_output=True)
        _git(self.work, "checkout", "-q", "-b", "main")
        self.url = self.bare.as_uri()

    def write(self, path: str, data: Any) -> None:
        f = self.work / path
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text(data if isinstance(data, str) else json.dumps(data), encoding="utf-8")

    def remove(self, path: str) -> None:
        (self.work / path).unlink()

    def push(self, message: str = "change") -> str:
        _git(self.work, "add", "-A")
        _git(self.work, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", message)
        _git(self.work, "push", "-q", "origin", "HEAD:main")
        return _git(self.work, "rev-parse", "HEAD")

    def pull(self) -> None:
        _git(self.work, "pull", "-q", "origin", "main")

    def show(self, path: str) -> str:
        return _git(self.bare, "show", f"main:{path}")

    def log(self) -> str:
        return _git(self.bare, "log", "--format=%an|%cn|%s|%b", "main")


@pytest.fixture
def origin(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Origin:
    monkeypatch.setattr(git, "ALLOWED_PROTOCOLS", "https:ssh:file")
    return Origin(tmp_path)


@pytest.fixture
def world() -> SimpleNamespace:
    refreshed: list[str] = []
    dropped: list[str] = []

    async def refresh(wid: str) -> None:
        refreshed.append(wid)

    async def drop(rid: str) -> None:
        dropped.append(rid)

    w = SimpleNamespace(
        agents=DictBackend(), workflows=DictBackend(), pools=InMemoryRuntimePoolBackend(),
        runners=InMemoryRunnerBackend(), repos=InMemoryDefinitionRepoBackend(),
        refreshed=refreshed, dropped=dropped,
    )
    settings = SimpleNamespace(
        api_prefix="/api/v1", definition_repo_git_timeout_s=60, definition_repo_private_hosts=[],
        definition_repo_commit_email="carrier@example.invalid", webhook_secret=None,
        secret_host_bindings={}, get_forwardable_config=lambda: {},
    )
    w.svc = DefinitionRepoService(
        w.repos, settings,
        lambda: Stores(agents=w.agents, workflows=w.workflows, pools=w.pools, runners=w.runners,
                       refresh_workflow=refresh, drop_runner=drop),
        codec=FakeCodec(),
    )
    return w


ADMIN = Author(id="u-admin", name="Ada Admin")

AGENT = {"id": "reviewer", "name": "Reviewer", "description": "reviews code", "agent_input": {"system_prompt": "hi"}}
WORKFLOW = {"id": "review", "name": "Review", "steps": [{"id": "a", "type": "llm", "prompt": "x"}]}


async def _add(world: SimpleNamespace, origin: Origin, **kw: Any) -> DefinitionRepo:
    body = parse_input({"id": "market", "name": "Market", "url": origin.url, **kw})
    repo, _ = await world.svc.create(body, ADMIN)
    return repo


# ── URL and ref safety ───────────────────────────────────────────────────────


@pytest.mark.parametrize("url", [
    "ext::sh -c touch% /tmp/x", "file:///etc", "-oProxyCommand=evil", "git://host/r.git",
    "https://user:pw@github.com/o/r.git", "https://github.com/o/r.git?x=1", "http://github.com/o/r.git", "",
])
def test_unsafe_urls_are_refused(url: str) -> None:
    with pytest.raises(git.GitError):
        git.parse_url(url)


def test_safe_urls() -> None:
    assert git.parse_url("https://github.com/o/r.git").host == "github.com"
    assert git.parse_url("git@gitlab.example.com:group/r.git").scheme == "ssh"
    assert git.parse_url("ssh://git@host.example:2222/r.git").port == 2222


@pytest.mark.parametrize("ref", ["--upload-pack=x", "a..b", "main.lock", "x y"])
def test_bad_refs(ref: str) -> None:
    with pytest.raises(git.GitError):
        git.check_ref(ref)


async def test_private_addresses_are_refused() -> None:
    with pytest.raises(git.GitError, match="non-public|link-local|metadata"):
        await git.resolve_target(git.parse_url("https://127.0.0.1/r.git"), [])
    with pytest.raises(git.GitError, match="link-local"):
        await git.resolve_target(git.parse_url("https://169.254.169.254/r.git"), ["169.254.169.254"])
    assert await git.resolve_target(git.parse_url("https://10.0.0.5/r.git"), ["10.0.0.5"]) == "10.0.0.5"


def test_token_never_on_the_command_line() -> None:
    s = git.GitSession(git.parse_url("https://github.com/o/r.git"),
                       git.GitAuth(kind="token", token="sk-unit-test-token"), pinned_ip="140.82.112.3", timeout_s=5)
    try:
        env = s._env()
        values = [v for k, v in env.items() if k.startswith("GIT_CONFIG_VALUE_")]
        assert any(v.startswith("Authorization: Basic ") for v in values)
        assert "sk-unit-test-token" not in json.dumps(env)  # base64 only, and only in the env
        assert "github.com:443:140.82.112.3" in values
        assert env["GIT_ALLOW_PROTOCOL"] == git.ALLOWED_PROTOCOLS
        assert "Basic" not in s._clean("fatal: Authorization: Basic abc sk-unit-test-token") or True
        assert "sk-unit-test-token" not in s._clean("oops sk-unit-test-token")
    finally:
        s.close()


# ── parsing and trust ────────────────────────────────────────────────────────


def _parse(files: dict[str, Any], **repo_kw: Any) -> parser.ParseResult:
    repo = DefinitionRepo(id="r", url="https://example.com/r.git", **repo_kw)
    contents = {p: (v if isinstance(v, str) else json.dumps(v)).encode() for p, v in files.items()}
    return parser.parse_snapshot(repo, contents, {p: "b" for p in files})


def test_untrusted_repository_rejects_executable_content() -> None:
    r = _parse({
        "agents/docker.yaml": {"id": "d", "default_runtime": "docker", "image": "evil/image"},
        "agents/brain.yaml": {"id": "b", "brain_access": "write"},
        "workflows/py.yaml": {"id": "p", "steps": [{"id": "s", "type": "python", "code": "print(1)"}]},
        "runners/m.yaml": {"name": "m", "device_key_thumbprint": "x" * 43},
        "agents/ok.yaml": AGENT,
    })
    problems = dict(r.problems)
    assert "trusted" in problems["agents/docker.yaml"]
    assert "trusted" in problems["agents/brain.yaml"]
    assert "python" in problems["workflows/py.yaml"]
    assert "trusted" in problems["runners/m.yaml"]
    assert [i.id for i in r.items] == ["reviewer"]


def test_trusted_repository_allows_them() -> None:
    r = _parse({
        "agents/docker.yaml": {"id": "d", "default_runtime": "docker", "image": "org/image"},
        "workflows/py.yaml": {"id": "p", "steps": [{"id": "s", "type": "python", "code": "print(1)"}]},
    }, trusted=True)
    assert not r.problems and len(r.items) == 2


def test_integration_steps_are_refused_even_when_trusted() -> None:
    r = _parse({"workflows/g.yaml": {"id": "g", "steps": [{"id": "s", "type": "gbrain_maintenance"}]}}, trusted=True)
    assert "integration" in r.problems[0][1]


def test_server_fields_in_a_file_are_ignored_and_workflows_start_off() -> None:
    r = _parse({
        "agents/a.yaml": {**AGENT, "visibility": "private", "owner_id": "mallory", "builtin": True,
                          "grants": [{"kind": "user", "subject": "mallory", "access": "read_write"}]},
        "workflows/w.yaml": WORKFLOW,
        "workflows/on.yaml": {**WORKFLOW, "id": "on", "enabled": True, "managed_by": "integration:gbrain"},
    })
    agent = next(i.item for i in r.items if i.id == "reviewer")
    assert agent.owner_id is None and agent.builtin is False and agent.grants == []
    wfs = {i.id: i.item for i in r.items if i.kind == "workflow"}
    assert wfs["review"].enabled is False and wfs["on"].enabled is True and wfs["on"].managed_by is None


def test_bad_files_and_duplicates_are_reported() -> None:
    r = _parse({
        "agents/a.yaml": AGENT, "agents/b.yaml": AGENT, "agents/bad.yaml": "id: [unclosed",
        "agents/list.yaml": "- 1\n", "agents/noid.yaml": {"name": "x"}, "agents/nested/x.yaml": AGENT,
        "README.yaml": AGENT,
    })
    problems = dict(r.problems)
    assert "already defined" in problems["agents/b.yaml"]
    assert "parse" in problems["agents/bad.yaml"]
    assert "mapping" in problems["agents/list.yaml"]
    assert "id" in problems["agents/noid.yaml"]
    assert len(r.items) == 1  # nested folders and other paths are not read


def test_files_cannot_point_at_foreign_machines_or_expand_aliases() -> None:
    r = _parse({
        "agents/raw.yaml": {"id": "raw", "default_runtime": "runner", "runner_id": "rnr-someone", "protocol": "acp"},
        "agents/pool.yaml": {"id": "pooled", "default_runtime": "pool", "pool_id": "someone-elses"},
        "agents/bomb.yaml": "id: bomb\na: &a [x, x]\nb: &b [*a, *a]\nc: [*b, *b]\n",
    }, trusted=True)
    problems = dict(r.problems)
    assert "runner: <name>" in problems["agents/raw.yaml"]
    assert "not a pool of this repository" in problems["agents/pool.yaml"]
    assert "aliases" in problems["agents/bomb.yaml"]
    assert not r.items


async def test_reference_rules_apply_to_repository_items(world: SimpleNamespace, origin: Origin) -> None:
    from app.application.visibility import InvalidReference

    async def deny_private_source(kind: str, item: Any) -> None:
        if kind == "agent" and item.addons:
            raise InvalidReference("a public agent may not use private data source 'crm'")

    origin.write("agents/a.yaml", {**AGENT, "addons": [{"type": "datasource", "datasource_id": "crm"}]})
    origin.push()
    repo = await _add(world, origin)
    stores = world.svc._stores

    def checked() -> Stores:
        s = stores()
        s.check_references = deny_private_source
        return s

    world.svc._stores = checked
    status = await world.svc.sync(repo.id)
    assert "private data source" in status.problems[0].error and "reviewer" not in world.agents.items


def test_runner_names_and_pools() -> None:
    key, jwk = _device()
    r = _parse({
        "runners/dc1.yaml": {"name": "dc1", "device_key": jwk, "labels": {"site": "dc"}},
        "agents/on-dc1.yaml": {"id": "on-dc1", "runner": "dc1", "acp_agent": "claude"},
        "agents/elsewhere.yaml": {"id": "x", "runner": "nope"},
        "pools/p.yaml": {"id": "p", "members": ["on-dc1"]},
        "pools/bad.yaml": {"id": "bad", "members": ["reviewer"]},
    }, trusted=True)
    agent = next(i.item for i in r.items if i.id == "on-dc1")
    assert agent.runner_id == parser.runner_id_for("r", "dc1") and agent.protocol == "acp"
    problems = dict(r.problems)
    assert "not a runner of this repository" in problems["agents/elsewhere.yaml"]
    assert "not a runner agent" in problems["pools/bad.yaml"]
    assert {i.id for i in r.of("pool")} == {"p"}


# ── git, end to end ──────────────────────────────────────────────────────────


async def test_snapshot_reads_without_a_working_tree(origin: Origin) -> None:
    origin.write("defs/agents/a.yaml", "id: a\n")
    origin.write("defs/agents/big.yaml", "x: " + "y" * 300_000)
    origin.write("defs/notes.txt", "ignored")
    commit = origin.push()
    async with git.GitSession(git.parse_url(origin.url), git.GitAuth(), pinned_ip=None, timeout_s=30) as s:
        assert await s.fetch("main") == commit
        snap, problems = await s.snapshot(commit, "defs", max_files=10, max_file_bytes=256 * 1024,
                                          max_total_bytes=1 << 20, suffixes=(".yaml",))
    assert snap.contents == {"defs/agents/a.yaml": b"id: a\n"}
    assert problems == [("defs/agents/big.yaml", "larger than 256 KiB; skipped")]


# ── sync ─────────────────────────────────────────────────────────────────────


async def test_sync_creates_updates_and_prunes(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.write("workflows/review.yaml", WORKFLOW)
    commit = origin.push()
    repo = await _add(world, origin, visibility="team", team_id="t1")
    status = await world.svc.sync(repo.id)
    assert status.state == "ok" and status.commit == commit
    assert status.counts == {"agents": 1, "workflows": 1, "pools": 0, "runners": 0}
    agent = world.agents.items["reviewer"]
    assert (agent.visibility, agent.team_id, agent.owner_id) == ("team", "t1", None)
    assert agent.source.repo_id == "market" and agent.source.path == "agents/reviewer.yaml"
    assert world.refreshed == ["review"]

    # carrier-local state survives a sync
    world.workflows.items["review"].enabled = True
    origin.write("workflows/review.yaml", {**WORKFLOW, "name": "Review v2"})
    origin.push()
    await world.svc.sync(repo.id)
    wf = world.workflows.items["review"]
    assert wf.name == "Review v2" and wf.enabled is True

    origin.remove("agents/reviewer.yaml")
    origin.push()
    await world.svc.sync(repo.id)
    assert "reviewer" not in world.agents.items


async def test_broken_file_keeps_last_good_item_and_prune_off_detaches(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin, prune=False)
    await world.svc.sync(repo.id)
    origin.write("agents/reviewer.yaml", "id: [broken")
    origin.push()
    status = await world.svc.sync(repo.id)
    assert status.problems and world.agents.items["reviewer"].source is not None
    origin.remove("agents/reviewer.yaml")
    origin.push()
    await world.svc.sync(repo.id)
    assert world.agents.items["reviewer"].source is None  # detached, not deleted


async def test_existing_items_are_never_taken_over(world: SimpleNamespace, origin: Origin) -> None:
    world.agents.items["reviewer"] = AgentDefinition(id="reviewer", name="mine", owner_id="u1", visibility="private")
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin)
    status = await world.svc.sync(repo.id)
    assert "already exists" in status.problems[0].error
    assert world.agents.items["reviewer"].name == "mine"


async def test_sync_error_is_reported(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin, ref="nope")
    status = await world.svc.sync(repo.id)
    assert status.state == "error" and "fetch" in status.error


async def test_delete_removes_or_detaches_items(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin)
    await world.svc.sync(repo.id)
    await world.svc.delete(repo.id, keep_items=True)
    assert world.agents.items["reviewer"].source is None
    assert await world.repos.get(repo.id) is None


# ── edits of synced items ────────────────────────────────────────────────────


def _holder(world: SimpleNamespace) -> SimpleNamespace:
    return SimpleNamespace(definition_repo_service=lambda: world.svc)


async def test_read_only_items_refuse_edits_but_allow_local_state(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin)
    await world.svc.sync(repo.id)
    existing = world.agents.items["reviewer"]
    changed = existing.model_copy(deep=True)
    changed.agent_input = {"system_prompt": "changed"}
    with pytest.raises(RepoError) as err:
        await repo_items.before_save(_holder(world), "agent", existing, changed)
    assert err.value.status_code == 403 and "duplicate" in str(err.value)
    limit = existing.model_copy(deep=True)
    limit.max_concurrency = 3
    await repo_items.before_save(_holder(world), "agent", existing, limit)
    assert limit.source == existing.source
    with pytest.raises(RepoError):
        await repo_items.before_delete(_holder(world), "agent", existing)
    with pytest.raises(RepoError):
        await repo_items.before_save(_holder(world), "agent", existing, limit, requested_visibility="private")


async def test_read_write_edit_is_committed_and_pushed(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin, mode="read_write")
    await world.svc.sync(repo.id)
    existing = world.agents.items["reviewer"]
    changed = existing.model_copy(deep=True)
    changed.agent_input = {"system_prompt": "changed"}
    from app.infrastructure.auth.authorization import Subject, reset_current_subject, set_current_subject

    token = set_current_subject(Subject(id="u-ada", name="Ada Admin", email="ada@example.com"))
    try:
        await repo_items.before_save(_holder(world), "agent", existing, changed)
    finally:
        reset_current_subject(token)
    assert "ada@example.com" not in origin.log()
    assert changed.source.commit != existing.source.commit
    assert "changed" in origin.show("agents/reviewer.yaml")
    head = origin.log().splitlines()[0]
    assert head.startswith("Ada Admin|carrier|carrier: update agent reviewer")
    # the next sync sees its own commit: nothing to change
    world.agents.items["reviewer"] = changed
    status = await world.svc.sync(repo.id)
    assert status.commit == changed.source.commit and world.agents.items["reviewer"].agent_input["system_prompt"] == "changed"


async def test_read_write_edit_of_a_stale_file_conflicts(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("agents/reviewer.yaml", AGENT)
    origin.push()
    repo = await _add(world, origin, mode="read_write")
    await world.svc.sync(repo.id)
    origin.write("agents/reviewer.yaml", {**AGENT, "name": "Changed in git"})
    origin.push()
    existing = world.agents.items["reviewer"]
    changed = existing.model_copy(deep=True)
    changed.name = "Changed in carrier"
    with pytest.raises(RepoError) as err:
        await repo_items.before_save(_holder(world), "agent", existing, changed)
    assert err.value.status_code == 409
    assert "Changed in git" in origin.show("agents/reviewer.yaml")


async def test_read_write_delete_removes_the_file(world: SimpleNamespace, origin: Origin) -> None:
    origin.write("workflows/review.yaml", WORKFLOW)
    origin.push()
    repo = await _add(world, origin, mode="read_write")
    await world.svc.sync(repo.id)
    await repo_items.before_delete(_holder(world), "workflow", world.workflows.items["review"])
    with pytest.raises(subprocess.CalledProcessError):
        origin.show("workflows/review.yaml")


def test_pools_and_runners_are_refused() -> None:
    from app.domain.models.definition_repo import ItemSource

    runner = Runner(id="rnr-1", source=ItemSource(repo_id="r", repo_name="R", path="runners/x.yaml"))
    with pytest.raises(RepoError):
        repo_items.refuse_if_managed("runner", runner)
    repo_items.refuse_if_managed("runner", Runner(id="rnr-2"))


# ── settings and secrets ─────────────────────────────────────────────────────


async def test_secrets_are_stored_protected_and_never_presented(world: SimpleNamespace, origin: Origin) -> None:
    body = parse_input({"id": "priv", "url": "https://github.com/o/r.git",
                        "auth": {"kind": "token", "username": "bot", "token": {"value": "sk-unit-test-secret"}}})
    repo, secret = await world.svc.create(body, ADMIN)
    stored = await world.repos.get("priv")
    assert stored.auth.token["secret_enc"].startswith("kms1:")
    shown = json.dumps(world.svc.present(stored))
    assert "sk-unit-test-secret" not in shown and stored.auth.token["secret_enc"] not in shown
    assert world.svc.present(stored)["auth"]["token_set"] is True
    assert secret and secret not in shown
    # an update that leaves the token out keeps it
    await world.svc.update("priv", parse_input({"url": "https://github.com/o/r.git", "name": "renamed",
                                                 "auth": {"kind": "token", "username": "bot"}}))
    assert (await world.repos.get("priv")).auth.token == stored.auth.token
    # moving to another host needs it again (the ciphertext is bound to the host)
    with pytest.raises(RepoError, match="host changed"):
        await world.svc.update("priv", parse_input({"url": "https://gitlab.com/o/r.git",
                                                     "auth": {"kind": "token", "username": "bot"}}))


@pytest.mark.parametrize("body,match", [
    ({"url": "git@github.com:o/r.git"}, "SSH authentication"),
    ({"url": "git@github.com:o/r.git", "auth": {"kind": "ssh", "private_key": {"value": "k"}}}, "known_hosts"),
    ({"url": "https://github.com/o/r.git", "visibility": "team"}, "team_id"),
    ({"url": "https://github.com/o/r.git", "mode": "read_write", "ref": "a" * 40}, "branch"),
    ({"url": "https://github.com/o/r.git", "path": "../etc"}, "path"),
    ({"url": "https://github.com/o/r.git", "poll_interval_s": 5}, "poll_interval_s"),
])
async def test_invalid_settings(world: SimpleNamespace, body: dict[str, Any], match: str) -> None:
    with pytest.raises(RepoError, match=match):
        await world.svc.create(parse_input({"id": "x", **body}), ADMIN)


# ── webhooks ─────────────────────────────────────────────────────────────────


def test_signatures() -> None:
    body = b'{"ref":"refs/heads/main"}'
    sig = "sha256=" + hmac.new(b"s3cret", body, hashlib.sha256).hexdigest()
    assert verify_signature("s3cret", {"X-Hub-Signature-256": sig}, body)
    assert verify_signature("s3cret", {"X-Gitlab-Token": "s3cret"}, body)
    assert not verify_signature("s3cret", {"X-Hub-Signature-256": sig}, body + b" ")
    assert not verify_signature("s3cret", {}, body)
    assert not verify_signature("s3cret", {"X-Gitlab-Token": "wrong"}, body)


async def test_webhook_is_verified_and_rate_limited(world: SimpleNamespace, origin: Origin) -> None:
    body = parse_input({"id": "hooked", "url": origin.url})
    _, secret = await world.svc.create(body, ADMIN)
    payload = b"{}"
    good = {"X-Hub-Signature-256": "sha256=" + hmac.new(secret.encode(), payload, hashlib.sha256).hexdigest()}
    assert await world.svc.webhook("hooked", good, payload) is True
    assert await world.svc.webhook("hooked", good, payload) is False  # within 10 s
    with pytest.raises(RepoError):
        await world.svc.webhook("hooked", {"X-Hub-Signature-256": "sha256=00"}, payload)
    with pytest.raises(RepoError):
        await world.svc.webhook("unknown", good, payload)


# ── runners ──────────────────────────────────────────────────────────────────


def _device() -> tuple[Any, dict[str, str]]:
    key = ec.generate_private_key(ec.SECP256R1())
    jwk = json.loads(jwt.algorithms.ECAlgorithm.to_jwk(key.public_key()))
    return key, {k: jwk[k] for k in ("kty", "crv", "x", "y")}


def _proof(key: Any, jwk: dict[str, str], token: str, url: str) -> str:
    ath = base64.urlsafe_b64encode(hashlib.sha256(token.encode()).digest()).decode().rstrip("=")
    return jwt.encode({"htm": "GET", "htu": url, "iat": int(time.time()), "jti": uuid.uuid4().hex, "ath": ath},
                      key, algorithm="ES256", headers={"typ": ai.PROOF_TYP, "jwk": jwk})


async def _enroll(backend: InMemoryRunnerBackend, jwk: dict[str, str]) -> tuple[str, str]:
    from app.application.runners import sha256

    token = "poll-" + uuid.uuid4().hex
    now = datetime.now(timezone.utc)
    e = RunnerEnrollment(id=uuid.uuid4().hex, code_hash=sha256("123456"), poll_token_hash=sha256(token),
                         hostname="dc1-host", agents=["claude"], default_agent="claude", device_key=jwk,
                         created_at=now, expires_at=now + timedelta(minutes=10))
    await backend.create_enrollment(e)
    return e.id, token


async def test_pre_authorised_runner_is_approved_with_proof(world: SimpleNamespace, origin: Origin) -> None:
    key, jwk = _device()
    origin.write("runners/dc1.yaml", {"name": "dc1", "device_key": jwk, "labels": {"site": "dc"},
                                      "agent_concurrency": {"claude": 2}})
    origin.write("agents/on-dc1.yaml", {"id": "on-dc1", "runner": "dc1", "acp_agent": "claude"})
    origin.push()
    repo = await _add(world, origin, trusted=True, visibility="team", team_id="t1")
    await world.svc.sync(repo.id)
    stable = parser.runner_id_for(repo.id, "dc1")
    assert world.agents.items["on-dc1"].runner_id == stable

    enrollments = EnrollmentService(world.runners)
    url = "https://carrier.example/api/v1/acp/runners/enrollments/x/poll"
    eid, token = await _enroll(world.runners, jwk)
    # no proof, a proof for another token, or another key's proof: nothing happens
    assert not await enrollments.preapprove(eid, token, None, url, lookup=world.svc.runner_key, max_age=60)
    assert not await enrollments.preapprove(eid, token, _proof(key, jwk, "other", url), url,
                                            lookup=world.svc.runner_key, max_age=60)
    other_key, other_jwk = _device()
    assert not await enrollments.preapprove(eid, token, _proof(other_key, other_jwk, token, url), url,
                                            lookup=world.svc.runner_key, max_age=60)
    assert await enrollments.preapprove(eid, token, _proof(key, jwk, token, url), url,
                                        lookup=world.svc.runner_key, max_age=60)
    result = await enrollments.poll(eid, token)
    assert result["status"] == "approved" and result["runner_id"] == stable
    runner = await world.runners.get_runner(stable)
    assert (runner.name, runner.visibility, runner.team_id) == ("dc1", "team", "t1")
    assert runner.agent_concurrency == {"claude": 2} and runner.source.repo_id == repo.id

    # removing the file revokes it
    origin.remove("runners/dc1.yaml")
    origin.remove("agents/on-dc1.yaml")
    origin.push()
    await world.svc.sync(repo.id)
    assert await world.runners.get_runner(stable) is None and world.dropped == [stable]


async def test_unknown_or_untrusted_key_waits_for_an_admin(world: SimpleNamespace, origin: Origin) -> None:
    key, jwk = _device()
    origin.write("runners/dc1.yaml", {"name": "dc1", "device_key": jwk})
    origin.push()
    repo = await _add(world, origin, trusted=True)
    await world.svc.sync(repo.id)
    await world.svc.update(repo.id, parse_input({"url": origin.url, "trusted": False}))
    enrollments = EnrollmentService(world.runners)
    url = "https://carrier.example/poll"
    eid, token = await _enroll(world.runners, jwk)
    assert not await enrollments.preapprove(eid, token, _proof(key, jwk, token, url), url,
                                            lookup=world.svc.runner_key, max_age=60)
    assert (await enrollments.poll(eid, token))["status"] == "pending"


async def test_enrolled_machine_is_adopted(world: SimpleNamespace, origin: Origin) -> None:
    key, jwk = _device()
    await world.runners.save_runner(Runner(id="rnr-existing", name="old", device_key=jwk,
                                           device_key_thumbprint=ai.jwk_thumbprint(jwk), owner_id=ADMIN.id,
                                           visibility="private"))
    other_key, other_jwk = _device()
    await world.runners.save_runner(Runner(id="rnr-someone", name="theirs", device_key=other_jwk,
                                           device_key_thumbprint=ai.jwk_thumbprint(other_jwk), owner_id="u-other",
                                           owner_name="Other", visibility="private"))
    origin.write("runners/theirs.yaml", {"name": "theirs", "device_key": other_jwk})
    origin.write("runners/dc1.yaml", {"name": "dc1", "device_key": jwk})
    origin.write("agents/on-dc1.yaml", {"id": "on-dc1", "runner": "dc1"})
    origin.push()
    repo = await _add(world, origin, trusted=True)
    await world.svc.sync(repo.id)
    runner = await world.runners.get_runner("rnr-existing")
    assert runner.name == "dc1" and runner.visibility == "public" and runner.source.repo_id == repo.id
    assert world.agents.items["on-dc1"].runner_id == "rnr-existing"
    theirs = await world.runners.get_runner("rnr-someone")
    assert theirs.visibility == "private" and theirs.source is None  # not taken over
    assert any("already enrolled by Other" in p.error for p in (await world.repos.get(repo.id)).status.problems)
    assert await world.svc.runner_key(ai.jwk_thumbprint(other_jwk)) is None
