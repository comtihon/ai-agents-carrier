"""Does this Cloud Run instance's revision serve all of its service's traffic?

The instance takeover (``app.application.instance_takeover``) claims only
when it does: a revision deployed with ``--no-traffic``, a tagged preview, a
rolled-back revision, or a new revision before traffic moved to it must
never displace the instance that serves.

One GET on the Cloud Run Admin API v2 (``projects/*/locations/*/services/*``)
with the ambient credential (``google.auth.default()``, like
``app.infrastructure.gcp.rest``). The service account needs
``run.services.get`` on the service (``roles/run.viewer``). The project and
region come from the metadata server, once.
"""
from __future__ import annotations

import asyncio
import logging
from typing import Any

from app.infrastructure.gcp.rest import GcpError, GcpRestClient, get_gcp_client

logger = logging.getLogger(__name__)

_RUN = "https://run.googleapis.com/v2"
_METADATA = "http://metadata.google.internal/computeMetadata/v1"
_METADATA_TIMEOUT = 5


def _short(name: str | None) -> str:
    """``projects/p/locations/r/services/s/revisions/x`` and ``x`` both give ``x``."""
    return (name or "").rstrip("/").rsplit("/", 1)[-1]


def _metadata(path: str) -> str:
    import requests

    try:
        resp = requests.get(f"{_METADATA}/{path}", headers={"Metadata-Flavor": "Google"}, timeout=_METADATA_TIMEOUT)
    except Exception as exc:  # noqa: BLE001
        raise GcpError(f"metadata {path}: {type(exc).__name__}") from None
    if resp.status_code >= 400:
        raise GcpError(f"metadata {path}: HTTP {resp.status_code}")
    return resp.text.strip()


def revision_serves_all_traffic(service: dict[str, Any], revision: str) -> bool:
    """Whether *revision* gets 100% of *service*'s traffic and no rollout is in progress.

    ``trafficStatuses`` is what Cloud Run actually routes (``traffic`` is
    only what was asked for). A ``LATEST`` entry without a revision name
    means ``latestReadyRevision``.
    """
    condition = service.get("terminalCondition") or {}
    if condition.get("state") != "CONDITION_SUCCEEDED":
        return False
    latest = _short(service.get("latestReadyRevision"))
    mine = _short(revision)
    percent = 0
    for status in service.get("trafficStatuses") or []:
        target = _short(status.get("revision"))
        if not target and str(status.get("type") or "").endswith("_LATEST"):
            target = latest
        if target == mine:
            percent += int(status.get("percent") or 0)
    return percent >= 100


class CloudRunTrafficCheck:
    """``await check()`` → True when this revision serves 100%; raises GcpError when it cannot tell."""

    def __init__(
        self,
        service: str,
        revision: str,
        *,
        project: str | None = None,
        region: str | None = None,
        client: GcpRestClient | None = None,
    ) -> None:
        self.service = service
        self.revision = revision
        self._project = project
        self._region = region
        self._client = client

    def _location(self) -> tuple[str, str]:
        if not self._project:
            self._project = _metadata("project/project-id")
        if not self._region:
            # "projects/123456789/regions/europe-west3"
            self._region = _short(_metadata("instance/region"))
        return self._project, self._region

    def _check(self) -> bool:
        project, region = self._location()
        name = f"projects/{project}/locations/{region}/services/{self.service}"
        client = self._client or get_gcp_client()
        return revision_serves_all_traffic(client.get_json(f"{_RUN}/{name}", f"get {name}"), self.revision)

    async def __call__(self) -> bool:
        return await asyncio.to_thread(self._check)


__all__ = ["CloudRunTrafficCheck", "revision_serves_all_traffic"]
