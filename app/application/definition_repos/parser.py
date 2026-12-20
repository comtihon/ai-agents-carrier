"""Turn the files of one repository commit into validated carrier items.

Nothing here does I/O: the input is a :class:`~app.infrastructure.git.client.Snapshot`
(paths → bytes), the output is the items it defines and a problem per file
that could not be used. Validation is the API's, plus the trust rules of
docs/definition-repos.md for an untrusted repository.
"""

from __future__ import annotations

import hashlib
import json
import re
from dataclasses import dataclass, field
from typing import Any

import yaml
from pydantic import ValidationError

from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.definition_repo import DefinitionRepo, ItemKind
from app.domain.models.workflow_definition import WorkflowDefinition

SUFFIXES = (".yaml", ".yml", ".json")
MAX_FILES = 500
MAX_FILE_BYTES = 256 * 1024
MAX_TOTAL_BYTES = 8 * 1024 * 1024
FOLDERS: dict[str, ItemKind] = {"agents": "agent", "workflows": "workflow", "pools": "pool", "runners": "runner"}
ITEM_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
RUNNER_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$")

# What a file may not set: ownership, sharing and the server's own markers.
SERVER_FIELDS = frozenset({
    "visibility", "owner_id", "owner_name", "team_id", "team_name", "grants", "granted_access",
    "source", "builtin", "integration", "managed_by", "default_key", "pack_version", "readonly",
    "created_at", "updated_at", "cursor",
})
# Workflow step types an untrusted repository may not bring.
UNTRUSTED_STEP_TYPES = frozenset({"python", "execute"})


class ParseError(ValueError):
    pass


class _NoAliasLoader(yaml.SafeLoader):
    """safe_load without anchors/aliases: a 256 KiB file must not expand into
    gigabytes when it is compared or serialised ("billion laughs")."""

    def compose_node(self, parent: Any, index: Any) -> Any:  # type: ignore[override]
        if self.check_event(yaml.AliasEvent):
            event = self.peek_event()
            raise yaml.composer.ComposerError(None, None, "YAML aliases are not allowed", event.start_mark)
        return super().compose_node(parent, index)


@dataclass
class RunnerSpec:
    name: str
    thumbprint: str
    device_key: dict[str, str] | None = None
    labels: dict[str, str] = field(default_factory=dict)
    agent_concurrency: dict[str, int] = field(default_factory=dict)

    def runner_id(self, repo_id: str) -> str:
        return runner_id_for(repo_id, self.name)


@dataclass
class PoolSpec:
    id: str
    name: str
    description: str | None
    members: list[str]


@dataclass
class ParsedItem:
    kind: ItemKind
    id: str
    path: str
    blob: str
    item: Any  # AgentDefinition | WorkflowDefinition | PoolSpec | RunnerSpec


@dataclass
class ParseResult:
    items: list[ParsedItem] = field(default_factory=list)
    problems: list[tuple[str, str]] = field(default_factory=list)

    def of(self, kind: ItemKind) -> list[ParsedItem]:
        return [i for i in self.items if i.kind == kind]


def runner_id_for(repo_id: str, name: str) -> str:
    """The stable id of a repository's runner, known before the machine enrolls."""
    return "rnr-" + hashlib.sha256(f"{repo_id}:{name}".encode()).hexdigest()[:10]


def kind_of(path: str, root: str) -> ItemKind | None:
    rel = path[len(root):].lstrip("/") if root and path.startswith(root.rstrip("/") + "/") else path
    if root and rel == path:
        return None
    folder, _, rest = rel.partition("/")
    if not rest or "/" in rest:  # only files directly in the folder
        return None
    return FOLDERS.get(folder)


def load_document(path: str, content: bytes) -> dict[str, Any]:
    try:
        text = content.decode("utf-8")
    except UnicodeDecodeError:
        raise ParseError("not UTF-8 text") from None
    try:
        data = json.loads(text) if path.lower().endswith(".json") else yaml.load(text, Loader=_NoAliasLoader)  # noqa: S506 - a SafeLoader subclass
    except (yaml.YAMLError, json.JSONDecodeError) as exc:
        raise ParseError(f"does not parse: {str(exc).splitlines()[0][:200]}") from None
    if not isinstance(data, dict):
        raise ParseError("must be a mapping (one item per file)")
    return data


