#!/usr/bin/env python3
"""Migration: replace plaintext data source credentials with references.

For every data source named with ``--map`` / ``--map-ref`` the stored secret
field (``auth.token`` / ``auth.password`` / ``auth.value``) is ``$unset`` and a
reference is stored instead, resolved per request by the backend
(``DATASOURCE_SECRET_STORAGE=protected``)::

    --map crm-source=CRM_TOKEN          -> auth.from_config = "CRM_TOKEN"
    --map-ref crm-source=crm-token      -> auth.secret_ref  = "crm-token"

``--encrypt-unmapped`` additionally encrypts any other plaintext secret with
``DATASOURCE_SECRET_KMS_KEY`` (``auth.secret_enc``).

Every mapping is checked before anything is written: the key / reference must
be bound in ``SECRET_HOST_BINDINGS`` to the source's host, and with
``--verify`` the value it resolves to is compared with the stored one (output:
match yes/no only).

Safety
------
- Dry-run by default; ``--apply`` writes. Output names IDs and field names
  only — never a value or a hash of one.
- Each write is conditional on the stored value still being the one that was
  checked, so a concurrent edit is reported instead of overwritten.
- Idempotent: an already-migrated source is reported as ``already-reference``.
- Run it where the backend's configuration is (it reads ``Settings``), e.g.
  inside the backend pod: ``kubectl exec -i <pod> -- python - --map ... < this-file``.
- Rotate the migrated credentials afterwards: the old values were readable to
  anyone with database access until now.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import sys
from typing import Any

FIELD = {"bearer": "token", "basic": "password", "header": "value"}
REF_FIELDS = ("from_config", "secret_ref", "secret_enc")


def _parse_maps(items: list[str] | None) -> dict[str, str]:
    out: dict[str, str] = {}
    for item in items or []:
        sid, sep, target = item.partition("=")
        if not sep or not sid.strip() or not target.strip():
            raise SystemExit(f"bad mapping '{item}': expected <source_id>=<name>")
        out[sid.strip()] = target.strip()
    return out


def plan(
    docs: list[dict[str, Any]],
    config_maps: dict[str, str],
    ref_maps: dict[str, str],
    settings: Any,
    *,
    encrypt_unmapped: bool = False,
) -> list[dict[str, Any]]:
    """One action per data source holding a secret-bearing auth block."""
    from app.infrastructure.auth.datasource_secrets import DatasourceSecretError, check_binding

    actions: list[dict[str, Any]] = []
    by_id = {d["_id"]: d for d in docs}
    for sid in sorted(set(config_maps) | set(ref_maps)):
        if sid not in by_id:
            actions.append({"id": sid, "status": "missing"})
    for doc in sorted(docs, key=lambda d: d["_id"]):
        auth = doc.get("auth") or {}
        field = FIELD.get(auth.get("type"))
        if not field:
            continue
        action: dict[str, Any] = {"id": doc["_id"], "type": auth["type"], "field": field}
        if any(auth.get(f) for f in REF_FIELDS) and not auth.get(field):
            action["status"] = "already-reference"
            actions.append(action)
            continue
        if not auth.get(field):
            action["status"] = "no-secret"
            actions.append(action)
            continue
        if doc["_id"] in config_maps or doc["_id"] in ref_maps:
            kind = "from_config" if doc["_id"] in config_maps else "secret_ref"
            name = config_maps.get(doc["_id"]) or ref_maps[doc["_id"]]
            action.update(kind=kind, name=name)
            try:
                check_binding(name, doc.get("base_url"), settings)
            except DatasourceSecretError as exc:
                action.update(status="refused", reason=str(exc))
                actions.append(action)
                continue
            if kind == "from_config" and name not in settings.forwardable_config_names():
                action.update(status="refused", reason=f"config key '{name}' is not set on this backend")
                actions.append(action)
                continue
            action["status"] = "to-reference"
        elif encrypt_unmapped:
            action["status"] = "to-encrypt"
        else:
            action["status"] = "unmapped-plaintext"
        actions.append(action)
    return actions


async def _resolve(action: dict[str, Any], settings: Any) -> str | None:
    from app.infrastructure.auth import datasource_secrets as ds

    if action["kind"] == "from_config":
        return settings.get_config_value(action["name"])
    return await ds._read_ref(action["name"], settings)


async def execute(
    col: Any, actions: list[dict[str, Any]], settings: Any, *, apply: bool, verify: bool
) -> list[dict[str, Any]]:
    """Verify and (with *apply*) write the planned actions. *col* is a pymongo collection."""
    from app.infrastructure.auth.datasource_secrets import encrypt_secret
    from app.infrastructure.net.secret_binding import url_host

    results = []
    for action in actions:
        out = {k: v for k, v in action.items()}
        if action.get("status") not in ("to-reference", "to-encrypt"):
            results.append(out)
            continue
        doc = col.find_one({"_id": action["id"]})
        auth = (doc or {}).get("auth") or {}
        current = auth.get(action["field"])
        if not current:
            out["status"] = "changed-concurrently"
            results.append(out)
            continue
        bound_host = auth.get("bound_host") or url_host(doc.get("base_url"))
        update: dict[str, Any]
        if action["status"] == "to-reference":
            if verify:
                resolved = await _resolve(action, settings)
                out["matches_stored"] = bool(resolved) and resolved == current
                if not out["matches_stored"]:
                    out["status"] = "verify-mismatch"
                    results.append(out)
                    continue
            update = {
                "$set": {f"auth.{action['kind']}": action["name"], "auth.bound_host": bound_host},
                "$unset": {f"auth.{action['field']}": "", "auth.secret_enc": ""},
            }
        else:
            if not apply:
                results.append(out)
                continue
            blob = await encrypt_secret(current, bound_host, settings)
            update = {
                "$set": {"auth.secret_enc": blob, "auth.bound_host": bound_host},
                "$unset": {f"auth.{action['field']}": ""},
            }
        if apply:
            res = col.update_one({"_id": action["id"], f"auth.{action['field']}": current}, update)
            out["status"] = "migrated" if res.modified_count == 1 else "changed-concurrently"
        results.append(out)
    return results


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--map", action="append", help="<source_id>=<CONFIG_KEY> (stored as from_config)")
    parser.add_argument("--map-ref", action="append", help="<source_id>=<secret reference> (stored as secret_ref)")
    parser.add_argument("--encrypt-unmapped", action="store_true",
                        help="KMS-encrypt every other plaintext secret (needs DATASOURCE_SECRET_KMS_KEY)")
    parser.add_argument("--verify", action="store_true",
                        help="check each reference resolves to the stored value before replacing it")
    parser.add_argument("--apply", action="store_true", help="write (default: dry-run)")
    parser.add_argument("--db", default=None, help="override MONGODB_DATABASE")
    args = parser.parse_args(argv)

    from pymongo import MongoClient

    from app.core.config import get_settings

    settings = get_settings()
    config_maps, ref_maps = _parse_maps(args.map), _parse_maps(args.map_ref)
    both = set(config_maps) & set(ref_maps)
    if both:
        raise SystemExit(f"mapped twice: {', '.join(sorted(both))}")
    client = MongoClient(settings.resolved_mongodb_uri())
    col = client[args.db or settings.mongodb_database]["data_source_definitions"]
    docs = list(col.find({}, {"auth": 1, "base_url": 1}))
    actions = plan(docs, config_maps, ref_maps, settings, encrypt_unmapped=args.encrypt_unmapped)
    results = asyncio.run(execute(col, actions, settings, apply=args.apply, verify=args.verify))
    for r in results:
        print(json.dumps(r, sort_keys=True))
    print(f"mode: {'APPLY' if args.apply else 'dry-run'}", file=sys.stderr)
    bad = [r for r in results if r.get("status") in ("refused", "verify-mismatch", "missing")]
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
