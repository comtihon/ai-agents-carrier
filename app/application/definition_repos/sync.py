"""Apply the items of one repository commit to carrier (docs/definition-repos.md).

Works on the *unwrapped* backends: the items' ownership comes from the
repository, not from a caller, and the sync runs with no caller at all.
"""

from __future__ import annotations

import logging
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any, Awaitable, Callable

from app.application.visibility import VisibilityError
from app.application.definition_repos.parser import ParseResult, PoolSpec, RunnerSpec, canonical
from app.domain.models.definition_repo import DefinitionRepo, ItemKind, ItemSource, RunnerKey

logger = logging.getLogger(__name__)


@dataclass
class Stores:
    agents: Any
    workflows: Any
    pools: Any = None
    runners: Any = None
    scripts: Any = None
    refresh_workflow: Callable[[str], Awaitable[None]] | None = None
    drop_runner: Callable[[str], Awaitable[None]] | None = None
    # (kind, item) -> raises when the item uses something its visibility may
    # not (app.application.visibility.ReferenceGuard.check_references): the
    # same rule every API save goes through, e.g. a public agent may not use a
    # private data source.
    check_references: Callable[[str, Any], Awaitable[None]] | None = None


@dataclass
class SyncOutcome:
    counts: dict[str, int] = field(default_factory=dict)
    problems: list[tuple[str, str]] = field(default_factory=list)
    runner_keys: list[RunnerKey] = field(default_factory=list)
    changed: list[str] = field(default_factory=list)


def _same_source(a: ItemSource | None, b: ItemSource) -> bool:
    return a is not None and a.model_dump() == b.model_dump()


def _mine(item: Any, repo_id: str) -> bool:
    src = getattr(item, "source", None)
    return src is not None and src.repo_id == repo_id


async def _list(backend: Any, kind: ItemKind) -> list[Any]:
    if backend is None:
        return []
    return await (backend.list_runners() if kind == "runner" else backend.list())


async def apply(repo: DefinitionRepo, commit: str, parsed: ParseResult, stores: Stores) -> SyncOutcome:
    out = SyncOutcome(problems=list(parsed.problems))
    failed_paths = {p for p, _ in parsed.problems}
    vis = repo.item_visibility()

    # ── runners: pre-authorisations, and adoption of machines already enrolled
    runners = await _list(stores.runners, "runner")
    by_thumb = {r.device_key_thumbprint: r for r in runners if r.device_key_thumbprint}
    for p in parsed.of("runner"):
        spec: RunnerSpec = p.item
        source = repo.source(p.path, commit, p.blob)
        current = by_thumb.get(spec.thumbprint)
        runner_id = spec.runner_id(repo.id)
        if current is not None:
            if current.source is not None and current.source.repo_id != repo.id:
                out.problems.append((p.path, f"this machine is already managed by repository '{current.source.repo_name}'"))
                failed_paths.add(p.path)
                continue
            if current.source is None and current.owner_id not in (None, repo.created_by):
                # Someone else's machine: a public key is no proof of consent.
                out.problems.append((p.path, f"this machine is already enrolled by {current.owner_name or 'another user'}; "
                                             "they must remove it before the repository can manage it"))
                failed_paths.add(p.path)
                continue
            runner_id = current.id
            fields = {"name": spec.name, "labels": spec.labels, "agent_concurrency": spec.agent_concurrency,
                      "source": source.model_dump(mode="python"), **vis}
            if any(getattr(current, k) != (v if k != "source" else source) for k, v in fields.items()):
                await stores.runners.update_runner(current.id, fields)
                out.changed.append(f"runner:{current.id}")
        out.runner_keys.append(RunnerKey(
            name=spec.name, thumbprint=spec.thumbprint, runner_id=runner_id, path=p.path, blob=p.blob,
            labels=spec.labels, agent_concurrency=spec.agent_concurrency,
        ))
    # Agents were parsed with each runner's stable id; an adopted machine keeps its own.
    stable_to_actual = {
        p.item.runner_id(repo.id): key.runner_id
        for p in parsed.of("runner")
        for key in out.runner_keys
        if key.name == p.item.name and key.runner_id != p.item.runner_id(repo.id)
    }

    # ── agents, pools, workflows
    for kind, backend in (("agent", stores.agents), ("pool", stores.pools), ("workflow", stores.workflows)):
        if backend is None:
            continue
        wanted = {p.id: p for p in parsed.of(kind)}  # type: ignore[arg-type]
        for item_id, p in wanted.items():
            source = repo.source(p.path, commit, p.blob)
            existing = await backend.get(item_id)
            if existing is not None and not _mine(existing, repo.id):
                owner = existing.source.repo_name if getattr(existing, "source", None) else "carrier"
                out.problems.append((p.path, f"{kind} '{item_id}' already exists (from {owner}); not overwritten"))
                failed_paths.add(p.path)
                continue
            try:
                changed = await _upsert(kind, backend, p.item, existing, source, vis, stable_to_actual, stores)
            except VisibilityError as exc:
                out.problems.append((p.path, f"refused: {exc.detail}"))
                failed_paths.add(p.path)
                continue
            except Exception as exc:  # noqa: BLE001 - one bad item must not stop the rest
                logger.exception("definition repo %s: saving %s '%s' failed", repo.id, kind, item_id)
                out.problems.append((p.path, f"could not be saved: {type(exc).__name__}: {str(exc)[:200]}"))
                failed_paths.add(p.path)
                continue
            if changed:
                out.changed.append(f"{kind}:{item_id}")
        await _prune(repo, kind, backend, set(wanted), failed_paths, stores, out)

    await _prune_runners(repo, {k.runner_id for k in out.runner_keys}, failed_paths, stores, out)
    for kind in ("agent", "workflow", "pool", "runner"):
        out.counts[kind + "s"] = len([p for p in parsed.of(kind) if p.path not in failed_paths])  # type: ignore[arg-type]
    return out


