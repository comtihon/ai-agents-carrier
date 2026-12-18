"""Changes to items that came from a definition repository.

Every write path (REST routes, management tools) calls these before it saves:

* :func:`before_save` — an edit of an agent or workflow: allowed as is when it
  changes nothing the repository defines (turning it on/off, a limit, the
  layout); refused for a read-only repository; for a read-write one committed
  and pushed first, and the new item stamped with the new commit;
* :func:`before_delete` — the same for a deletion;
* :func:`refuse_if_managed` — pools and runners: never changed in carrier.

The caller has already checked the user may edit the item (the ordinary rules).
"""

from __future__ import annotations

from typing import Any

from app.application.definition_repos.parser import canonical
from app.application.definition_repos.service import Author, RepoError
from app.domain.models.definition_repo import ItemKind

__all__ = ["RepoError", "before_save", "before_delete", "refuse_if_managed"]

_OWNERSHIP = ("visibility", "team_id", "owner_id", "owner_name")


def _author() -> Author:
    from app.infrastructure.auth.authorization import get_current_subject

    subject = get_current_subject()
    if subject is None:
        return Author(id=None, name="carrier")
    return Author(id=subject.id, name=subject.name or "carrier user")


def _service(container: Any) -> Any:
    getter = getattr(container, "definition_repo_service", None)
    return getter() if callable(getter) else None


async def before_save(container: Any, kind: ItemKind, existing: Any, new: Any,
                      requested_visibility: str | None = None) -> None:
    """Check (and for a read-write repository, write back) an edit; updates *new* in place."""
    src = getattr(existing, "source", None)
    if src is None:
        new.source = None
        return
    svc = _service(container)
    if svc is None or await svc.backend.get(src.repo_id) is None:
        new.source = None  # its repository is gone: an ordinary item now
        return
    if requested_visibility is not None and requested_visibility != existing.visibility:
        raise RepoError(f"{kind} '{existing.id}' gets its visibility from repository '{src.repo_name}'", 403)
    for field in _OWNERSHIP:
        setattr(new, field, getattr(existing, field))
    if canonical(kind, existing) == canonical(kind, new):
        new.source = src
        return
    new.source = await svc.write_back(kind, existing, new, _author())


async def before_delete(container: Any, kind: ItemKind, existing: Any) -> None:
    src = getattr(existing, "source", None)
    if src is None:
        return
    svc = _service(container)
    if svc is None:
        return
    await svc.write_back(kind, existing, None, _author())


def refuse_if_managed(kind: str, existing: Any) -> None:
    src = getattr(existing, "source", None)
    if src is not None:
        raise RepoError(f"{kind} '{getattr(existing, 'id', '')}' is managed by repository '{src.repo_name}': change it in git", 403)
