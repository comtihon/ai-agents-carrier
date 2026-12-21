import logging
from typing import Any

logger = logging.getLogger(__name__)


async def cleanup_run_agents(
    run_id: str, settings, warm_pod_repository: Any = None, run_repository: Any = None,
) -> None:
    """Stop every agent of a run (k8s helm releases, docker containers, ACP
    sessions on connected machines), revoke its broker grants, and remove the
    directories its steps used on those machines (with *run_repository*,
    which holds where they are).

    Idempotent and never raises — safe to call on already-cleaned runs.
    """
    try:
        from app.application.runners import get_runner_hub

        # First, while its credentials are still valid: an agent on a runner
        # left running here keeps working without them, and its result still
        # arrives at an attempt that has moved on.
        stopped = await get_runner_hub().close_run_connections(run_id)
        if stopped:
            logger.info("run %s: %d runner agent(s) stopped", run_id, stopped)
    except Exception:
        logger.debug("run %s: stopping runner agents failed", run_id, exc_info=True)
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