async def _upsert(kind: str, backend: Any, item: Any, existing: Any, source: ItemSource, vis: dict[str, Any],
                  runner_map: dict[str, str], stores: Stores) -> bool:
    if kind == "pool":
        return await _upsert_pool(backend, item, existing, source, vis)
    new = item.model_copy(deep=True)
    for k, v in vis.items():
        setattr(new, k, v)
    new.source = source
    if kind == "agent" and new.runner_id in runner_map:
        new.runner_id = runner_map[new.runner_id]
    if stores.check_references is not None:
        await stores.check_references(kind, new)
    if existing is not None:
        # Carrier-local state survives a sync: on/off, limits, grants, creation time.
        if kind == "workflow":
            new.enabled = existing.enabled
        if kind == "agent":
            new.max_concurrency = existing.max_concurrency
        new.grants = list(getattr(existing, "grants", []) or [])
        new.created_at = existing.created_at
        unchanged = (
            canonical(kind, existing) == canonical(kind, new)  # type: ignore[arg-type]
            and _same_source(existing.source, source)
            and all(getattr(existing, k) == v for k, v in vis.items())
        )
        if unchanged:
            return False
        await backend.update(new.id, new)
    else:
        if kind == "agent":
            new.created_at = datetime.now(timezone.utc)
        await backend.create(new)
    if kind == "workflow":
        if stores.scripts is not None:
            from app.application.script_capture import capture_inline_scripts

            await capture_inline_scripts(new.id, new.steps, stores.scripts)
        if stores.refresh_workflow is not None:
            await stores.refresh_workflow(new.id)
    return True


async def _upsert_pool(backend: Any, spec: PoolSpec, existing: Any, source: ItemSource, vis: dict[str, Any]) -> bool:
    from app.domain.models.runtime_pool import PoolMember, RuntimePool

    members = [PoolMember(agent_id=m, added_by=f"repo:{source.repo_id}", added_by_name=source.repo_name)
               for m in spec.members]
    if existing is not None and (
        existing.name == spec.name and existing.description == spec.description
        and existing.member_ids() == spec.members and _same_source(existing.source, source)
        and all(getattr(existing, k) == v for k, v in vis.items())
    ):
        return False
    pool = RuntimePool(id=spec.id, name=spec.name, description=spec.description, source=source, **vis)
    if existing is not None:
        pool.created_at = existing.created_at
        await backend.update(spec.id, pool)
    else:
        await backend.create(pool)
    await backend.set_members(spec.id, members)
    return True


async def _remove(kind: str, backend: Any, item: Any, prune: bool, stores: Stores) -> None:
    if not prune:
        item.source = None
        await backend.update(item.id, item)
        return
    await backend.delete(item.id)
    if kind == "workflow" and stores.refresh_workflow is not None:
        await stores.refresh_workflow(item.id)
    if kind == "agent" and stores.pools is not None:
        from app.application.runtime_pools import drop_agent_everywhere

        await drop_agent_everywhere(stores.pools, item.id)


async def _prune(repo: DefinitionRepo, kind: str, backend: Any, wanted: set[str], failed_paths: set[str],
                 stores: Stores, out: SyncOutcome, *, force: bool | None = None) -> None:
    for item in await _list(backend, kind):  # type: ignore[arg-type]
        if not _mine(item, repo.id) or item.id in wanted:
            continue
        if item.source.path in failed_paths:
            continue  # the file is there but broken: keep the last good version
        prune = repo.prune if force is None else force
        await _remove(kind, backend, item, prune, stores)
        out.changed.append(f"{kind}:{item.id}:{'deleted' if prune else 'detached'}")


async def _prune_runners(repo: DefinitionRepo, keep: set[str], failed_paths: set[str], stores: Stores,
                         out: SyncOutcome, *, force: bool | None = None) -> None:
    for runner in await _list(stores.runners, "runner"):
        if not _mine(runner, repo.id) or runner.id in keep or runner.source.path in failed_paths:
            continue
        prune = repo.prune if force is None else force
        if prune:
            await stores.runners.delete_runner(runner.id)
            if stores.drop_runner is not None:
                await stores.drop_runner(runner.id)
            logger.info("definition repo %s: runner %s revoked (removed from the repository)", repo.id, runner.id)
        else:
            await stores.runners.update_runner(runner.id, {"source": None})
        out.changed.append(f"runner:{runner.id}:{'revoked' if prune else 'detached'}")


async def remove_all(repo: DefinitionRepo, stores: Stores, *, keep_items: bool) -> list[str]:
    """The repository is going away: delete (or detach) everything it brought."""
    out = SyncOutcome()
    for kind, backend in (("workflow", stores.workflows), ("pool", stores.pools), ("agent", stores.agents)):
        if backend is not None:
            await _prune(repo, kind, backend, set(), set(), stores, out, force=not keep_items)
    await _prune_runners(repo, set(), set(), stores, out, force=not keep_items)
    return out.changed
