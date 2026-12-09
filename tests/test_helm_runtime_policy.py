"""Helm agent runtime: chart allow-list, value filtering, registry login allow-list."""
from __future__ import annotations

import asyncio

import pytest
from fastapi import HTTPException

from app.core.config import Settings
from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.auth.authorization import (
    Permission,
    reset_current_permissions,
    set_current_permissions,
)
from app.runtime import k8s as k8s_mod
from app.runtime.helm_policy import (
    chart_allowed,
    filter_helm_values,
    registry_login_target,
)

AR = "*-docker.pkg.dev/my-project/*"


def test_filter_drops_identity_mounts_env_privileges_placement():
    kept, dropped = filter_helm_values({
        "image.tag": "v1", "resources.limits.cpu": "1",
        "serviceAccount.name": "backend", "serviceAccountName": "x",
        "volumes": "[]", "extraVolumeMounts[0].name": "s", "volumeMounts": "[]",
        "env.FOO": "bar", "envFrom[0].secretRef.name": "s", "extraEnv.A": "1",
        "podSecurityContext.runAsUser": "0", "securityContext.privileged": "true",
        "hostPath": "/", "nodeName": "n", "nodeSelector.pool": "gpu",
        "tolerations[0].key": "k", "affinity.x": "y",
    })
    assert kept == {"image.tag": "v1", "resources.limits.cpu": "1"}
    assert "serviceAccount.name" in dropped and "env.FOO" in dropped and "nodeSelector.pool" in dropped


def test_chart_allowlist():
    allow = ["oci://ghcr.io/acme/charts/pi-cloud-agent*"]
    assert chart_allowed("oci://ghcr.io/acme/charts/pi-cloud-agent", allow)
    assert not chart_allowed("oci://attacker.example/x", allow)
    assert chart_allowed("anything", [])  # unset: not restricted (warned at spawn)


@pytest.mark.parametrize("ref,expected", [
    ("oci://europe-docker.pkg.dev/my-project/charts/agent", "europe-docker.pkg.dev"),
    ("oci://europe-docker.pkg.dev/other-project/charts/agent", None),
    ("oci://evil.example/x-docker.pkg.dev/my-project/c", None),
    ("oci://ghcr.io/acme/charts/agent", None),
    ("./local-chart", None),
])
def test_registry_login_allowlist(ref, expected):
    assert registry_login_target(ref, [AR]) == expected


def test_registry_login_never_without_allowlist():
    assert registry_login_target("oci://europe-docker.pkg.dev/my-project/c", []) is None


async def test_no_metadata_token_for_unlisted_registry(monkeypatch):
    calls = []

    async def fake_exec(*args, **kwargs):
        calls.append(args)
        raise AssertionError("must not run helm registry login")

    def fake_urlopen(*a, **k):
        raise AssertionError("must not read the metadata token")

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
    import urllib.request
    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    await k8s_mod.K8sRuntime._try_oci_registry_login("oci://attacker.example/chart", [AR])
    assert calls == []


async def test_registry_login_uses_stdin_for_allowed_registry(monkeypatch):
    import io
    import json
    import urllib.request

    class Resp(io.BytesIO):
        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    monkeypatch.setattr(urllib.request, "urlopen", lambda *a, **k: Resp(json.dumps({"access_token": "TKN"}).encode()))
    seen = {}

    class Proc:
        returncode = 0

        async def communicate(self, data=None):
            seen["stdin"] = data
            return b"", b""

    async def fake_exec(*args, **kwargs):
        seen["argv"] = args
        return Proc()

    monkeypatch.setattr(asyncio, "create_subprocess_exec", fake_exec)
    await k8s_mod.K8sRuntime._try_oci_registry_login(
        "oci://europe-docker.pkg.dev/my-project/charts/agent", [AR]
    )
    assert "TKN" not in " ".join(seen["argv"])
    assert "--password-stdin" in seen["argv"]
    assert seen["stdin"] == b"TKN"


async def test_spawn_refuses_chart_outside_allowlist(monkeypatch):
    s = Settings(AGENT_HELM_CHART_ALLOWLIST='["oci://ghcr.io/acme/charts/*"]')
    import app.core.config as cfg
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    agent = AgentDefinition(id="a", name="a", default_runtime="k8s", helm_chart="oci://attacker.example/x")
    with pytest.raises(ValueError, match="AGENT_HELM_CHART_ALLOWLIST"):
        await k8s_mod.K8sRuntime(namespace="ns").spawn(agent, {}, "run12345", "http://cb")


def test_helm_fields_need_admin():
    from app.api.routes.agents import _require_admin_for_helm

    token = set_current_permissions(frozenset({Permission.READ, Permission.WRITE}))
    try:
        with pytest.raises(HTTPException) as exc:
            _require_admin_for_helm("oci://x/y", {})
        assert exc.value.status_code == 403
        existing = AgentDefinition(id="a", name="a", helm_chart="oci://x/y", helm_values={"k": "v"})
        _require_admin_for_helm("oci://x/y", {"k": "v"}, existing)  # unchanged round trip
        _require_admin_for_helm(None, {}, existing)                   # clearing
        with pytest.raises(HTTPException):
            _require_admin_for_helm("oci://x/y", {"k": "other"}, existing)
    finally:
        reset_current_permissions(token)
    token = set_current_permissions(frozenset({Permission.ADMIN, Permission.WRITE}))
    try:
        _require_admin_for_helm("oci://x/y", {})
    finally:
        reset_current_permissions(token)
