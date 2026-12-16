"""How big a dependency update a pull request is: ``patch`` | ``minor`` | ``major``.

Sources, most reliable first:

1. **Dependabot commit metadata.** Dependabot writes a YAML block into the
   head commit's message, one entry per dependency::

       updated-dependencies:
       - dependency-name: websockets
         dependency-version: '17.4'
         dependency-type: direct:production
         update-type: version-update:semver-minor

   The largest update of all listed dependencies wins.
2. **Group name.** A Dependabot group that only allows some update types
   (``update-types: [minor, patch]`` in ``dependabot.yml``) is named in the
   branch (``dependabot/<ecosystem>/<group>-<hash>``) and the title ("Bump the
   <group> group ..."). The policy maps such group names to a type.
3. **Title.** "Bump X from 1.2.3 to 1.3.0" (also "Update X requirement from
   ... to ..."): the versions are compared.

Anything not settled by one of these is treated as ``major`` (source
``fallback``), so an unrecognised update is never auto-merged. Versions below
1.0 are conservative too: a change of the first non-zero component counts as
major (``0.4 -> 0.5`` is major, ``0.4.1 -> 0.4.2`` is minor).
"""
from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Mapping

PATCH, MINOR, MAJOR = "patch", "minor", "major"
UPDATE_TYPES = (PATCH, MINOR, MAJOR)
_RANK = {PATCH: 0, MINOR: 1, MAJOR: 2}

_META_RE = re.compile(r"update-type:\s*['\"]?version-update:semver-(patch|minor|major)", re.IGNORECASE)
_GROUP_TITLE_RE = re.compile(r"\bthe\s+([\w.-]+)\s+group\b", re.IGNORECASE)
_BUMP_TITLE_RE = re.compile(
    r"\b(?:bump|update)\s+(?P<dep>\S+)(?:\s+requirement)?\s+from\s+(?P<old>\S+)\s+to\s+(?P<new>\S+)",
    re.IGNORECASE,
)
_HASH_SUFFIX_RE = re.compile(r"-[0-9a-f]{6,}$")
_VERSION_RE = re.compile(r"^v?(\d+(?:\.\d+)*)")


@dataclass(frozen=True)
class UpdateType:
    value: str   # patch | minor | major
    source: str  # metadata | group | title | fallback

    def to_dict(self) -> dict[str, str]:
        return {"update_type": self.value, "update_type_source": self.source}


def _largest(types: list[str]) -> str:
    return max(types, key=lambda t: _RANK[t])


def from_commit_message(message: str | None) -> str | None:
    found = [m.lower() for m in _META_RE.findall(message or "")]
    return _largest(found) if found else None


def group_of(branch: str | None, title: str | None) -> str | None:
    match = _GROUP_TITLE_RE.search(title or "")
    if match:
        return match.group(1).lower()
    if branch and branch.startswith("dependabot/"):
        last = branch.rsplit("/", 1)[-1]
        stripped = _HASH_SUFFIX_RE.sub("", last)
        if stripped != last:
            return stripped.lower()
    return None


def _version(text: str) -> tuple[int, ...] | None:
    match = _VERSION_RE.match(text.strip().strip("'\"`,"))
    if not match:
        return None
    return tuple(int(p) for p in match.group(1).split("."))


def compare_versions(old: str, new: str) -> str | None:
    """The semver step from *old* to *new*, or ``None`` if either is no version."""
    a, b = _version(old), _version(new)
    if a is None or b is None:
        return None
    width = max(len(a), len(b), 3)
    a = a + (0,) * (width - len(a))
    b = b + (0,) * (width - len(b))
    if a == b:
        return None
    first = next(i for i in range(width) if a[i] != b[i])
    # The leading non-zero component is the "major" one (0.x is unstable).
    lead = next((i for i in range(width) if a[i] or b[i]), 0)
    if first <= lead:
        return MAJOR
    return MINOR if first == lead + 1 else PATCH


def from_title(title: str | None) -> str | None:
    match = _BUMP_TITLE_RE.search(title or "")
    if not match:
        return None
    return compare_versions(match.group("old"), match.group("new"))


def detect(
    *,
    title: str | None,
    branch: str | None,
    commit_message: str | None = None,
    groups: Mapping[str, str] | None = None,
) -> UpdateType:
    """The update type of a pull request; ``major`` when unsure."""
    meta = from_commit_message(commit_message)
    if meta:
        return UpdateType(meta, "metadata")
    group = group_of(branch, title)
    mapped = (groups or {}).get(group or "")
    if group and mapped in UPDATE_TYPES:
        return UpdateType(mapped, "group")
    titled = from_title(title)
    if titled:
        return UpdateType(titled, "title")
    return UpdateType(MAJOR, "fallback")