def _strip(data: dict[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in data.items() if k not in SERVER_FIELDS}


def _item_id(data: dict[str, Any]) -> str:
    item_id = data.get("id")
    if not isinstance(item_id, str) or not ITEM_ID_RE.match(item_id):
        raise ParseError("needs an `id`: letters, digits, '.', '_' or '-', at most 128 characters")
    return item_id


def _validation_text(exc: ValidationError) -> str:
    first = exc.errors()[0] if exc.errors() else {}
    loc = ".".join(str(p) for p in first.get("loc", ()))
    return f"invalid: {loc + ': ' if loc else ''}{first.get('msg', str(exc))}"[:300]


def _steps(defn: WorkflowDefinition) -> list[dict[str, Any]]:
    from app.infrastructure.auth.sandbox_guard import _steps_of

    return list(_steps_of(defn))


def parse_agent(data: dict[str, Any], repo: DefinitionRepo, runners: dict[str, str],
                pools: set[str] | frozenset[str] = frozenset()) -> AgentDefinition:
    item_id = _item_id(data)
    data = _strip(data)
    # A repository may only point its agents at its own machines and pools: a
    # raw runner_id/pool_id could name someone's private machine.
    if data.get("runner_id"):
        raise ParseError("use `runner: <name>` (a runner of this repository), not runner_id")
    if data.get("pool_id") and data["pool_id"] not in pools:
        raise ParseError(f"pool_id '{data['pool_id']}' is not a pool of this repository")
    runner_name = data.pop("runner", None)
    if runner_name is not None:
        if runner_name not in runners:
            raise ParseError(f"names runner '{runner_name}', which is not a runner of this repository")
        data["runner_id"] = runners[runner_name]
        data.setdefault("default_runtime", "runner")
    if data.get("default_runtime") in ("runner", "pool"):
        data["protocol"] = "acp"
    try:
        agent = AgentDefinition.model_validate({**data, "id": item_id})
    except ValidationError as exc:
        raise ParseError(_validation_text(exc)) from None
    if agent.default_runtime == "runner" and not agent.runner_id:
        raise ParseError("default_runtime 'runner' needs `runner` (a runner of this repository)")
    if agent.default_runtime == "pool" and not agent.pool_id:
        raise ParseError("default_runtime 'pool' needs `pool_id`")
    if not repo.trusted:
        if agent.default_runtime in ("docker", "k8s") or agent.image or agent.helm_chart or agent.helm_values:
            raise ParseError("docker/k8s agents (image, helm chart) need a trusted repository")
        if agent.brain_access != "none":
            raise ParseError("brain_access needs a trusted repository")
    return agent


def parse_workflow(data: dict[str, Any], repo: DefinitionRepo) -> WorkflowDefinition:
    from app.application.integration_workflows import integration_of_steps
    from app.application.step_normalization import normalize_edges
    from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps
    from app.infrastructure.orchestration.pubsub_publish import validate_pubsub_publish_steps

    item_id = _item_id(data)
    data = _strip(data)
    # Off unless the file turns it on: a shared workflow's triggers (cron,
    # webhooks) should not start firing just because a repository was added.
    data["enabled"] = data.get("enabled") is True
    try:
        defn = WorkflowDefinition.model_validate({**data, "id": item_id})
    except ValidationError as exc:
        raise ParseError(_validation_text(exc)) from None
    defn.steps = normalize_edges(defn.steps)
    if integration_of_steps(defn.steps):
        raise ParseError("integration steps (gbrain) come from the integration packs, not from repositories")
    from app.domain.models.mcp_access import validate_mcp_access_steps

    errors = (
        validate_dynamic_steps(defn.steps) + validate_pubsub_publish_steps(defn.steps)
        + validate_mcp_access_steps(defn.steps)
    )
    if errors:
        raise ParseError("; ".join(errors)[:300])
    if not repo.trusted:
        bad = sorted({str(s.get("type")) for s in _steps(defn) if s.get("type") in UNTRUSTED_STEP_TYPES})
        if bad:
            raise ParseError(f"{', '.join(bad)} steps need a trusted repository")
        if defn.brain_access != "none":
            raise ParseError("brain_access needs a trusted repository")
    return defn


def parse_pool(data: dict[str, Any]) -> PoolSpec:
    item_id = _item_id(data)
    members = data.get("members") or []
    if not isinstance(members, list) or not all(isinstance(m, str) for m in members):
        raise ParseError("`members` must be a list of agent ids")
    return PoolSpec(id=item_id, name=str(data.get("name") or item_id)[:120],
                    description=(str(data["description"])[:2000] if data.get("description") else None),
                    members=list(dict.fromkeys(members)))


def parse_runner(data: dict[str, Any], repo: DefinitionRepo) -> RunnerSpec:
    from app.infrastructure.auth.agent_identity import IdentityError, jwk_thumbprint, normalize_public_jwk

    if not repo.trusted:
        raise ParseError("runners need a trusted repository")
    name = data.get("name")
    if not isinstance(name, str) or not RUNNER_NAME_RE.match(name):
        raise ParseError("needs a `name`: letters, digits, '.', '_' or '-', at most 80 characters")
    key = data.get("device_key")
    thumb = data.get("device_key_thumbprint")
    jwk: dict[str, str] | None = None
    if key is not None:
        try:
            jwk = normalize_public_jwk(key)
        except (IdentityError, ValueError, TypeError) as exc:
            raise ParseError(f"device_key: {exc}") from None
        computed = jwk_thumbprint(jwk)
        if thumb and thumb != computed:
            raise ParseError("device_key_thumbprint does not match device_key")
        thumb = computed
    if not isinstance(thumb, str) or not re.match(r"^[A-Za-z0-9_-]{40,64}$", thumb):
        raise ParseError("needs `device_key` (public P-256 JWK) or `device_key_thumbprint`")
    labels = data.get("labels") or {}
    limits = data.get("agent_concurrency") or {}
    if not isinstance(labels, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in labels.items()):
        raise ParseError("`labels` must map strings to strings")
    if not isinstance(limits, dict) or not all(
        isinstance(k, str) and isinstance(v, int) and not isinstance(v, bool) and v >= 1 for k, v in limits.items()
    ):
        raise ParseError("`agent_concurrency` must map agent names to whole numbers ≥ 1")
    return RunnerSpec(name=name, thumbprint=thumb, device_key=jwk, labels=dict(labels), agent_concurrency=dict(limits))


def parse_snapshot(repo: DefinitionRepo, contents: dict[str, bytes], blobs: dict[str, str]) -> ParseResult:
    """Every item of the commit; the first file wins an id used twice."""
    result = ParseResult()
    root = repo.path.strip("/")
    docs: dict[ItemKind, list[tuple[str, dict[str, Any]]]] = {"agent": [], "workflow": [], "pool": [], "runner": []}
    for path in sorted(contents):
        kind = kind_of(path, root)
        if kind is None:
            continue
        try:
            docs[kind].append((path, load_document(path, contents[path])))
        except ParseError as exc:
            result.problems.append((path, str(exc)))

    seen: dict[tuple[str, str], str] = {}

    def add(kind: ItemKind, item_id: str, path: str, item: Any) -> None:
        other = seen.get((kind, item_id))
        if other is not None:
            result.problems.append((path, f"{kind} '{item_id}' is already defined in {other}"))
            return
        seen[(kind, item_id)] = path
        result.items.append(ParsedItem(kind=kind, id=item_id, path=path, blob=blobs.get(path, ""), item=item))

    runner_ids: dict[str, str] = {}
    for path, data in docs["runner"]:
        try:
            spec = parse_runner(data, repo)
        except ParseError as exc:
            result.problems.append((path, str(exc)))
            continue
        if spec.name not in runner_ids:
            runner_ids[spec.name] = spec.runner_id(repo.id)
        add("runner", spec.name, path, spec)
    pool_ids = {str(d.get("id")) for _, d in docs["pool"] if d.get("id")}
    for path, data in docs["agent"]:
        try:
            agent = parse_agent(data, repo, runner_ids, pool_ids)
        except ParseError as exc:
            result.problems.append((path, str(exc)))
            continue
        add("agent", agent.id, path, agent)
    for path, data in docs["workflow"]:
        try:
            wf = parse_workflow(data, repo)
        except ParseError as exc:
            result.problems.append((path, str(exc)))
            continue
        add("workflow", wf.id, path, wf)
    repo_agents = {i.id: i.item for i in result.of("agent")}
    for path, data in docs["pool"]:
        try:
            pool = parse_pool(data)
            for member in pool.members:
                agent = repo_agents.get(member)
                if agent is None or agent.default_runtime != "runner":
                    raise ParseError(f"member '{member}' is not a runner agent of this repository")
        except ParseError as exc:
            result.problems.append((path, str(exc)))
            continue
        add("pool", pool.id, path, pool)
    return result


# ── writing an item back ─────────────────────────────────────────────────────

# Carrier-local state that is never written to the repository.
_LOCAL_FIELDS = frozenset({"enabled", "max_concurrency"})


def document_of(kind: ItemKind, item: Any) -> dict[str, Any]:
    """What a repository file holds for *item* (agents and workflows)."""
    if kind == "workflow":
        data = item.to_raw_dict()
    else:
        data = item.model_dump(mode="json", exclude_defaults=True)
    data = {k: v for k, v in data.items() if k not in SERVER_FIELDS and k not in ("enabled",)}
    data["id"] = item.id
    return {"id": data.pop("id"), **data}


def canonical(kind: ItemKind, item: Any) -> str:
    """Comparable form of an item's definition (what a write-back would change)."""
    data = document_of(kind, item)
    for k in _LOCAL_FIELDS:
        data.pop(k, None)
    if kind == "workflow":
        from app.application.step_normalization import normalize_edges

        data["steps"] = normalize_edges(data.get("steps") or [])
        data.pop("ui", None)
    return json.dumps(data, sort_keys=True, default=str)


def render(kind: ItemKind, item: Any, path: str) -> bytes:
    data = document_of(kind, item)
    if path.lower().endswith(".json"):
        return (json.dumps(data, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    return yaml.safe_dump(data, sort_keys=False, allow_unicode=True).encode("utf-8")
