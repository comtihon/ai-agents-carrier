"""What the helm agent runtime may deploy, and with which values.

An agent definition names a chart and ``--set`` values; whoever may edit an
agent could otherwise deploy any chart with any pod spec — another
ServiceAccount (and its cloud identity), Secret volumes, host paths, a chosen
node. Three rules close that:

* the chart must match ``AGENT_HELM_CHART_ALLOWLIST`` (fnmatch globs; unset
  keeps the old "any chart" behaviour, with a warning);
* ``helm_values`` keys that shape identity, mounts, environment, privileges or
  placement are dropped, whatever the chart (the backend still sets its own
  ``serviceAccount.*`` / ``env.*``);
* the backend logs helm in to an OCI registry with its own Workload Identity
  token only for registries matching ``AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST``
  (empty: never), so a chart reference can no longer send that token to an
  arbitrary host.
"""
from __future__ import annotations

import fnmatch
import re
from typing import Any

# A key is dropped when any dotted segment matches (case-insensitive).
_FORBIDDEN_SEGMENTS = re.compile(
    r"^(serviceaccount|serviceaccountname|automountserviceaccounttoken|volumes?|volumemounts?|"
    r"extravolumes?|extravolumemounts?|env|envfrom|extraenv|extraenvfrom|hostpath|hostnetwork|"
    r"hostpid|hostipc|securitycontext|podsecuritycontext|containersecuritycontext|privileged|"
    r"nodename|nodeselector|tolerations|affinity|initcontainers|sidecars|extracontainers)(\[.*\])?$",
    re.IGNORECASE,
)


def forbidden_value_key(key: str) -> bool:
    return any(_FORBIDDEN_SEGMENTS.match(seg) for seg in str(key).split("."))


def filter_helm_values(values: dict[str, Any] | None) -> tuple[dict[str, Any], list[str]]:
    """``(kept, dropped key names)`` for an agent's ``helm_values``."""
    kept: dict[str, Any] = {}
    dropped: list[str] = []
    for key, value in (values or {}).items():
        if forbidden_value_key(key):
            dropped.append(key)
        else:
            kept[key] = value
    return kept, dropped


def chart_allowed(chart: str, allowlist: list[str] | None) -> bool:
    """Whether *chart* may be deployed. ``None``/empty list: not restricted."""
    if not allowlist:
        return True
    return any(fnmatch.fnmatchcase(chart, pattern) for pattern in allowlist)


def registry_login_target(chart_ref: str, allowlist: list[str] | None) -> str | None:
    """The registry host to log in to for *chart_ref*, or ``None`` to skip.

    Matched as ``<host>/<path>`` (without ``oci://``) so an allow-list entry
    can pin a project, e.g. ``*-docker.pkg.dev/<project>/*``.
    """
    if not chart_ref.startswith("oci://") or not allowlist:
        return None
    ref = chart_ref[len("oci://"):]
    host = ref.split("/", 1)[0]
    if not host or "@" in host:
        return None
    path = ref.split("/", 1)[1] if "/" in ref else ""
    for pattern in allowlist:
        # Host and path are matched separately so a "*" in the host part can
        # never swallow a "/" (evil.example/x-docker.pkg.dev/... must not match).
        host_pat, _, path_pat = pattern.partition("/")
        if fnmatch.fnmatchcase(host, host_pat) and fnmatch.fnmatchcase(path, path_pat or "*"):
            return host
    return None
