"""DATASOURCE_SECRET_STORAGE=protected: references / ciphertext, resolved per request."""
from __future__ import annotations

import importlib.util
import json
from pathlib import Path

import pytest

from app.core.config import Settings
from app.core.secrets import SecretProvider
from app.domain.models.data_source_definition import BasicAuth, BearerAuth, DataSourceDefinition
from app.infrastructure.auth import datasource_secrets as ds
from app.infrastructure.auth.config_secrets import AuthFromConfigError, resolve_auth_from_config
from app.infrastructure.datasources.executor import build_auth_headers
from app.infrastructure.gcp import rest


class FakeKms:
    """Reversible fake: ciphertext embeds the AAD, decrypt refuses another one."""

    def __init__(self) -> None:
        self.calls: list[str] = []

    def encrypt(self, key, plaintext, aad):
        self.calls.append("encrypt")
        return b"CT|" + aad + b"|" + plaintext[::-1]

    def decrypt(self, key, ciphertext, aad):
        self.calls.append("decrypt")
        _, got_aad, body = ciphertext.split(b"|", 2)
        if got_aad != aad:
            raise rest.GcpError("decrypt: HTTP 400")
        return body[::-1]


@pytest.fixture
def kms():
    fake = FakeKms()
    rest.set_gcp_client(fake)  # type: ignore[arg-type]
    yield fake
    rest.set_gcp_client(None)


@pytest.fixture
def settings(monkeypatch):
    s = Settings(
        DATASOURCE_SECRET_STORAGE="protected",
        DATASOURCE_SECRET_KMS_KEY="projects/p/locations/l/keyRings/r/cryptoKeys/k",
        SECRET_HOST_BINDINGS=json.dumps({"CRM_TOKEN": ["api.crm.example"], "crm-ref": ["api.crm.example"]}),
    )
    monkeypatch.setenv("CRM_TOKEN", "tok-from-config")
    import app.core.config as cfg
    import app.infrastructure.auth.config_secrets as cs

    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(ds, "get_settings", lambda: s)
    monkeypatch.setattr(cs, "get_settings", lambda: s)
    ds._set_ref_provider(SecretProvider(
        source="gsm", refs={}, project="p", environ={},
        fetcher=lambda v: {"projects/p/secrets/crm-ref/versions/latest": "tok-from-gsm"}[v],
    ))
    yield s
    ds._set_ref_provider(None)


def test_write_path_stores_reference_not_value(settings):
    stored = resolve_auth_from_config(
        {"type": "bearer", "from_config": "CRM_TOKEN"}, settings, "https://api.crm.example/v3"
    )
    assert stored == {"type": "bearer", "from_config": "CRM_TOKEN", "token": ""}
    assert "tok-from-config" not in json.dumps(stored)


def test_write_path_refuses_unbound_or_foreign_host(settings):
    with pytest.raises(AuthFromConfigError):
        resolve_auth_from_config({"type": "bearer", "from_config": "CRM_TOKEN"}, settings, "https://evil.example")
    with pytest.raises(AuthFromConfigError):
        resolve_auth_from_config({"type": "bearer", "secret_ref": "unbound-secret"}, settings, "https://api.crm.example")
    with pytest.raises(AuthFromConfigError):
        resolve_auth_from_config({"type": "bearer", "from_config": "NOT_SET_TOKEN"}, settings, "https://api.crm.example")


def test_secret_ref_needs_protected_mode():
    with pytest.raises(AuthFromConfigError):
        resolve_auth_from_config({"type": "bearer", "secret_ref": "x"}, Settings(), "https://h")


async def test_request_path_resolves_reference_and_checks_host(settings):
    auth = BearerAuth(from_config="CRM_TOKEN", bound_host="api.crm.example")
    headers = await build_auth_headers(auth, url="https://api.crm.example/x")
    assert headers == {"Authorization": "Bearer tok-from-config"}
    assert auth.token == ""  # the stored object is not filled in
    with pytest.raises(ds.DatasourceSecretError):
        await build_auth_headers(auth, url="https://evil.example/x")


async def test_request_path_secret_ref(settings):
    auth = BasicAuth(username="svc", secret_ref="crm-ref")
    headers = await build_auth_headers(auth, url="https://api.crm.example/")
    import base64
    assert headers["Authorization"] == "Basic " + base64.b64encode(b"svc:tok-from-gsm").decode()


