import logging
from typing import Any

logger = logging.getLogger(__name__)


async def cleanup_run_agents(
    run_id: str, settings, warm_pod_repository: Any = None, run_repository: Any = None,
) -> None:
    """Terminate all k8s helm releases and docker containers for a run, and
    remove the directories its steps used on connected machines (with
    *run_repository*, which holds where they are).

    Idempotent and never raises — safe to call on already-cleaned runs.
    """
    if getattr(settings, "mcp_broker_enabled", False):
        try:
            from app.infrastructure.auth.agent_grant import revoke_run

            await revoke_run(run_id)
        except Exception:
            logger.debug("run %s: broker grant revocation failed", run_id, exc_info=True)
    try:
        from app.runtime.k8s import K8sRuntime
        await K8sRuntime(namespace=settings.agent_namespace).terminate_by_run_id(None, run_id)
        logger.info("run %s: k8s agent cleanup done", run_id)
    except Exception:
        logger.debug("run %s: k8s agent cleanup failed", run_id, exc_info=True)
    try:
        from app.runtime.docker import DockerRuntime
        await DockerRuntime(
            registry_username=settings.docker_registry_username,
            registry_password=settings.docker_registry_password,
        ).terminate_by_run_id(None, run_id)
        logger.info("run %s: docker agent cleanup done", run_id)
    except Exception:
        logger.debug("run %s: docker agent cleanup failed", run_id, exc_info=True)
    if warm_pod_repository is not None:
        try:
            await warm_pod_repository.delete_by_run(run_id)
            logger.info("run %s: warm pod records deleted", run_id)
        except Exception:
            logger.debug("run %s: warm pod records cleanup failed", run_id, exc_info=True)
    if run_repository is not None:
        from app.application.runner_workspaces import spawn_remove_run_workspaces

        # Fire-and-forget: network calls to each machine must not block the
        # finalization path (terminate, on_complete, startup recovery).
        spawn_remove_run_workspaces(run_id, run_repository)
