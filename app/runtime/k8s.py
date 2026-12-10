from __future__ import annotations

import asyncio
import logging
from typing import TYPE_CHECKING, Any

import httpx

from app.runtime.base import AgentRuntime

if TYPE_CHECKING:
    from app.domain.models.agent_definition import AgentDefinition

logger = logging.getLogger(__name__)

_AGENT_PORT = 8000
_HEALTH_TIMEOUT = 60.0        # seconds to wait for the Helm release to become healthy
_HEALTH_POLL_INTERVAL = 2.0


class K8sRuntime(AgentRuntime):
    """Spawn the agent via Helm upgrade --install.

    The Helm chart contains the image and all static configuration.
    Only ``agent_def.helm_chart`` (chart reference) and
    ``agent_def.helm_values`` (value overrides) are required.

    Dynamic values injected at deploy time
    ----------------------------------------
    env.AGENT_PORT            — fixed to 8000
    env.BACKEND_CALLBACK_URL  — backend base URL for agent callbacks
    env.RUN_ID                — workflow run identifier
    serviceAccount.*          — only when the deployment names an existing KSA
    agentIdentity.*           — with AGENT_IDENTITY_POD_TOKENS / _REQUIRED

    Service URL convention
    ----------------------
    The release name is ``agent-<agent_id[:20]>-<run_id[:8]>``.
    The chart is expected to create a ClusterIP Service named after the
    release.  The agent URL is therefore::

        http://<release_name>.<namespace>.svc.cluster.local:8000
    """

    def __init__(
        self,
        namespace: str = "default",
        callback_override_url: str | None = None,
        service_account: str | None = None,
    ) -> None:
        self._namespace = namespace
        self._callback_override_url = callback_override_url
        self._service_account = service_account
        # Maps agent_url → release_name
        self._releases: dict[str, str] = {}

    def rewrite_callback_url(self, callback_base_url: str) -> str:
        """Return the effective callback URL for the agent.

        When ``callback_override_url`` is set (e.g. an internal cluster URL),
        it takes precedence over the externally-visible ``callback_base_url``.
        """
        return self._callback_override_url if self._callback_override_url else callback_base_url

    def _release_name(self, agent_def: "AgentDefinition", run_id: str) -> str:
        return f"agent-{agent_def.id[:20]}-{run_id[:8]}"

    async def spawn(
        self,
        agent_def: "AgentDefinition",
        step: dict[str, Any],
        run_id: str,
        callback_base_url: str,
        extra_env: dict[str, str] | None = None,
    ) -> str:
        """Deploy the agent via ``helm upgrade --install`` and return its URL.

        Raises
        ------
        ValueError
            When ``agent_def.helm_chart`` is not set.
        RuntimeError
            When the ``helm`` CLI invocation fails or the agent does not
            become healthy within ``_HEALTH_TIMEOUT`` seconds.
        """
        if not agent_def.helm_chart:
            raise ValueError(
                f"K8sRuntime: agent '{agent_def.id}' has no helm_chart configured. "
                "Set AgentDefinition.helm_chart to the chart OCI ref or local path."
            )

        release_name = self._release_name(agent_def, run_id)

        from app.core.config import get_settings
        from app.runtime.helm_policy import chart_allowed, filter_helm_values

        settings = get_settings()
        allowlist = settings.agent_helm_chart_allowlist
        if not chart_allowed(agent_def.helm_chart, allowlist):
            raise ValueError(
                f"K8sRuntime: chart '{agent_def.helm_chart}' of agent '{agent_def.id}' is not "
                "in AGENT_HELM_CHART_ALLOWLIST"
            )
        if not allowlist:
            logger.warning(
                "K8sRuntime: AGENT_HELM_CHART_ALLOWLIST is empty — any chart may be deployed; "
                "set it to the charts agents are meant to use"
            )
        helm_values, dropped = filter_helm_values(agent_def.helm_values)
        if dropped:
            logger.warning(
                "K8sRuntime: agent '%s' helm_values keys ignored (identity, mounts, env, "
                "privileges and placement are not the agent's to set): %s",
                agent_def.id, ", ".join(sorted(dropped)),
            )

        # Build --set arguments from helm_values plus runtime overrides.
        # Skip dict values — they can't be serialised to --set and indicate a
        # corrupted/nested helm_values document (e.g. from a bad $set path).
        set_args: list[str] = []
        for key, value in helm_values.items():
            if isinstance(value, dict):
                continue
            set_args += ["--set", f"{key}={value}"]
        # Run the pod as an existing KSA rather than one the chart invents, so it
        # inherits that account's Workload Identity annotation and RBAC. Skipped
        # when the agent's own helm_values already say something about
        # serviceAccount — that loop ran first, and it is the more specific
        # statement of intent.
        if self._service_account and not any(a.startswith("serviceAccount.") for a in set_args):
            set_args += ["--set", "serviceAccount.create=false"]
            set_args += ["--set", f"serviceAccount.name={self._service_account}"]

        # Agent identity: after the agent's own values, so they cannot turn it off.
        if getattr(settings, "agent_identity_pod_tokens", False) or getattr(settings, "agent_identity_required", False):
            set_args += ["--set", "agentIdentity.enabled=true"]
            set_args += ["--set-string", f"agentIdentity.audience={settings.agent_identity_audience}"]

        set_args += ["--set", f"env.AGENT_PORT={_AGENT_PORT}"]
        effective_url = self.rewrite_callback_url(callback_base_url)
        set_args += ["--set", f"env.BACKEND_CALLBACK_URL={effective_url}"]
        set_args += ["--set", f"env.RUN_ID={run_id}"]
        for k, v in (extra_env or {}).items():
            set_args += ["--set-string", f"env.{k}={v}"]

        # PVC addon: create PVC and inject volumes/volumeMounts
        pvc_mount_point = (step or {}).get("pvc_mount_point") if step else None
        if pvc_mount_point and self._is_k8s_available():
            pvc_name = (step or {}).get("pvc_name") or f"pvc-{run_id[:12]}"
            from app.runtime.pvc_manager import PvcManager, is_valid_pvc_name
            if not is_valid_pvc_name(pvc_name):
                pvc_name = f"pvc-{run_id[:12]}"
            await PvcManager(self._namespace).create_pvc(pvc_name)
            import json as _json
            volumes_json = _json.dumps([{"name": "pvc-vol", "persistentVolumeClaim": {"claimName": pvc_name}}])
            mounts_json = _json.dumps([{"name": "pvc-vol", "mountPath": pvc_mount_point}])
            set_args += ["--set-json", f"volumes={volumes_json}"]
            set_args += ["--set-json", f"volumeMounts={mounts_json}"]

        cmd = [
            "helm", "upgrade", "--install",
            release_name,
            agent_def.helm_chart,
            "--namespace", self._namespace,
            "--wait",          # wait for the rollout to complete
            "--timeout", "300s",  # 120s was too short for fresh image pulls (~554MB)
            *set_args,
        ]

        logger.info(
            "K8sRuntime: helm upgrade --install '%s' chart='%s' (run_id=%s)",
            release_name, agent_def.helm_chart, run_id,
        )

        await self._try_oci_registry_login(
            agent_def.helm_chart, settings.agent_helm_registry_login_allowlist
        )

        _helm_retries = 3
        _helm_retry_delay = 10.0
        _extended_health_timeout = False  # set True when helm timed out but pod still initialising
        for _attempt in range(_helm_retries):
            proc = await asyncio.create_subprocess_exec(
                *cmd,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )
            stdout, stderr = await proc.communicate()
            if proc.returncode == 0:
                break
            stderr_text = stderr.decode()
            if "another operation" in stderr_text and _attempt < _helm_retries - 1:
                logger.warning(
                    "K8sRuntime: helm upgrade for '%s' blocked by concurrent operation — "
                    "unlocking stale lock then retrying (attempt %d/%d)",
                    release_name, _attempt + 1, _helm_retries,
                )
                await self._unlock_helm_release(release_name)
                await asyncio.sleep(_helm_retry_delay)
                continue
            if "context deadline exceeded" in stderr_text:
                # Helm timed out waiting for the rollout. Check whether the pod
                # is still initialising (image pull, ContainerCreating) or is in
                # a terminal bad state (CrashLoopBackOff, OOMKilled, not found).
                pod_status = await self._get_pod_status(release_name)
                logger.warning(
                    "K8sRuntime: helm timeout for '%s' — pod_status=%r",
                    release_name, pod_status,
                )
                _BAD_STATES = {
                    "CrashLoopBackOff", "OOMKilled", "Error", "OOMKilling",
                    "ImagePullBackOff", "ErrImagePull", "InvalidImageName",
                    "Evicted", "not_found",
                }
                if pod_status in _BAD_STATES:
                    raise RuntimeError(
                        f"K8sRuntime: helm upgrade timed out for release '{release_name}' "
                        f"and pod is in terminal state (pod_status={pod_status!r}). "
                        f"Helm error: {stderr_text.strip()}"
                    )
                # Pod still starting — fall through to health polling with extended timeout.
                logger.info(
                    "K8sRuntime: helm timed out but pod still initialising (status=%r) — "
                    "skipping helm wait, polling /health directly for '%s'",
                    pod_status, release_name,
                )
                _extended_health_timeout = True
                break
            raise RuntimeError(
                f"K8sRuntime: helm upgrade failed for release '{release_name}':\n"
                f"{stderr_text}"
            )

        # Discover the Service created by this Helm release.  Helm charts typically
        # name services as "{release_name}-{chart_name}", so we look up by the
        # standard app.kubernetes.io/instance label rather than hard-coding the suffix.
        agent_url = await self._discover_service_url(release_name)
        self._releases[agent_url] = release_name
        logger.info("K8sRuntime: release '%s' deployed at %s", release_name, agent_url)

        # Poll GET /health until the agent service is reachable.
        # When helm timed out but the pod was still pulling/initialising, use a
        # longer timeout so a slow image pull doesn't cause a false failure.
        health_timeout = float(agent_def.health_timeout or _HEALTH_TIMEOUT)
        if _extended_health_timeout:
            health_timeout = max(health_timeout, 300.0)
        loop = asyncio.get_event_loop()
        deadline = loop.time() + health_timeout
        async with httpx.AsyncClient() as client:
            while loop.time() < deadline:
                try:
                    resp = await client.get(f"{agent_url}/health", timeout=2.0)
                    if resp.status_code == 200:
                        logger.info(
                            "K8sRuntime: agent at %s is healthy", agent_url
                        )
                        return agent_url
                except Exception:
                    pass
                await asyncio.sleep(_HEALTH_POLL_INTERVAL)

        # Agent did not become healthy — clean up and raise.
        await self.terminate(agent_url)
        raise RuntimeError(
            f"K8sRuntime: agent at {agent_url} did not become healthy "
            f"within {health_timeout}s (run_id={run_id})"
        )

    async def _unlock_helm_release(self, release_name: str) -> None:
        """Force-release a stuck helm pending-upgrade/pending-install lock.

        When a backend pod is killed mid-install the helm subprocess dies but
        the release stays locked in pending state (stored as a k8s secret).
        Subsequent upgrades fail with "another operation in progress".

        Strategy:
        1. helm rollback — releases the lock and restores the previous revision.
           Works when at least one deployed revision exists.
        2. kubectl delete secret — removes the pending secret directly.
           Used for first-install (revision 1, no deployed history to roll back to).
        """
        logger.info("K8sRuntime: attempting to unlock helm release '%s'", release_name)

        # Try rollback first (non-blocking — we don't need it to wait for pods).
        rollback = await asyncio.create_subprocess_exec(
            "helm", "rollback", release_name,
            "-n", self._namespace,
            "--wait=false",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        _, rb_stderr = await rollback.communicate()
        if rollback.returncode == 0:
            logger.info("K8sRuntime: rolled back '%s' to release the pending lock", release_name)
            return
        logger.info(
            "K8sRuntime: rollback not available for '%s' (%s) — deleting pending secret",
            release_name, rb_stderr.decode().strip()[:120],
        )

        # Delete the pending-upgrade / pending-install k8s secret directly.
        try:
            from kubernetes import client as _k8s_client, config as _k8s_config
            try:
                _k8s_config.load_incluster_config()
            except Exception:
                _k8s_config.load_kube_config()
            v1 = _k8s_client.CoreV1Api()
            loop = asyncio.get_event_loop()
            for status in ("pending-upgrade", "pending-install", "pending-rollback"):
                secret_list = await loop.run_in_executor(
                    None,
                    lambda s=status: v1.list_namespaced_secret(
                        namespace=self._namespace,
                        label_selector=f"name={release_name},status={s}",
                    ),
                )
                for secret in secret_list.items:
                    await loop.run_in_executor(
                        None,
                        lambda n=secret.metadata.name: v1.delete_namespaced_secret(
                            name=n, namespace=self._namespace,
                        ),
                    )
                    logger.info(
                        "K8sRuntime: deleted helm lock secret '%s' for release '%s' (status=%s)",
                        secret.metadata.name, release_name, status,
                    )
        except Exception as exc:
            logger.warning(
                "K8sRuntime: failed to delete helm lock secrets for '%s': %s",
                release_name, exc,
            )

    async def _get_pod_status(self, release_name: str) -> str:
        """Return the pod phase or container waiting reason for a helm release.

        Returns one of: a k8s phase ("Pending", "Running", "Succeeded",
        "Failed", "Unknown"), a container waiting reason
        ("ContainerCreating", "CrashLoopBackOff", "OOMKilled",
        "ImagePullBackOff", …), or "not_found" when no pods exist.

        Uses the kubernetes Python client (in-cluster service-account) so that
        kubectl does not need to be present in the backend container.
        """
        try:
            from kubernetes import client as _k8s_client, config as _k8s_config
            try:
                _k8s_config.load_incluster_config()
            except Exception:
                _k8s_config.load_kube_config()
            v1 = _k8s_client.CoreV1Api()
            loop = asyncio.get_event_loop()
            pod_list = await loop.run_in_executor(
                None,
                lambda: v1.list_namespaced_pod(
                    namespace=self._namespace,
                    label_selector=f"app.kubernetes.io/instance={release_name}",
                ),
            )
            pods = pod_list.items
            if not pods:
                return "not_found"
            pod = pods[-1]
            # Check init + regular container waiting/terminated reasons — these
            # carry the actionable signal (CrashLoopBackOff, OOMKilled, …).
            for cs in (pod.status.init_container_statuses or []) + (pod.status.container_statuses or []):
                if cs.state.waiting and cs.state.waiting.reason:
                    return cs.state.waiting.reason
                if cs.state.terminated and cs.state.terminated.reason and cs.state.terminated.reason != "Completed":
                    return cs.state.terminated.reason
            return pod.status.phase or "Unknown"
        except Exception as exc:
            logger.warning("K8sRuntime._get_pod_status('%s') failed: %s", release_name, exc)
            return "Unknown"

    async def terminate(self, agent_url: str) -> None:
        """Call POST /terminate then uninstall the Helm release."""
        release_name = self._releases.pop(agent_url, None)
        if release_name is None:
            logger.warning(
                "K8sRuntime.terminate: no release found for %s — nothing to uninstall",
                agent_url,
            )
            return

        # Best-effort graceful shutdown via HTTP first.
        try:
            async with httpx.AsyncClient() as client:
                await client.post(f"{agent_url}/terminate", timeout=3.0)
        except Exception:
            pass

        cmd = [
            "helm", "uninstall", release_name,
            "--namespace", self._namespace,
        ]
        logger.info("K8sRuntime: helm uninstall '%s'", release_name)
        proc = await asyncio.create_subprocess_exec(
            *cmd,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, stderr = await proc.communicate()
        if proc.returncode != 0:
            logger.warning(
                "K8sRuntime: helm uninstall '%s' failed (exit %d):\n%s",
                release_name, proc.returncode, stderr.decode(),
            )
        else:
            logger.info("K8sRuntime: release '%s' uninstalled", release_name)

    async def terminate_by_run_id(self, agent_def: "AgentDefinition | None", run_id: str) -> None:
        """Uninstall Helm release(s) for a run (best-effort, never raises).

        When ``agent_def`` is given, uninstalls the exact release for that
        agent+run_id via ``_release_name`` — scoped, does not touch other
        agents' releases sharing the same run_id. This is the path used by
        per-step resume/warm-pod logic in ``agent_executor.py``.

        When ``agent_def`` is ``None`` (broad run-level cleanup — e.g. the run
        was cancelled/failed and every agent pod for it must be torn down),
        falls back to the previous behaviour of uninstalling every Helm
        release whose name matches the run_id prefix, regardless of agent role.
        """
        if agent_def is not None:
            try:
                release_name = self._release_name(agent_def, run_id)
                await self.uninstall_release(release_name)
                # Clean up in-memory tracking for this release only.
                self._releases = {k: v for k, v in self._releases.items() if v != release_name}
            except Exception:
                pass
            return

        try:
            import json as _json
            prefix = run_id[:8]
            result = await asyncio.create_subprocess_exec(
                "helm", "list", "-n", self._namespace, "--filter", f"agent-.*-{prefix}",
                "-o", "json",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
            )
            stdout, _ = await result.communicate()
            releases = _json.loads(stdout or "[]")
            for rel in releases:
                release_name = rel.get("name", "")
                if not release_name:
                    continue
                try:
                    await self.uninstall_release(release_name)
                    self._releases = {k: v for k, v in self._releases.items() if v != release_name}
                except Exception:
                    pass
        except Exception:
            pass

    async def uninstall_release(self, release_name: str) -> None:
        """Helm-uninstall a single release by name (best-effort)."""
        proc = await asyncio.create_subprocess_exec(
            "helm", "uninstall", release_name, "-n", self._namespace,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, stderr = await proc.communicate()
        if proc.returncode != 0:
            logger.warning(
                "K8sRuntime.uninstall_release: helm uninstall '%s' failed (exit %d): %s",
                release_name, proc.returncode, stderr.decode(),
            )
        else:
            logger.info("K8sRuntime.uninstall_release: release '%s' uninstalled", release_name)

    async def _release_status(self, release_name: str) -> str | None:
        """Return the ``info.status`` field of ``helm status -o json`` for a release.

        Returns ``None`` when the release doesn't exist or the command fails.
        """
        try:
            import json as _json
            proc = await asyncio.create_subprocess_exec(
                "helm", "status", release_name,
                "-n", self._namespace,
                "-o", "json",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
            )
            stdout, _ = await proc.communicate()
            if proc.returncode != 0 or not stdout:
                return None
            data = _json.loads(stdout)
            return data.get("info", {}).get("status")
        except Exception:
            return None

    async def has_container_for_run(self, agent_def: "AgentDefinition", run_id: str) -> bool:
        """Return True if this exact agent+run_id's Helm release exists in the cluster.

        Used by agent_executor to detect whether a pod was already spawned (e.g. by
        a previous backend instance) so it can resume instead of spawning a duplicate.

        Scoped to the release name computed via ``_release_name`` (agent + run_id) —
        does NOT match other agents' releases that happen to share the same run_id.
        """
        try:
            release_name = self._release_name(agent_def, run_id)
            status = await self._release_status(release_name)
            if status is None:
                return False
            # Only exclude releases in terminal failure state.
            # pending-install / pending-upgrade mean a helm operation is still
            # in progress — treat those as "running" so the resume path polls
            # the agent URL instead of launching a second concurrent helm
            # upgrade (which would get "another operation in progress" when
            # the backend restarts mid-install during a rolling deploy).
            return status != "failed"
        except Exception:
            return False

    async def get_agent_url_for_run(self, agent_def: "AgentDefinition", run_id: str) -> str | None:
        """Return the in-cluster agent URL for this exact agent+run_id's helm release, or None.

        Called by agent_executor on resume when no task is stored in the DB
        (e.g. the backend restarted while helm install was still in progress and
        the task record was never written).  Discovering the URL from the
        manifest avoids the stale-pod path that would try to start a second
        concurrent helm operation.

        Scoped to the release name computed via ``_release_name`` (agent + run_id) —
        does NOT resolve to another agent's release sharing the same run_id.
        """
        try:
            release_name = self._release_name(agent_def, run_id)
            status = await self._release_status(release_name)
            if status is None:
                return None
            url = await self._discover_service_url(release_name)
            logger.info(
                "K8sRuntime.get_agent_url_for_run: found existing release '%s' → %s",
                release_name, url,
            )
            return url
        except Exception as exc:
            logger.warning("K8sRuntime.get_agent_url_for_run(%s) failed: %s", run_id, exc)
            return None

    async def is_alive(self, agent_url: str) -> bool:
        """Return True if the agent's /health endpoint responds with 200."""
        try:
            async with httpx.AsyncClient() as client:
                resp = await client.get(f"{agent_url}/health", timeout=2.0)
                return resp.status_code == 200
        except Exception:
            return False

    async def _discover_service_url(self, release_name: str) -> str:
        """Return the in-cluster URL for the first Service in the Helm release manifest.

        Helm charts typically name Services as ``{release}-{chart_name}`` rather
        than exactly ``{release}``.  We parse ``helm get manifest`` to discover
        the actual Service name without assuming the chart's naming convention.

        Falls back to ``{release_name}.{namespace}`` if parsing fails.
        """
        proc = await asyncio.create_subprocess_exec(
            "helm", "get", "manifest", release_name,
            "--namespace", self._namespace,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        stdout, _ = await proc.communicate()
        if proc.returncode == 0:
            import yaml as _yaml
            try:
                for doc in _yaml.safe_load_all(stdout.decode()):
                    if isinstance(doc, dict) and doc.get("kind") == "Service":
                        svc_name = doc.get("metadata", {}).get("name", "")
                        if svc_name:
                            url = f"http://{svc_name}.{self._namespace}.svc.cluster.local:{_AGENT_PORT}"
                            logger.info(
                                "K8sRuntime: discovered service '%s' for release '%s'",
                                svc_name, release_name,
                            )
                            return url
            except Exception:
                pass
        logger.warning(
            "K8sRuntime: could not discover service for release '%s', using release name as fallback",
            release_name,
        )
        return f"http://{release_name}.{self._namespace}.svc.cluster.local:{_AGENT_PORT}"

    @staticmethod
    def _is_k8s_available() -> bool:
        """Return True if the kubernetes client library is importable."""
        try:
            import kubernetes  # type: ignore  # noqa: F401
            return True
        except ImportError:
            return False

    @staticmethod
    async def _try_oci_registry_login(chart_ref: str, allowlist: list[str] | None = None) -> None:
        """Authenticate helm to an allow-listed OCI registry before pulling.

        Uses the backend's own Workload Identity access token, so it is done
        only for registries in AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST (matched as
        ``<host>/<path>``); any other chart reference — public charts included —
        is pulled anonymously. The token goes over stdin, never on the argv.

        Silently skips when the registry is not allow-listed, the metadata
        server is unreachable, or the login fails (surfaces in helm upgrade).
        """
        from app.runtime.helm_policy import registry_login_target

        registry = registry_login_target(chart_ref, allowlist)
        if registry is None:
            return

        # Fetch an access token from the GCP metadata server (GKE only).
        try:
            import json
            import urllib.request
            req = urllib.request.Request(
                "http://metadata.google.internal/computeMetadata/v1"
                "/instance/service-accounts/default/token",
                headers={"Metadata-Flavor": "Google"},
            )
            with urllib.request.urlopen(req, timeout=2) as resp:
                access_token: str = json.loads(resp.read())["access_token"]
        except Exception:
            return  # Not on GKE or metadata server unavailable — skip silently

        proc = await asyncio.create_subprocess_exec(
            "helm", "registry", "login", registry,
            "--username", "oauth2accesstoken",
            "--password-stdin",
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        _, stderr = await proc.communicate(access_token.encode())
        if proc.returncode == 0:
            logger.info("K8sRuntime: authenticated helm to OCI registry %s", registry)
        else:
            logger.warning(
                "K8sRuntime: helm registry login to %s failed (exit %s)",
                registry, proc.returncode,
            )