async def test_typed_secret_is_encrypted_and_host_bound(settings, kms):
    defn = DataSourceDefinition.model_validate({
        "id": "s1", "name": "s1", "base_url": "https://api.crm.example",
        "auth": {"type": "bearer", "token": "typed-secret", "bound_host": "api.crm.example"},
    })
    protected = await ds.protect_definition(defn, settings)
    assert protected.auth.token == ""
    assert protected.auth.secret_enc.startswith("kms1:")
    assert "typed-secret" not in protected.model_dump_json()
    headers = await build_auth_headers(protected.auth, url="https://api.crm.example/a")
    assert headers == {"Authorization": "Bearer typed-secret"}
    # Ciphertext copied into a source bound to another host does not decrypt.
    moved = protected.auth.model_copy(update={"bound_host": "evil.example"})
    with pytest.raises(rest.GcpError):
        await build_auth_headers(moved, url="https://evil.example/a")


async def test_plaintext_mode_is_unchanged(kms):
    s = Settings()
    defn = DataSourceDefinition.model_validate({
        "id": "s1", "name": "s1", "base_url": "https://h", "auth": {"type": "bearer", "token": "t"},
    })
    assert (await ds.protect_definition(defn, s)).auth.token == "t"
    assert kms.calls == []


def test_auth_needs_a_secret_source():
    with pytest.raises(ValueError):
        BearerAuth()
    assert BearerAuth(from_config="K").token == ""


# ── migration script ──────────────────────────────────────────────────────


def _load_migration():
    path = Path(__file__).resolve().parents[1] / "scripts/migrations/2026-12-10_datasource_secrets_to_references.py"
    spec = importlib.util.spec_from_file_location("ds_migration", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)  # type: ignore[union-attr]
    return mod


class FakeCol:
    def __init__(self, docs):
        self.docs = {d["_id"]: json.loads(json.dumps(d)) for d in docs}
        self.updates = []

    def find_one(self, q):
        return self.docs.get(q["_id"])

    def update_one(self, flt, update):
        self.updates.append((flt, update))
        doc = self.docs[flt["_id"]]
        field = [k for k in flt if k.startswith("auth.")][0].split(".", 1)[1]

        class R:
            modified_count = 0

        if doc["auth"].get(field) != flt[f"auth.{field}"]:
            return R()
        for k, v in update.get("$set", {}).items():
            doc["auth"][k.split(".", 1)[1]] = v
        for k in update.get("$unset", {}):
            doc["auth"].pop(k.split(".", 1)[1], None)
        R.modified_count = 1
        return R()


DOCS = [
    {"_id": "crm", "base_url": "https://api.crm.example/v3", "auth": {"type": "bearer", "token": "tok-from-config"}},
    {"_id": "jira", "base_url": "https://api.crm.example", "auth": {"type": "basic", "username": "u", "password": "other"}},
    {"_id": "evil", "base_url": "https://evil.example", "auth": {"type": "bearer", "token": "x"}},
    {"_id": "done", "base_url": "https://api.crm.example", "auth": {"type": "bearer", "from_config": "CRM_TOKEN"}},
    {"_id": "open", "base_url": "https://h", "auth": {"type": "none"}},
]


async def test_migration_dry_run_changes_nothing(settings, capsys):
    mig = _load_migration()
    col = FakeCol(DOCS)
    actions = mig.plan(list(col.docs.values()), {"crm": "CRM_TOKEN", "evil": "CRM_TOKEN", "jira": "CRM_TOKEN"}, {}, settings)
    by_id = {a["id"]: a for a in actions}
    assert by_id["crm"]["status"] == "to-reference"
    assert by_id["evil"]["status"] == "refused"
    assert by_id["done"]["status"] == "already-reference"
    assert "open" not in by_id
    results = await mig.execute(col, actions, settings, apply=False, verify=True)
    res = {r["id"]: r for r in results}
    assert res["crm"]["matches_stored"] is True
    assert res["jira"]["status"] == "verify-mismatch"
    assert col.updates == []
    out = json.dumps(results)
    for value in ("tok-from-config", "other"):
        assert value not in out


async def test_migration_apply_unsets_plaintext(settings):
    mig = _load_migration()
    col = FakeCol(DOCS)
    actions = mig.plan(list(col.docs.values()), {"crm": "CRM_TOKEN"}, {}, settings)
    results = await mig.execute(col, actions, settings, apply=True, verify=True)
    assert {r["id"]: r["status"] for r in results}["crm"] == "migrated"
    auth = col.docs["crm"]["auth"]
    assert "token" not in auth
    assert auth["from_config"] == "CRM_TOKEN"
    assert auth["bound_host"] == "api.crm.example"
    # Idempotent.
    again = mig.plan(list(col.docs.values()), {"crm": "CRM_TOKEN"}, {}, settings)
    assert {a["id"]: a["status"] for a in again}["crm"] == "already-reference"
