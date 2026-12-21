from __future__ import annotations

import asyncio
import datetime
import json
import logging
import re
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Any
from uuid import uuid4

from langchain_core.language_models import BaseChatModel
from pymongo import MongoClient

from app.application.approval_service import ApprovalService
from app.application.run_control import WorkflowDisabledError, ensure_workflow_enabled
from app.core.config import Settings
from app.domain.models.event_definition import EventDefinition
from app.domain.models.graph_run import GraphRun
from app.infrastructure.config.graph_loader import (
    YamlGraphRegistry,
    build_registry_from_definitions,
    build_runner_from_definition,
)
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.orchestration.checkpointer import MongoDBCheckpointSaver
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner, stream_graph_to_pause
from app.infrastructure.persistence.quota_lock_backend import MongoQuotaLockStore
from app.infrastructure.persistence.mongo import DuplicatePrHeadError, DuplicateTriggerError, MongoClientProvider, MongoGraphRunRepository, MongoPvcLeaseRepository, MongoAgentTaskRepository, MongoWarmPodRepository
from app.application.visibility import ReferenceGuard, RunnerLookup, VisibilityScopedBackend, unwrap
from app.infrastructure.persistence.login_script_store import (
    LoginScriptStore,
    MongoLoginScriptStore,
)
from app.infrastructure.persistence.team_directory import MongoTeamDirectory, TeamDirectory
from app.infrastructure.persistence.agent_backend import (
    AgentDefinitionBackend,
    MongoAgentBackend,
)
from app.infrastructure.persistence.data_source_backend import (
    DataSourceDefinitionBackend,
    MongoDataSourceBackend,
)
from app.infrastructure.persistence.event_backend import (
    EventDefinitionBackend,
    MongoEventBackend,
)
from app.infrastructure.persistence.script_backend import (
    MongoScriptBackend,
    ScriptDefinitionBackend,
)
from app.infrastructure.persistence.workflow_storage import (
    MongoWorkflowStorageBackend,
    WorkflowStorageBackend,
)
from app.infrastructure.persistence.workflow_backend import (
    LocalFilesWorkflowBackend,
    MongoWorkflowBackend,
    WorkflowDefinitionBackend,
)
from app.infrastructure.auth.service_token_provider import ServiceTokenProvider
from app.infrastructure.datasources.executor import DataSourceExecutor
from app.infrastructure.datasources.datastream import LocalDiskStreamStore, DataStreamStore
from app.infrastructure.persistence.data_artifact_backend import (
    DataArtifactBackend,
    MongoDataArtifactBackend,
)
from app.infrastructure.persistence.approval_backend import (
    ApprovalCaseBackend,
    MongoApprovalBackend,
)
from app.infrastructure.tools.mcp_client import McpToolsProvider
from app.application.run_ownership import RunOwnershipService, TakeoverSweeper, make_owner_id, set_run_ownership
from app.application.schedules import CRON_HANDLER, ScheduleFire, ScheduleService, ScheduleSkip, ScheduleSpec
import app.application.gbrain_events  # noqa: F401 - registers the gbrain_events step schedule
from app.infrastructure.persistence.schedule_backend import InMemoryScheduleBackend, ScheduleBackend
from app.infrastructure.github.client import user_sees_installation
from app.infrastructure.github.integration import GitHubIntegration
from app.infrastructure.github import store as github_store
from app.infrastructure.persistence.github_installation_backend import MongoInstallationStore
from app.infrastructure.sentry.integration import SentryIntegration
from app.infrastructure.sentry.store import MongoSentryDedupStore, MongoSentrySettingsStore
from app.infrastructure.triggers.pubsub_subscriber import (
    PubSubSubscriberManager,
    PubSubTriggerSpec,
)

logger = logging.getLogger(__name__)


# Container attribute -> visibility kind, for the backends that are scoped.
_SCOPED_BACKENDS: dict[str, str] = {
    "workflow_backend": "workflow",
    "agent_backend": "agent",
    "data_source_backend": "datasource",
    "script_backend": "script",
    "runtime_pool_backend": "pool",
}


@dataclass
class ApplicationContainer:
    settings: Settings
    llm: BaseChatModel
    mcp_tools_provider: McpToolsProvider
    yaml_graph_registry: YamlGraphRegistry
    mongo_provider: MongoClientProvider
    run_repository: MongoGraphRunRepository
    openhands: OpenHandsAdapter
    checkpointer: MongoDBCheckpointSaver | None = None
    # Workflow definition backend — None only in legacy test setups that
    # inject the registry directly (backward compat).
    workflow_backend: WorkflowDefinitionBackend | None = None
    # Agent definition backend — None when MongoDB is not configured or in
    # legacy test setups.  Required for langgraph-agent / claude-agent steps.
    agent_backend: AgentDefinitionBackend | None = None
    # Data source definition backend + its DAG executor — None when MongoDB is
    # not configured or in legacy test setups.  Required for `data_source`
    # steps and for the /mcp/datasources tools.
    data_source_backend: DataSourceDefinitionBackend | None = None
    data_source_executor: DataSourceExecutor | None = None
    # Reads back what the executor spilled; the `data_source`, `python` and
    # `llm` steps all go through it.
    stream_store: "DataStreamStore | None" = None
    # Step outputs written to the stream store; state keeps references. Built
    # lazily from stream_store + settings (see step_output_store property).
    _step_output_store: Any = None
    # Run download manifests written by `data` steps and read by
    # GET /runs/{id}/data.  None in legacy test setups, which then run a `data`
    # step as a no-op that records nothing.
    data_artifact_backend: "DataArtifactBackend | None" = None
    # Privilege gate in front of destructive data-source operations: the store
    # of approval cases and the service that opens, decides and remembers them.
    # None in legacy test setups, which then run deletes ungated exactly as
    # before this feature existed.
    approval_backend: ApprovalCaseBackend | None = None
    approval_service: Any = None
    # Event definition backend — None when MongoDB is not configured or in
    # legacy test setups.  Required for `pubsub` trigger steps that name an
    # event, and for the subscription write-back.
    event_backend: EventDefinitionBackend | None = None
    # Python script library backend — None when MongoDB is not configured or in
    # legacy test setups.  Required for `python` steps that use `script_id`.
    script_backend: ScriptDefinitionBackend | None = None
    # Per-workflow key/value storage for `storage` steps. Shared instance; the
    # per-workflow scoping is enforced by passing the runner's own id on every
    # call, never by handing a runner a private backend.
    workflow_storage: WorkflowStorageBackend | None = None
    # Mints the service's own OAuth2 access token for outbound calls that use
    # `service_identity` auth — None in legacy test setups.
    service_token_provider: ServiceTokenProvider | None = None
    # Factory for per-step LLM overrides; None in legacy test setups.
    llm_factory: Callable[[str | None, str | None], BaseChatModel] | None = None
    # Runners keyed by run_id — alive for the duration of the run so that
    # approval-resume uses the exact definition snapshot from run start.
    live_runners: dict[str, YamlGraphRunner] = field(default_factory=dict)
    # Event-triggered runs executing in the background. Held so the tasks are
    # not garbage-collected mid-run; each removes itself when done.
    background_runs: set[asyncio.Task] = field(default_factory=set)
    # Distributed schedules (app.application.schedules): cron triggers and
    # the periodic sweepers, claimed per fire by one replica. The backend is
    # MongoDB in production (build_container); None: a process-local one.
    schedule_backend: ScheduleBackend | None = None
    schedules: ScheduleService | None = None
    # Distributed run ownership (app.application.run_ownership). Built by
    # build_container when RUN_OWNERSHIP_ENABLED; None: no leases, and every
    # incomplete run is resumed at startup (one replica only).
    run_ownership: RunOwnershipService | None = None
    # Built in startup() when PUBSUB_ENABLED — None means pubsub triggers are
    # parsed and stored but nothing subscribes to them.
    pubsub_subscriber: PubSubSubscriberManager | None = None
    pvc_lease_repository: MongoPvcLeaseRepository | None = None
    agent_task_repository: MongoAgentTaskRepository | None = None
    # Machines connected with acp-web-proxy (app.application.runners). None in
    # legacy test setups: the runner routes answer 404.
    runner_backend: Any = None
    # Runtime pools (app.application.runtime_pools): sets of runner agents a
    # pool agent runs on. None in legacy test setups: the pool routes answer 404.
    runtime_pool_backend: Any = None
    # Definition repositories (app.application.definition_repos): the store,
    # and the service built on it in __post_init__-free style by
    # :meth:`definition_repo_service`.
    definition_repo_backend: Any = None
    # Slots and queues of concurrency-limited agent runtimes
    # (app.application.concurrency). None: the process-local in-memory store.
    concurrency_backend: Any = None
    warm_pod_repository: MongoWarmPodRepository | None = None
    # Carrier's users and teams (app.application.teams). None in legacy test
    # setups: nobody is in a team, and team management answers 503.
    team_directory: TeamDirectory | None = None
    # The login script a super admin edits at runtime (app.application.login_admin).
    # None: only a deployment-configured script can be used.
    login_script_store: LoginScriptStore | None = None
    # Shared company memory (gbrain): the integration resolves the effective
    # configuration (UI override, else GBRAIN_*) and its client at runtime.
    # brain_client is a static client for embedders and tests without one.
    brain: Any = None
    brain_client: Any = None
    # Sentry integration (app.infrastructure.sentry): settings, client and
    # the dedup claims of `sentry_trigger` steps. Always present; reports
    # "not_configured" until env or the UI configures it.
    sentry: Any = None
    sentry_dedup: Any = None
    # carrier as gbrain's executor (app.application.gbrain_events): the wake
    # push's used nonces. gbrain_events triggers are schedules (cursor in the
    # schedule's state).
    gbrain_wake_nonces: Any = None
    # Seed markers of integration workflow packs
    # (app.application.integration_workflows). None: packs are never seeded
    # automatically ("recreate" still works).
    integration_pack_markers: Any = None
    # GitHub integration (app.infrastructure.github): App settings,
    # installations, routing policy and the delivery / rule claims. Always
    # present in production; None in legacy test setups (routes answer 503).
    github: Any = None
    # Runtimes out of quota and the runs parked for them
    # (app.application.quota_queue, app.infrastructure.persistence.quota_lock_backend).
    # None: kept in memory (one process, tests).
    quota_lock_store: Any = None
    quota_queue: Any = None
    # Instance takeover (app.application.instance_takeover): built in
    # startup() when settings.instance_takeover_active(). The backend may be
    # injected (tests); otherwise MongoDB.
    instance_generation_backend: Any = None
    instance_takeover: Any = None
    _takeover_task: asyncio.Task | None = field(default=None, init=False, repr=False, compare=False)
    # References to background tasks created in startup() — held so they
    # can't be garbage-collected mid-flight, and cancelled on shutdown().
    _recover_task: asyncio.Task | None = field(default=None, init=False, repr=False, compare=False)
    _takeover_sweeper_task: asyncio.Task | None = field(default=None, init=False, repr=False, compare=False)
    _datasources_mcp_task: asyncio.Task | None = field(default=None, init=False, repr=False, compare=False)
    _stream_housekeeping_task: asyncio.Task | None = field(default=None, init=False, repr=False, compare=False)

    # The four definition backends are always held behind a visibility scope
    # (app.application.visibility): every reader — REST routes, management and
    # chat tools, the dispatcher's roster, run-time lookups — goes through it,
    # so no surface can show a private resource the others hide. Done on
    # assignment rather than in __post_init__ so a backend swapped in later (as
    # tests do) is wrapped too.
    def __setattr__(self, name: str, value: Any) -> None:
        kind = _SCOPED_BACKENDS.get(name)
        if kind is not None and value is not None and not isinstance(value, VisibilityScopedBackend):
            value = VisibilityScopedBackend(value, kind, self._visibility_guard())
        object.__setattr__(self, name, value)

    def _visibility_guard(self) -> ReferenceGuard:
        guard = self.__dict__.get("_reference_guard")
        if guard is None:
            fields = {kind: name for name, kind in _SCOPED_BACKENDS.items()}
            guard = ReferenceGuard(
                lambda kind: (
                    RunnerLookup(self.__dict__.get("runner_backend")) if kind == "runner"
                    else unwrap(self.__dict__.get(fields[kind]))
                ),
                lambda: self.__dict__.get("team_directory"),
            )
            object.__setattr__(self, "_reference_guard", guard)
        return guard

    async def startup(self) -> None:
        # Runner steps record usage limits through the hub.
        from app.application.runners import get_runner_hub
        get_runner_hub().backend = self.runner_backend
        # Pool steps pick and keep their member through the hub.
        get_runner_hub().pool_backend = unwrap(self.runtime_pool_backend)
        # Agent steps take runtime slots from here.
        from app.application.concurrency import set_concurrency_backend
        set_concurrency_backend(self.concurrency_backend)
        # Agent steps out of quota fail or park through this queue.
        self._build_quota_queue()
        # Fail fast on an enabled-but-incomplete outbound auth configuration.
        if self.service_token_provider is not None:
            self.service_token_provider.validate_configuration()
        # Cheap and idempotent, but it decides whether the run list can be
        # sorted at all: unindexed, Mongo sorts these large documents in
        # memory and the query aborts past 32 MB.
        try:
            await self.run_repository.ensure_indexes()
        except Exception:
            logger.exception("failed to ensure graph_runs indexes; run list may be slow")
        if self.team_directory is not None and hasattr(self.team_directory, "ensure_indexes"):
            try:
                await self.team_directory.ensure_indexes()
            except Exception:
                logger.exception("failed to ensure users/teams indexes")
        if self.sentry_dedup is not None:
            try:
                await self.sentry_dedup.ensure_indexes()
            except Exception:
                logger.exception("failed to ensure sentry_trigger_dedup indexes")
        if self.github is not None and self.github.claims is not None:
            try:
                await self.github.claims.ensure_indexes()
            except Exception:
                logger.exception("failed to ensure github_claims indexes")
        for store, label in (
            (self.gbrain_wake_nonces, "gbrain_wake_nonces"),
            (self.integration_pack_markers, "integration_pack_markers"),
        ):
            if store is not None and hasattr(store, "ensure_indexes"):
                try:
                    await store.ensure_indexes()
                except Exception:
                    logger.exception("failed to ensure %s indexes", label)
        await self.mcp_tools_provider.start()
        self._build_schedules()
        if self.schedules is not None:
            try:
                await self.schedules.backend.ensure_indexes()
            except Exception:
                logger.exception("failed to ensure schedules indexes")
        if self.run_ownership is not None:
            set_run_ownership(self.run_ownership)
            # Heartbeats from the start: runs this process starts before it
            # takes part in sweeps (instance takeover) must not look abandoned.
            self.run_ownership.start()
        # With the instance takeover, the schedulers and startup recovery wait
        # until this process holds the newest generation and the previous one
        # handed over (see _start_takeover); they are what an old process
        # would otherwise run twice.
        takeover = self.settings.instance_takeover_active()
        if self.settings.pubsub_enabled and self.pubsub_subscriber is None:
            self.pubsub_subscriber = PubSubSubscriberManager(
                subscription_prefix=self.settings.pubsub_subscription_prefix,
                drop_invalid_messages=self.settings.pubsub_drop_invalid_messages,
                delete_orphaned_subscriptions=self.settings.pubsub_delete_orphaned_subscriptions,
                on_subscription_created=self._save_pubsub_subscription,
            )
        if self.pubsub_subscriber is not None:
            self.pubsub_subscriber.start()
        if self.workflow_backend is not None:
            await self._load_registry()
            if self.integration_pack_markers is not None:
                self._spawn_background(self._seed_integration_packs())
        # The stream store's two housekeeping calls -- a readiness probe and
        # the TTL sweep -- are deliberately NOT awaited here.
        #
        # `startup()` runs inside the FastAPI lifespan, so nothing it awaits
        # has bound the port yet. This app already takes ~35s to boot (a uvx
        # install for the jira MCP server, 63 tools, six workflow
        # definitions), and the liveness probe allows initialDelay 10s +
        # period 20s. Two GCS round trips on that path -- each a token mint
        # plus a TLS handshake on a CPU-throttled container -- were enough to
        # push the bind past the probe, and the kubelet SIGKILLed v1.2.174 and
        # v1.2.175 before either could serve. Neither call is something a
        # request depends on, so neither belongs in front of the port.
        self._stream_housekeeping_task = asyncio.create_task(
            self._stream_store_housekeeping()
        )
        if takeover:
            self._start_takeover()
        else:
            self._start_execution_services()
        # Data source MCP tools are loaded detached: the /mcp/datasources
        # endpoint only answers once uvicorn is serving, so this must never be
        # awaited inline during startup.
        if self.settings.mcp_datasources_enabled and self.data_source_backend is not None:
            self._datasources_mcp_task = asyncio.create_task(self._load_datasources_mcp())
        await self._ensure_system_schedules()
        await self._ensure_default_agent()

    # ── schedules, ownership, takeover ───────────────────────────────────────

    def _build_schedules(self) -> None:
        if self.schedules is not None:
            return
        backend = self.schedule_backend or InMemoryScheduleBackend()
        self.schedule_backend = backend
        s = self.settings
        self.schedules = ScheduleService(
            backend,
            owner_id=self.run_ownership.owner_id if self.run_ownership is not None else make_owner_id(),
            poll_s=s.schedule_poll_s,
            claim_ttl_s=s.schedule_claim_ttl_s,
        )
        self.schedules.register_handler(CRON_HANDLER, self._fire_cron)
        self._register_gbrain_events()
        self.schedules.register_handler("sys.waiting_agent_watcher", self._sys_tick(self._watch_waiting_agents))
        if self.quota_queue is not None:
            self.schedules.register_handler("sys.quota_queue", self._sys_tick(self.quota_queue.tick))
        if self.pvc_lease_repository is not None:
            from app.infrastructure.pvc_cleanup import cleanup_expired_pvcs

            lease_repo, namespace = self.pvc_lease_repository, s.agent_namespace

            async def _pvc_cleanup() -> None:
                await cleanup_expired_pvcs(lease_repo, namespace)

            self.schedules.register_handler("sys.pvc_lease_cleanup", self._sys_tick(_pvc_cleanup))
        if self.warm_pod_repository is not None:
            self.schedules.register_handler("sys.warm_pod_ttl_cleanup", self._sys_tick(self._cleanup_expired_warm_pods))
        if self.definition_repo_service() is not None:
            async def _definition_repos() -> None:
                await self.definition_repo_service().tick()

            self.schedules.register_handler("sys.definition_repo_sync", self._sys_tick(_definition_repos))
        if self.runner_backend is not None and s.acp_runners_enabled and s.proxy_auto_update_enabled:
            from app.application import proxy_releases

            async def _proxy_release() -> None:
                await proxy_releases.tick(self.runner_backend, self.settings)

            self.schedules.register_handler("sys.proxy_release_watch", self._sys_tick(_proxy_release))
        if self.github is not None and s.github_wait_checks_sweep_interval_s > 0:
            async def _github_wait_sweep() -> None:
                max_evals = int(self.settings.github_wait_checks_sweep_max_evaluations)
                summary = await self.github_router().sweep_wait_for_all_checks(
                    max_gate_evaluations=max_evals,
                )
                logger.info("github wait-checks sweeper: %s", summary)

            self.schedules.register_handler("sys.github_wait_checks_sweep", self._sys_tick(_github_wait_sweep))

    def definition_repo_service(self) -> Any:
        """The definition repository service, or None when the feature is off."""
        if self.definition_repo_backend is None or not self.settings.definition_repos_enabled:
            return None
        svc = self.__dict__.get("_definition_repo_service")
        if svc is None:
            from app.application.definition_repos.service import DefinitionRepoService
            from app.application.definition_repos.sync import Stores

            def stores() -> Stores:
                from app.application.runners import get_runner_hub

                hub = get_runner_hub()
                return Stores(
                    agents=unwrap(self.agent_backend), workflows=unwrap(self.workflow_backend),
                    pools=unwrap(self.runtime_pool_backend), runners=self.runner_backend,
                    scripts=unwrap(self.script_backend), refresh_workflow=self.refresh_runner,
                    drop_runner=hub.drop,
                    check_references=self._visibility_guard().check_references,
                )

            async def team_exists(team_id: str) -> bool:
                directory = self.team_directory
                return directory is None or await directory.get_team(team_id) is not None

            svc = DefinitionRepoService(self.definition_repo_backend, self.settings, stores, team_exists=team_exists)
            object.__setattr__(self, "_definition_repo_service", svc)
        return svc

    @staticmethod
    def _sys_tick(job: Callable[[], Any]) -> Callable[[ScheduleFire], Any]:
        async def handler(fire: ScheduleFire) -> None:
            await job()

        return handler

    async def _ensure_default_agent(self) -> None:
        """Carrier's built-in agent (app.application.default_agent)."""
        from app.application.default_agent import ensure_default_agent
        try:
            await ensure_default_agent(self.agent_backend)
        except Exception:
            logger.exception("failed to ensure the built-in default agent")

    async def _ensure_system_schedules(self) -> None:
        """Carrier's own periodic jobs: each tick runs on one replica."""
        if self.schedules is None:
            return
        intervals = {
            "sys.waiting_agent_watcher": 60.0,
            "sys.pvc_lease_cleanup": 300.0,
            "sys.warm_pod_ttl_cleanup": 600.0,
            "sys.proxy_release_watch": float(self.settings.proxy_release_check_interval_s),
            "sys.definition_repo_sync": 60.0,
            "sys.quota_queue": float(max(5, self.settings.quota_queue_tick_seconds)),
            "sys.github_wait_checks_sweep": float(max(60, self.settings.github_wait_checks_sweep_interval_s)),
        }
        for handler in self.schedules.handlers():
            interval = intervals.get(handler)
            if interval is None:
                continue
            spec = ScheduleSpec(
                id=handler, kind="interval", handler=handler, interval_s=interval,
                source="system", misfire="catch_up_once", max_pending=0,
            )
            try:
                await self.schedules.ensure(spec)
            except Exception:
                logger.exception("failed to ensure system schedule '%s'", handler)

    def _start_execution_services(self) -> None:
        """Start firing schedules and executing/taking over runs."""
        if self.schedules is not None:
            self.schedules.start()
        if self.run_ownership is None:
            # No ownership: the legacy single-replica startup recovery.
            if self._recover_task is None:
                self._recover_task = asyncio.create_task(self._recover_incomplete_runs())
            return
        if self._recover_task is None:
            # Paused runs need no owner; re-arm them once on this process.
            self._recover_task = asyncio.create_task(
                self._recover_incomplete_runs(statuses=("waiting_approval", "waiting_agent")),
            )
        if self._takeover_sweeper_task is None or self._takeover_sweeper_task.done():
            self._takeover_sweeper_task = asyncio.create_task(self._takeover_sweeper().run(), name="run-takeover")

    def _takeover_sweeper(self) -> TakeoverSweeper:
        assert self.run_ownership is not None
        s = self.settings
        return TakeoverSweeper(
            self.run_repository,
            self.run_ownership,
            recover=self._recover_run,
            quarantine=lambda c: self._quarantine_crash_looping_run(c.id, c.graph_id, c.recovery_attempts),
            close_job=self._close_job_run,
            interval_s=s.run_takeover_interval_s,
            unowned_grace_s=s.run_unowned_grace_s,
            max_attempts=s.run_recovery_max_attempts,
        )

    async def _close_job_run(self, candidate: Any, reason: str) -> None:
        from app.services.agent_cleanup import cleanup_run_agents

        try:
            await cleanup_run_agents(
                candidate.id, self.settings, warm_pod_repository=self.warm_pod_repository,
                run_repository=self.run_repository,
            )
        except Exception:
            logger.debug("job run %s: agent cleanup failed", candidate.id, exc_info=True)
        await self.run_repository.close_job_run(candidate.id, reason)

    async def _stop_execution_services(self) -> None:
        if self.schedules is not None:
            await self.schedules.stop()
        for task in (self._takeover_sweeper_task, self._recover_task):
            if task is not None and not task.done():
                task.cancel()
        self._takeover_sweeper_task = None

    def _build_quota_queue(self) -> None:
        """The runtime quota queue, resuming parked runs on this container."""
        from app.application.quota_queue import QuotaQueue, set_quota_queue

        if self.quota_queue is None:
            self.quota_queue = QuotaQueue(self.quota_lock_store)
        self.quota_queue.bind(resume=self._resume_quota_run, run_status=self._run_status)
        set_quota_queue(self.quota_queue)

    async def _run_status(self, run_id: str) -> str | None:
        run = await self.run_repository.get(run_id)
        return run.status if run is not None else None

    async def _resume_quota_run(self, run_id: str) -> bool:
        """Resume a run parked in a quota queue (waiting_quota → running), in the background.

        False when the run is not waiting any more (terminated, resumed elsewhere)
        or its workflow is gone (then the run fails, saying why).

        Before resuming, checks whether the run's trigger PR is still open.
        If the PR was merged or closed while the run waited, the run is
        cancelled cleanly (on_finish steps still run to release claim labels).
        """
        claim = getattr(self.run_repository, "claim_quota_resume", None)
        run = await claim(run_id) if claim is not None else None
        if run is None:
            return False

        # PR-state guard: a run can wait hours; the PR may have been merged.
        # Narrow the try to only the GitHub API call so that a persist failure
        # is not silently swallowed and the run is not left in an inconsistent
        # state (returned as "resumed" when it was actually cancelled).
        trigger = (run.state or {}).get("trigger_payload") or {}
        pr_number_raw = str(trigger.get("pr_number") or "").strip()
        repo = str(trigger.get("repo") or "").strip()
        installation = str(trigger.get("installation_id") or "").strip()
        if pr_number_raw and repo and self.github is not None:
            pr_data: dict[str, Any] | None = None
            pr_number_int: int | None = None
            try:
                pr_number_int = int(pr_number_raw)
                client = await self.github.client_for(installation or None, [repo])
                pr_data = await client.get_pull(repo, pr_number_int)
            except Exception as exc:
                logger.warning(
                    "run %s: could not check PR state on quota resume (%s); resuming anyway",
                    run_id, exc,
                )
            if pr_data is not None:
                pr_state = str(pr_data.get("state") or "open").lower()
                merged = bool(pr_data.get("merged"))
                if pr_state == "closed" or merged:
                    label = "merged" if merged else "closed"
                    reason = f"PR #{pr_number_int} in {repo} is {label} — nothing to do"
                    logger.info(
                        "run %s: PR closed/merged while parked in quota queue, cancelling (PR closed): %s",
                        run_id, reason,
                    )
                    run.status = "cancelled"
                    run.state = {**(run.state or {}), "error": reason, "_pr_closed_cancel": True}
                    run.touch()
                    # Persist BEFORE teardown, synchronously.  claim_quota_resume
                    # already flipped the run to "running"; if this write fails
                    # put it back to waiting_quota (best effort) so the queue
                    # retries instead of leaving a "running" run nobody executes.
                    try:
                        await self.run_repository.update(run)
                    except Exception:
                        logger.warning(
                            "run %s: could not persist PR-closed cancel on quota resume; "
                            "reverting to waiting_quota", run_id, exc_info=True,
                        )
                        run.status = "waiting_quota"
                        run.state = {k: v for k, v in (run.state or {}).items() if k != "_pr_closed_cancel"}
                        try:
                            run.touch()
                            await self.run_repository.update(run)
                        except Exception:
                            logger.warning("run %s: revert to waiting_quota failed too", run_id, exc_info=True)
                        raise
                    cancel_runner = self.runner_for_run(run)

                    async def _teardown() -> None:
                        try:
                            if cancel_runner is not None:
                                from app.infrastructure.orchestration.yaml_graph import _pr_closed_teardown
                                await _pr_closed_teardown(cancel_runner, run, self.run_repository)
                            else:
                                await self._teardown_without_runner(run)
                        except Exception:
                            logger.warning("run %s: PR-closed teardown after quota cancel failed", run.id, exc_info=True)
                        finally:
                            self.live_runners.pop(run.id, None)

                    # Not awaited inline: teardown may take a while and the
                    # quota resume loop is sequential.
                    self._spawn_background(_teardown())
                    return True  # claimed; now cancelled (PR closed), do not re-queue

        runner = self.runner_for_run(run)
        if runner is None:
            logger.warning("run %s: cannot resume after its quota wait, workflow '%s' not available", run.id, run.graph_id)
            run.status = "failed"
            run.state = {**(run.state or {}), "error": "Workflow definition not available to resume the run after its quota wait"}
            run.touch()
            await self.run_repository.update(run)
            return False
        if run.current_step:
            run.step_statuses[run.current_step] = "running"
        from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause

        async def _go() -> None:
            await stream_graph_to_pause(runner, run, self.run_repository, None, self.settings.base_url or None)
            if run.status in ("completed", "failed", "cancelled", "rejected"):
                self.live_runners.pop(run.id, None)

        self._spawn_background(_go())
        return True

    def runner_for_run(self, run: GraphRun) -> YamlGraphRunner | None:
        """The runner to resume *run* with, on whichever replica got the call.

        The live runner when this process executed the run, else one built
        from the run's definition snapshot (what a restart or a peer replica
        uses), else the registry's current one.
        """
        runner = self.live_runners.get(run.id)
        if runner is None:
            runner = self._build_runner_for_recovery(run)
            if runner is not None:
                self.live_runners[run.id] = runner
        return runner

    def _register_gbrain_events(self) -> None:
        """gbrain_events triggers: each step's interval schedule polls gbrain's outbox."""
        from app.application.gbrain_events import HANDLER, GbrainEventsPoller

        if self.schedules is None or self.brain is None:
            return

        async def load_workflow(workflow_id: str) -> Any:
            if self.workflow_backend is not None:
                return await self.workflow_backend.get(workflow_id)
            return self.yaml_graph_registry.get(workflow_id)

        self.schedules.register_handler(HANDLER, GbrainEventsPoller(
            load_workflow=load_workflow, integration=self.brain, start_run=self.start_triggered_run,
        ))

    async def wake_gbrain_triggers(self, brain_id: str) -> int:
        """gbrain's wake push: bring that brain's gbrain_events schedules forward."""
        from app.application.gbrain_events import HANDLER

        if self.schedules is None:
            return 0
        return await self.schedules.fire_soon(HANDLER, state_match={"brain_id": brain_id})

    async def _seed_integration_packs(self) -> None:
        """Create integration packs' default workflows where an integration is
        active but was never seeded (e.g. configured through the deployment)."""
        from app.application.integration_workflows import IntegrationPacks

        try:
            await IntegrationPacks(self).seed_active()
        except Exception:
            logger.exception("seeding integration default workflows failed")

    def _start_takeover(self) -> None:
        from app.application.instance_takeover import InstanceTakeover, get_traffic_signal, make_identity

        if self.instance_generation_backend is None:
            from app.infrastructure.persistence.instance_generation_backend import (
                MongoInstanceGenerationBackend,
            )

            self.instance_generation_backend = MongoInstanceGenerationBackend(
                self.settings.resolved_mongodb_uri(), self.settings.mongodb_database,
                doc_id=self.settings.instance_takeover_doc_key(),
            )
        s = self.settings
        # Traffic gate: the TrafficSeenMiddleware (app.api.app) sets this on
        # the first real request.
        serving_check = get_traffic_signal() if s.instance_takeover_traffic_gate else None
        self.instance_takeover = InstanceTakeover(
            self.instance_generation_backend,
            make_identity(s.cloud_run_revision),
            on_active=self._on_takeover_active,
            on_yield=self._on_takeover_yield,
            poll_s=s.instance_takeover_poll_s,
            heartbeat_s=s.instance_takeover_heartbeat_s,
            claim_delay_s=s.instance_takeover_claim_delay_s,
            handover_timeout_s=s.instance_takeover_handover_timeout_s,
            serving_check=serving_check,
            churn_max_claims=s.instance_takeover_churn_max_claims,
            churn_window_s=s.instance_takeover_churn_window_s,
        )
        self._takeover_task = asyncio.create_task(self.instance_takeover.run())
        self._takeover_task.add_done_callback(self._on_takeover_task_done)

    def _on_takeover_task_done(self, task: asyncio.Task) -> None:
        """The takeover task ended: fine after a yield or on shutdown, a bug otherwise.

        ERROR (Sentry) when it died. If it died before this process went
        active, the schedulers and startup recovery never started: start them
        now, as without the takeover, so the service is not left without them.
        """
        if task.cancelled():
            return
        exc = task.exception()
        state = getattr(self.instance_takeover, "state", None)
        if exc is None and state in ("yielded", "stopped"):
            return
        logger.error(
            "instance takeover task ended unexpectedly in state %s", state,
            exc_info=(type(exc), exc, exc.__traceback__) if exc is not None else None,
        )
        if state in ("active", "yielded", "stopped"):
            return
        logger.error("instance takeover: starting schedulers and startup recovery without the takeover")
        try:
            self._start_execution_services()
        except Exception:
            logger.exception("starting the schedulers after the takeover task died failed")

    async def _on_takeover_active(self) -> None:
        """This process serves now: start what a restart starts."""
        self._start_execution_services()

    async def _on_takeover_yield(self) -> None:
        """A newer process took over: stop starting work, send runners there.

        The runs executing here stop and their leases end now, so the new
        process's takeover sweeper resumes them on its next pass (without
        run ownership: they are left as a crash leaves them and its startup
        recovery resumes them). Their crash-loop counters are zeroed first, as
        this is a hand-over, not a crash, so repeated deploys never quarantine
        a long run.
        """
        from app.application.runners import get_runner_hub

        await self._stop_execution_services()
        if self.pubsub_subscriber is not None:
            try:
                self.pubsub_subscriber.stop()
            except Exception:
                logger.exception("stopping the Pub/Sub subscriber on hand-over failed")
        await get_runner_hub().retire()
        reset = getattr(self.run_repository, "reset_recovery_attempts", None)
        if reset is not None:
            for run_id in list(self.live_runners):
                try:
                    await reset(run_id)
                except Exception:
                    logger.warning("run %s: resetting recovery attempts on hand-over failed", run_id, exc_info=True)
        if self.run_ownership is not None:
            await self.run_ownership.stop()
        logger.warning(
            "handed over to a newer instance; %d run(s) in this process are left for its recovery",
            len(self.live_runners),
        )

    @property
    def step_output_store(self) -> Any:
        """Step-output offload over the stream store, or None when disabled."""
        if self._step_output_store is None and self.stream_store is not None:
            settings = getattr(self, "settings", None)
            if settings is None or getattr(settings, "step_output_offload", True):
                from app.infrastructure.orchestration.step_outputs import StepOutputStore

                self._step_output_store = StepOutputStore(
                    self.stream_store,
                    inline_max_bytes=getattr(settings, "step_output_inline_max_bytes", 256),
                    hydrate_max_bytes=getattr(
                        settings, "step_input_hydrate_max_bytes", 32 * 1024 * 1024
                    ),
                )
        return self._step_output_store

    def _inject_runner_dependencies(self, runner: YamlGraphRunner) -> None:
        """Inject shared repositories onto a runner instance.

        Deliberately excludes `_callback_base_url` — its value is NOT uniform
        across call sites (some use `agent_callback_url or base_url`, one uses
        plain `base_url`, one doesn't set it at all), so each call site keeps
        setting that one itself to avoid silently changing existing behavior.
        """
        if self.agent_backend is not None:
            runner._agent_backend = self.agent_backend
        if self.sentry is not None:
            runner._sentry = self.sentry
        if self.github is not None:
            runner._github = self.github
        if self.brain is not None:
            runner._brain = self.brain
        if self.pvc_lease_repository is not None:
            runner._pvc_lease_repository = self.pvc_lease_repository
        if self.agent_task_repository is not None:
            runner._agent_task_repository = self.agent_task_repository
        if self.warm_pod_repository is not None:
            runner._warm_pod_repository = self.warm_pod_repository
        if self.data_source_backend is not None:
            runner._data_source_backend = self.data_source_backend
        if self.data_source_executor is not None:
            runner._data_source_executor = self.data_source_executor
        if self.stream_store is not None:
            runner._stream_store = self.stream_store
            if self.step_output_store is not None:
                runner._step_output_store = self.step_output_store
        if self.data_artifact_backend is not None:
            runner._data_artifact_backend = self.data_artifact_backend
        if self.approval_service is not None:
            runner._approval_service = self.approval_service
        if self.script_backend is not None:
            runner._script_backend = self.script_backend
        if self.service_token_provider is not None:
            runner._service_token_provider = self.service_token_provider
        if self.workflow_storage is not None:
            runner._storage_backend = self.workflow_storage
        if self.run_ownership is not None:
            runner._run_ownership = self.run_ownership

    async def _stream_store_housekeeping(self) -> None:
        """Check the stream store and sweep it, after the server is serving.

        Runs once, detached. A configuration fault here is loud in the log and
        will also fail the first data source step with the bucket named, which
        is enough -- refusing to boot over it turned out to cost more than it
        bought, because "cannot reach the bucket in ten seconds" and "the
        bucket is misconfigured" are not the same statement and only the
        second is worth an outage.
        """
        if self.stream_store is None:
            return
        check_ready = getattr(self.stream_store, "check_ready", None)
        if check_ready is not None:
            try:
                await asyncio.wait_for(
                    asyncio.to_thread(check_ready),
                    timeout=self.settings.stream_ready_timeout_seconds,
                )
                logger.info("data stream store: ready")
            except asyncio.TimeoutError:
                logger.warning(
                    "data stream store: readiness check did not finish within "
                    "%ss. Data source steps may fail; check the bucket and the "
                    "service account's access.",
                    self.settings.stream_ready_timeout_seconds,
                )
            except Exception:
                logger.exception("data stream store: not usable")
        try:
            # Pinned streams are the exception: a `data` step told somebody
            # they could download those, so they are held to the much longer
            # artifact window instead of being swept with the backlog.
            await self.stream_store.purge_older_than(
                self.settings.stream_ttl_seconds,
                pinned_seconds=self.settings.data_artifact_ttl_seconds,
            )
        except Exception:
            logger.exception("failed to purge expired data streams")

    async def _load_datasources_mcp(self) -> None:
        """Publish data source MCP tools, then connect the local MCP server.

        Retried with backoff because the mounted /mcp/datasources endpoint is
        only reachable after the HTTP server has started accepting requests.
        """
        if self.data_source_backend is None:
            return
        from app.api.mcp.datasources_server import (
            get_datasources_mcp,
            rebuild_datasource_tools,
        )
        delay = 2.0
        for attempt in range(1, 7):
            await asyncio.sleep(delay)
            try:
                await rebuild_datasource_tools(
                    get_datasources_mcp(), unwrap(self.data_source_backend), lambda: self
                )
                await self.mcp_tools_provider.refresh_server("datasources")
                logger.info("datasources MCP tools loaded")
                return
            except Exception:
                logger.debug(
                    "datasources MCP load attempt %d failed — retrying", attempt,
                    exc_info=True,
                )
                delay = min(delay * 2, 30.0)
        logger.warning("datasources MCP tools unavailable after 6 attempts")

    async def _load_registry(self) -> None:
        """Populate yaml_graph_registry from the configured backend."""
        assert self.workflow_backend is not None
        try:
            definitions = await unwrap(self.workflow_backend).list()
        except Exception:
            logger.exception("Failed to load workflow definitions from backend — registry will be empty")
            return
        self.yaml_graph_registry = build_registry_from_definitions(
            definitions,
            llm=self.llm,
            llm_factory=self.llm_factory,
            mcp_tools_provider=self.mcp_tools_provider,
            openhands=self.openhands,
            run_repository=self.run_repository,
            checkpointer=self.checkpointer,
        )
        # Inject agent_backend and callback_base_url into every runner so that
        # agent steps can look up AgentDefinitions and build callback URLs.
        for wf_id in self.yaml_graph_registry.list_ids():
            runner = self.yaml_graph_registry.get(wf_id)
            if runner is not None:
                self._inject_runner_dependencies(runner)
                runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
        logger.info("Loaded %d workflow definition(s) from backend", len(definitions))
        await self._setup_all_schedules()
        await self._setup_all_pubsub_triggers()

    async def _setup_all_schedules(self) -> None:
        """Bring the stored schedules in line with every workflow (and migrate
        cron steps that never had a schedule document)."""
        if self.schedules is None:
            return
        ids = set(self.yaml_graph_registry.list_ids())
        for wf_id in sorted(ids):
            runner = self.yaml_graph_registry.get(wf_id)
            if runner is not None:
                await self._sync_workflow_schedules(wf_id, runner)
        try:
            await self.schedules.prune_workflows(ids)
        except Exception:
            logger.exception("pruning schedules of deleted workflows failed")

    async def _sync_workflow_schedules(self, workflow_id: str, runner: YamlGraphRunner | None) -> None:
        if self.schedules is None:
            return
        try:
            await self.schedules.sync_workflow(
                workflow_id,
                list(runner.steps) if runner is not None else None,
                enabled=bool(getattr(runner, "enabled", True)) if runner is not None else False,
            )
        except Exception:
            logger.exception("syncing the schedules of workflow '%s' failed", workflow_id)

    # ── Pub/Sub triggers ─────────────────────────────────────────────────────

    async def _setup_all_pubsub_triggers(self) -> None:
        if self.pubsub_subscriber is None:
            return
        for wf_id in self.yaml_graph_registry.list_ids():
            runner = self.yaml_graph_registry.get(wf_id)
            if runner:
                await self._register_pubsub_steps(runner)

    async def _register_pubsub_steps(self, runner: YamlGraphRunner) -> None:
        """Make the subscriber's registrations match *runner*'s ``pubsub`` steps.

        Syncing rather than re-registering is what lets a removed ``pubsub`` node
        drop its subscription: steps the definition no longer has are released,
        and a subscription whose last consumer is gone is torn down.

        A step that cannot yield a spec (missing topic, unknown datasource) is
        logged and left out — one broken trigger must not stop the remaining
        workflows from loading.
        """
        if self.pubsub_subscriber is None:
            return
        entries = []
        for step in runner.steps:
            if step.get("type") != "pubsub":
                continue
            try:
                spec = await self._build_pubsub_spec(step)
            except Exception as exc:
                logger.error(
                    "Pub/Sub step '%s' in workflow '%s' is not usable: %s",
                    step["id"], runner.id, exc,
                )
                continue
            entries.append((step["id"], spec, self._make_pubsub_job(runner.id, step)))
        await self.pubsub_subscriber.sync_workflow(runner.id, entries)

    async def _build_pubsub_spec(self, step: dict) -> PubSubTriggerSpec:
        """Resolve a ``pubsub`` step into a subscriber spec.

        A step may name a pre-configured event, in which case that event
        supplies topic / subscription / schema and the step's own fields
        override whatever it sets.  ``datasource`` is the pre-events spelling
        of ``event`` and is still honoured: it resolves against the events
        first (the migration keeps ids), then against a leftover
        ``kind="pubsub"`` data source.
        """
        topic = (step.get("topic") or "").strip()
        subscription = (step.get("subscription") or "").strip()
        event_schema = step.get("schema") or None
        project_id = (step.get("project_id") or "").strip()
        event_id = (step.get("event") or step.get("datasource") or "").strip()

        if event_id:
            source = await self._resolve_event_source(event_id)
            topic = topic or source.topic
            subscription = subscription or source.subscription
            project_id = project_id or source.project_id
            event_schema = event_schema or source.event_schema

        if not topic:
            raise ValueError("no topic configured (set `topic`, or point `event` at an event)")

        return PubSubTriggerSpec(
            topic=topic,
            project_id=project_id or (self.settings.pubsub_project_id or ""),
            subscription=subscription,
            event_schema=event_schema,
            ack_deadline_seconds=int(step.get("ack_deadline_seconds") or self.settings.pubsub_ack_deadline_seconds),
            max_messages=int(step.get("max_messages") or self.settings.pubsub_max_messages),
            datasource_id=event_id,
        )

    async def _resolve_event_source(self, event_id: str) -> EventDefinition:
        """The event *event_id* names, from the events or from a legacy source.

        Raises ``ValueError`` when it resolves to nothing usable, so the caller
        can log the step as broken and leave the other triggers alone.
        """
        if self.event_backend is not None:
            event = await self.event_backend.get(event_id)
            if event is not None:
                return event
        if self.data_source_backend is None:
            if self.event_backend is None:
                raise ValueError(
                    f"step references event '{event_id}' but no event backend is configured"
                )
            raise ValueError(f"event '{event_id}' not found")
        source = await self.data_source_backend.get(event_id)
        if source is None:
            raise ValueError(f"event '{event_id}' not found")
        if source.kind != "pubsub" or source.pubsub is None:
            raise ValueError(f"'{event_id}' is not an event")
        return EventDefinition(
            id=source.id,
            name=source.name,
            description=source.description,
            topic=source.pubsub.topic,
            subscription=source.pubsub.subscription,
            project_id=source.pubsub.project_id,
            event_schema=source.pubsub.event_schema,
        )

    async def _save_pubsub_subscription(self, spec: PubSubTriggerSpec, subscription_path: str) -> None:
        """Persist a just-created subscription as an event.

        A subscription created from scratch is only useful to the next workflow
        if it can be found again, so it is written back: onto the event the
        step named, or as a new event keyed by topic.
        """
        if self.event_backend is None:
            return

        if spec.datasource_id:
            event = await self.event_backend.get(spec.datasource_id)
            if event is None:
                return
            if event.subscription == subscription_path:
                return
            event.subscription = subscription_path
            event.touch()
            await self.event_backend.update(event.id, event)
            logger.info(
                "Pub/Sub subscription %s saved onto event '%s'",
                subscription_path, spec.datasource_id,
            )
            return

        event_id = _pubsub_source_id(spec.topic)
        existing = await self.event_backend.get(event_id)
        if existing is not None:
            if existing.subscription != subscription_path:
                existing.subscription = subscription_path
                existing.touch()
                await self.event_backend.update(existing.id, existing)
            return

        defn = EventDefinition(
            id=event_id,
            name=spec.topic,
            description="Created from a workflow Pub/Sub trigger",
            topic=spec.topic,
            subscription=subscription_path,
            project_id=spec.project_id,
            event_schema=spec.event_schema,
        )
        defn.touch()
        await self.event_backend.create(defn)
        logger.info("Event '%s' created for topic %s", event_id, spec.topic)

    def _make_pubsub_job(self, workflow_id: str, step: dict):
        """Build the event callback that starts a run for one pubsub step.

        The callback returns as soon as the run is saved, and the subscriber
        acks the message then; the run itself executes in a background task.
        Holding the message for the whole run (minutes to hours for agent
        steps) meant every carrier restart, and every run longer than the
        client's lease limit, redelivered it and started the run a second time
        next to the one startup recovery resumed. The saved run carries the
        trigger payload, so recovery can restart it from the first step.

        A message that already started a run of this workflow (same topic and
        message id, enforced by a unique index) is acked without a new run.
        If saving the run fails for any other reason the error propagates and
        the message is nacked for redelivery.
        """
        step_id = step["id"]
        request_template = step.get("request_template", "")

        async def job(payload: dict, meta: dict) -> None:
            now = datetime.datetime.now(datetime.timezone.utc)
            request = request_template or json.dumps(payload)
            request = (
                request
                .replace("{now}", now.isoformat())
                .replace("{date}", now.strftime("%Y-%m-%d"))
            )
            try:
                if self.workflow_backend is not None:
                    defn = await self.workflow_backend.get(workflow_id)
                    if defn is None:
                        logger.warning("Pub/Sub job: workflow '%s' not found", workflow_id)
                        return
                    runner = build_runner_from_definition(
                        defn,
                        llm=self.llm,
                        llm_factory=self.llm_factory,
                        mcp_tools_provider=self.mcp_tools_provider,
                        registry=self.yaml_graph_registry,
                        run_repository=self.run_repository,
                        openhands=self.openhands,
                        checkpointer=self.checkpointer,
                    )
                    self._inject_runner_dependencies(runner)
                    runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
                    definition_snapshot: dict | None = defn.to_raw_dict()
                else:
                    runner = self.yaml_graph_registry.get(workflow_id)
                    if runner is None:
                        logger.warning("Pub/Sub job: workflow '%s' not in registry", workflow_id)
                        return
                    definition_snapshot = None

                # A disabled workflow fires no triggers. The job stays registered
                # so re-enabling needs no restart; it just declines to run.
                try:
                    ensure_workflow_enabled(runner)
                except WorkflowDisabledError as exc:
                    logger.info("Pub/Sub trigger skipped: %s", exc.detail)
                    return
            except Exception:
                logger.exception("Pub/Sub job: preparing workflow '%s' failed", workflow_id)
                return

            thread_id = str(uuid4())
            trigger_info = {**meta, "triggered_at": now.isoformat(), "step_id": step_id}
            initial_state = {
                "request": request,
                "trigger_payload": payload,
                "trigger_info": trigger_info,
            }
            message_id = str(meta.get("message_id") or "")
            run = GraphRun(
                id=thread_id,
                graph_id=workflow_id,
                user_request=request,
                status="running",
                workflow_definition=definition_snapshot,
                # Saved with the run so startup recovery can restart it from
                # the first step once the message is acked.
                state={"trigger_payload": payload, "trigger_info": trigger_info},
                step_statuses={s["id"]: "pending" for s in runner.steps},
                trigger_message_id=f"{meta.get('topic') or ''}/{message_id}" if message_id else None,
            )
            try:
                await self.run_repository.create(run)
            except DuplicateTriggerError:
                logger.warning(
                    "Pub/Sub message %s redelivered: workflow '%s' already has a run for it; not starting another",
                    message_id, workflow_id,
                )
                return

            self.live_runners[thread_id] = runner
            logger.info(
                "Pub/Sub trigger started run %s for workflow '%s' (message %s)",
                thread_id, workflow_id, message_id or "?",
            )
            self._start_background_run(runner, run, initial_state)

        return job

    # ── Sentry webhook trigger ───────────────────────────────────────────────

    async def dispatch_sentry_webhook(
        self, resource: str, payload: dict, *, request_id: str | None = None,
    ) -> dict[str, int]:
        """Start a run of every enabled workflow whose ``sentry_trigger`` step
        matches this (already verified) Sentry delivery.

        One run per workflow and delivery: the first matching trigger step of
        a workflow wins. A step's dedup window suppresses further runs for the
        same Sentry issue until it expires; a run that could not be saved
        gives its claim back so the next delivery can try again.
        """
        from app.infrastructure.sentry import trigger as st

        counts = {"runs": 0, "duplicates": 0, "unmatched": 0}
        issue = st.normalize(resource, payload)
        if issue is None:
            return counts
        default_window = int(getattr(self.settings, "sentry_dedup_window_seconds", 86400))
        for wf_id in self.yaml_graph_registry.list_ids():
            registered = self.yaml_graph_registry.get(wf_id)
            if registered is None:
                continue
            step = next(
                (s for s in registered.steps if s.get("type") == st.STEP_TYPE and st.matches(s, issue)),
                None,
            )
            if step is None:
                counts["unmatched"] += 1
                continue
            key = st.dedup_key(wf_id, step["id"], issue)
            window = st.dedup_window(step, default_window)
            if window and self.sentry_dedup is not None and not await self.sentry_dedup.claim(key, window):
                counts["duplicates"] += 1
                logger.info(
                    "Sentry trigger: issue %s already started workflow '%s' within %ss; skipped",
                    issue["issue_id"], wf_id, window,
                )
                continue
            try:
                run_id = await self._start_sentry_run(wf_id, step, issue, request_id)
            except Exception:
                logger.exception("Sentry trigger: starting workflow '%s' failed", wf_id)
                run_id = None
            if run_id is None:
                if window and self.sentry_dedup is not None:
                    await self.sentry_dedup.release(key)
                continue
            if window and self.sentry_dedup is not None:
                await self.sentry_dedup.attach_run(key, run_id)
            counts["runs"] += 1
        return counts

    async def _start_sentry_run(
        self, workflow_id: str, step: dict, issue: dict, request_id: str | None,
    ) -> str | None:
        from app.infrastructure.sentry import trigger as st

        trigger_info = {
            "source": "sentry",
            "resource": issue["resource"],
            "action": issue["action"],
            "request_id": request_id,
            "step_id": step["id"],
        }
        run_id = await self.start_triggered_run(
            workflow_id, st.request_text(issue), issue, trigger_info,
            # Sentry retries a delivery with the same Request-ID.
            f"sentry/{request_id}" if request_id else None,
        )
        if run_id is not None:
            logger.info(
                "Sentry trigger started run %s for workflow '%s' (issue %s, %s.%s)",
                run_id, workflow_id, issue["issue_id"], issue["resource"], issue["action"],
            )
        return run_id

    async def start_triggered_run(
        self,
        workflow_id: str,
        request: str,
        payload: dict,
        trigger_info: dict,
        trigger_message_id: str | None,
    ) -> str | None:
        """Start a run of *workflow_id* for an external event (Sentry, GitHub).

        Seeds ``trigger_payload`` / ``trigger_info``, which the workflow's
        trigger step republishes. ``None``: the workflow is unknown or
        disabled, or *trigger_message_id* already started a run of it.
        """
        source = trigger_info.get("source") or "event"
        if self.workflow_backend is not None:
            defn = await self.workflow_backend.get(workflow_id)
            if defn is None:
                logger.warning("%s trigger: workflow '%s' not found", source, workflow_id)
                return None
            runner = build_runner_from_definition(
                defn,
                llm=self.llm,
                llm_factory=self.llm_factory,
                mcp_tools_provider=self.mcp_tools_provider,
                registry=self.yaml_graph_registry,
                run_repository=self.run_repository,
                openhands=self.openhands,
                checkpointer=self.checkpointer,
            )
            self._inject_runner_dependencies(runner)
            runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
            definition_snapshot: dict | None = defn.to_raw_dict()
        else:
            runner = self.yaml_graph_registry.get(workflow_id)
            if runner is None:
                return None
            definition_snapshot = None
        try:
            ensure_workflow_enabled(runner)
        except WorkflowDisabledError as exc:
            logger.info("%s trigger skipped: %s", source, exc.detail)
            return None

        now = datetime.datetime.now(datetime.timezone.utc)
        # ``_pr_head_dedup_key`` is a private internal key passed by the GitHub
        # event router for rules with ``dedupe: pr_head``; extract it here so it
        # is not stored in the trigger_info seen by the workflow.
        pr_head_dedup_key: str | None = trigger_info.pop("_pr_head_dedup_key", None)  # type: ignore[arg-type]
        trigger_info = {**trigger_info, "triggered_at": now.isoformat()}
        thread_id = str(uuid4())
        run = GraphRun(
            id=thread_id,
            graph_id=workflow_id,
            user_request=request,
            status="running",
            workflow_definition=definition_snapshot,
            state={"trigger_payload": payload, "trigger_info": trigger_info},
            step_statuses={s["id"]: "pending" for s in runner.steps},
            trigger_message_id=trigger_message_id,
            pr_head_dedup_key=pr_head_dedup_key,
        )
        try:
            await self.run_repository.create(run)
        except DuplicateTriggerError:
            logger.warning("%s delivery %s already started workflow '%s'", source, trigger_message_id, workflow_id)
            return None
        except DuplicatePrHeadError:
            logger.info(
                "%s pr_head dedup: workflow '%s' already has a run for %s", source, workflow_id, pr_head_dedup_key
            )
            return None
        self.live_runners[thread_id] = runner
        self._start_background_run(
            runner, run, {"request": request, "trigger_payload": payload, "trigger_info": trigger_info},
        )
        return thread_id

    # ── GitHub events ────────────────────────────────────────────────────────

    async def _has_pr_head_run(self, graph_id: str, pr_head_key: str) -> bool:
        """True when a run exists in the DB for *(graph_id, pr_head_key)*.

        Used by the GitHub event router to short-circuit before the expensive
        enrich + list_check_runs calls when the same (repo, PR, SHA) has
        already been handled.  The key is permanent: it stays set on terminal runs
        (``failed`` / ``cancelled`` / ``rejected`` too), so this stays True and
        only a new head SHA gets a new run.
        """
        if self.run_repository is None:
            return False
        run = await self.run_repository.find_by_pr_head_key(graph_id, pr_head_key)
        return run is not None

    def github_router(self):
        """The GitHub event use case, bound to this container's run starter."""
        from app.application.github_events import GitHubEventRouter

        router = self.__dict__.get("_github_router")
        if router is None or router._github is not self.github:
            router = GitHubEventRouter(
                self.github,
                start_workflow=self.start_triggered_run,
                spawn=self._spawn_background,
                delivery_window_seconds=int(getattr(self.settings, "github_delivery_dedup_seconds", 259200)),
                default_dedup_seconds=int(getattr(self.settings, "github_dedup_window_seconds", 3600)),
                find_pr_head_run=self._has_pr_head_run,
            )
            object.__setattr__(self, "_github_router", router)
        return router

    def _spawn_background(self, coro) -> asyncio.Task:
        task = asyncio.create_task(coro)
        self.background_runs.add(task)
        task.add_done_callback(self.background_runs.discard)
        return task

    def _start_background_run(self, runner: YamlGraphRunner, run: GraphRun, initial_state: dict) -> asyncio.Task:
        """Execute a saved run in a background task, kept alive in ``background_runs``."""

        async def drive() -> None:
            try:
                await stream_graph_to_pause(
                    runner, run, self.run_repository, initial_state, base_url=self.settings.base_url,
                )
            except Exception:
                logger.exception("run %s (workflow '%s'): execution failed", run.id, run.graph_id)
            finally:
                if run.status in ("completed", "failed", "cancelled", "rejected"):
                    self.live_runners.pop(run.id, None)

        task = asyncio.create_task(drive(), name=f"run-{run.id}")
        self.background_runs.add(task)
        task.add_done_callback(self.background_runs.discard)
        return task

    async def _fire_cron(self, fire: ScheduleFire) -> str:
        """Start the run of one cron fire.

        Idempotent per fire: the run carries ``trigger_message_id``
        ``cron:<workflow>:<step>:<fire time>``, unique per workflow, so a fire
        re-run by another replica (the first died mid-fire) starts nothing.
        ``max_pending`` > 0 skips the fire while that many runs of this step
        are still incomplete (default 1: one at a time).
        """
        workflow_id = fire.workflow_id or ""
        step_id = fire.step_id or ""
        fire_iso = fire.fire_at.isoformat()
        trigger_id = f"cron:{workflow_id}:{step_id}:{fire_iso}"
        if fire.max_pending > 0:
            count = getattr(self.run_repository, "count_incomplete_by_trigger_prefix", None)
            if count is not None:
                pending = await count(workflow_id, f"cron:{workflow_id}:{step_id}:")
                if pending >= fire.max_pending:
                    raise ScheduleSkip(f"{pending} run(s) of this schedule still incomplete (max_pending={fire.max_pending})")
        if self.workflow_backend is not None:
            defn = await self.workflow_backend.get(workflow_id)
            if defn is None:
                raise ScheduleSkip(f"workflow '{workflow_id}' not found")
            runner = build_runner_from_definition(
                defn,
                llm=self.llm,
                llm_factory=self.llm_factory,
                mcp_tools_provider=self.mcp_tools_provider,
                registry=self.yaml_graph_registry,
                run_repository=self.run_repository,
                openhands=self.openhands,
                checkpointer=self.checkpointer,
            )
            self._inject_runner_dependencies(runner)
            runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
            definition_snapshot: dict | None = defn.to_raw_dict()
        else:
            registered = self.yaml_graph_registry.get(workflow_id)
            if registered is None:
                raise ScheduleSkip(f"workflow '{workflow_id}' not in registry")
            runner = registered
            definition_snapshot = None
        # A disabled workflow fires no triggers (its schedule is off too; this
        # covers a fire claimed just before the switch).
        try:
            ensure_workflow_enabled(runner)
        except WorkflowDisabledError as exc:
            raise ScheduleSkip(exc.detail) from exc

        now = datetime.datetime.now(datetime.timezone.utc)
        template = str(fire.payload.get("request_template") or f"Scheduled run of {workflow_id}")
        request = template.replace("{now}", now.isoformat()).replace("{date}", now.strftime("%Y-%m-%d"))
        trigger_info = {
            "triggered_at": now.isoformat(),
            "type": "cron",
            "scheduled_at": fire_iso,
            "step_id": step_id,
        }
        thread_id = str(uuid4())
        run = GraphRun(
            id=thread_id,
            graph_id=workflow_id,
            user_request=request,
            status="running",
            workflow_definition=definition_snapshot,
            # Saved with the run so a takeover can restart it from the first step.
            state={"trigger_info": trigger_info},
            step_statuses={s["id"]: "pending" for s in runner.steps},
            trigger_message_id=trigger_id,
        )
        try:
            await self.run_repository.create(run)
        except DuplicateTriggerError:
            logger.info("cron fire %s already started a run of workflow '%s'", fire_iso, workflow_id)
            return "duplicate: run already started"
        self.live_runners[thread_id] = runner
        logger.info("cron fire %s started run %s of workflow '%s'", fire_iso, thread_id, workflow_id)
        self._start_background_run(runner, run, {"request": request, "trigger_info": trigger_info})
        return f"started run {thread_id}"

    async def refresh_runner(self, workflow_id: str) -> None:
        """Rebuild the registry runner for *workflow_id* after a definition change.

        Existing live runners (in-flight runs) are NOT replaced — they keep the
        definition snapshot they started with.
        """
        if self.workflow_backend is None:
            return
        # Pub/Sub registrations are not cleared up front: dropping them before
        # re-reading the definition would cancel (and delete) a subscription
        # the saved definition still wants. _register_pubsub_steps syncs
        # instead, and the deleted-workflow branch below unregisters
        # explicitly. Schedules are shared by every replica and rewritten from
        # the saved definition (on, off, retimed, removed).
        # The registry is global: rebuilt from the stored definition whoever's
        # request triggered the refresh, never from what that caller can see.
        defn = await unwrap(self.workflow_backend).get(workflow_id)
        if defn is not None:
            runner = build_runner_from_definition(
                defn,
                llm=self.llm,
                llm_factory=self.llm_factory,
                mcp_tools_provider=self.mcp_tools_provider,
                registry=self.yaml_graph_registry,
                run_repository=self.run_repository,
                openhands=self.openhands,
                checkpointer=self.checkpointer,
            )
            self._inject_runner_dependencies(runner)
            runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
            self.yaml_graph_registry._runners[workflow_id] = runner
            await self._sync_workflow_schedules(workflow_id, runner)
            await self._register_pubsub_steps(runner)
            logger.info("Registry runner refreshed for workflow '%s'", workflow_id)
        else:
            if self.pubsub_subscriber is not None:
                self.pubsub_subscriber.unregister_workflow(workflow_id)
            self.yaml_graph_registry._runners.pop(workflow_id, None)
            await self._sync_workflow_schedules(workflow_id, None)
            logger.info("Registry runner removed for workflow '%s'", workflow_id)

    async def _recover_incomplete_runs(self, statuses: tuple[str, ...] | None = None) -> None:
        """On startup, find runs still marked running/waiting_* and restore them.

        With run ownership, only paused runs (*statuses* = the waiting ones)
        are restored here; running runs are taken over by the takeover
        sweeper once their lease runs out, on whichever replica gets there
        first.

        Crash-loop guard: each resume is counted on the run document
        (``recovery_attempts``, atomic ``$inc``) *before* it starts, so the
        count survives the process being killed by the very run it resumed.
        The counter is zeroed whenever the run completes a step (see
        ``stream_graph_to_pause``) or is parked again in a waiting state, so
        it only measures consecutive recoveries without progress. A run found
        with ``recovery_attempts >= run_recovery_max_attempts`` crashed the
        server that many times in a row: it is failed instead of resumed and
        its workflow is disabled.

        One run failing to recover never stops the others.
        """
        try:
            candidates = (
                await self.run_repository.list_recovery_candidates(statuses)
                if statuses is not None
                else await self.run_repository.list_recovery_candidates()
            )
        except Exception:
            logger.exception("Failed to query incomplete runs for recovery")
            return
        # Runs this process already executes (started while it waited for the
        # hand-over) are not recovered a second time.
        candidates = [c for c in candidates if c.id not in self.live_runners]
        if statuses is not None:
            # Job attempts belong to their parent's execution (closed with it).
            candidates = [c for c in candidates if c.kind != "job"]
        if not candidates:
            return
        logger.info("Recovering %d incomplete run(s) after restart", len(candidates))
        max_attempts = self.settings.run_recovery_max_attempts
        for candidate in candidates:
            try:
                if candidate.kind == "job":
                    # Not executed on recovery (just closed), so never counted.
                    run = await self.run_repository.get(candidate.id)
                    if run is not None:
                        await self._recover_run(run)
                    continue
                if max_attempts > 0 and candidate.recovery_attempts >= max_attempts:
                    await self._quarantine_crash_looping_run(candidate.id, candidate.graph_id, candidate.recovery_attempts)
                    continue
                run = await self.run_repository.begin_recovery(candidate.id)
                if run is None:
                    continue  # finished or failed since the candidate list was read
                await self._recover_run(run)
                if run.status in ("waiting_approval", "waiting_agent", "waiting_quota"):
                    # Re-parked without executing anything: the recovery itself
                    # survived, so this is not a crash loop.
                    run.recovery_attempts = 0
                    await self.run_repository.reset_recovery_attempts(run.id)
            except Exception:
                logger.exception("Failed to recover run %s", candidate.id)

    async def _quarantine_crash_looping_run(self, run_id: str, workflow_id: str, attempts: int) -> None:
        """Fail a run that crashed the server on every recovery, and disable its workflow."""
        error = (
            f"auto-failed: crashed the server on {attempts} consecutive recoveries "
            f"(workflow '{workflow_id}' disabled to prevent a restart loop)"
        )
        logger.error(
            "run %s (workflow '%s'): resumed %d times on startup without progress and the server "
            "went down each time — NOT resuming it; marking failed and disabling the workflow",
            run_id, workflow_id, attempts,
        )
        await self.run_repository.fail_incomplete(run_id, error)
        await self._disable_workflow(workflow_id, reason=f"run {run_id} crash-looped the server")

    async def _disable_workflow(self, workflow_id: str, reason: str) -> None:
        # The in-memory runner first, so nothing can trigger it on this process
        # even when persisting the flag fails (e.g. a read-only ConfigMap).
        runner = self.yaml_graph_registry.get(workflow_id)
        if runner is not None:
            runner.enabled = False
        if self.workflow_backend is None:
            logger.warning("workflow '%s' disabled in memory only (no workflow backend): %s", workflow_id, reason)
            return
        try:
            backend = unwrap(self.workflow_backend)
            defn = await backend.get(workflow_id)
            if defn is None:
                logger.warning("workflow '%s' not found; cannot persist disable (%s)", workflow_id, reason)
                return
            if defn.enabled:
                defn.enabled = False
                await backend.update(workflow_id, defn)
            await self.refresh_runner(workflow_id)
            logger.error("workflow '%s' disabled: %s", workflow_id, reason)
        except Exception:
            logger.exception("Failed to persist disable of workflow '%s' (%s)", workflow_id, reason)

    async def _cancel_if_pr_closed(self, run: GraphRun, runner: Any) -> bool:
        """Check if the PR associated with *run* is still open.

        Returns True (and runs the full PR-closed teardown) when the PR has been
        closed or merged.  Returns False and does nothing when the PR is still
        open, the run has no PR context, or the GitHub integration is absent.
        Only the GitHub API call is wrapped in a try/except; persistence and
        teardown errors propagate so the caller is not misled into thinking the
        run was left in a valid state.
        """
        trigger = (run.state or {}).get("trigger_payload") or {}
        pr_number_raw = str(trigger.get("pr_number") or "").strip()
        repo = str(trigger.get("repo") or "").strip()
        installation = str(trigger.get("installation_id") or "").strip()
        if not (pr_number_raw and repo and self.github is not None):
            return False
        # Narrow try to just the GitHub API call so a persist/teardown failure
        # propagates instead of silently returning False (= "PR is open, resume").
        pr: dict[str, Any] | None = None
        try:
            pr_number = int(pr_number_raw)
            client = await self.github.client_for(installation or None, [repo])
            pr = await client.get_pull(repo, pr_number)
        except Exception as exc:
            logger.warning("run %s: could not check PR state on recovery (%s); continuing", run.id, exc)
            return False
        pr_state = str(pr.get("state") or "open").lower()
        merged = bool(pr.get("merged"))
        if pr_state != "closed" and not merged:
            return False
        label = "merged" if merged else "closed"
        reason = f"PR #{pr_number} in {repo} is {label} — nothing to do"
        logger.info("run %s: PR closed/merged during wait, cancelling: %s", run.id, reason)
        run.status = "cancelled"
        run.state = {**(run.state or {}), "error": reason, "_pr_closed_cancel": True}
        run.touch()
        await self.run_repository.update(run)
        if runner is not None:
            from app.infrastructure.orchestration.yaml_graph import _pr_closed_teardown
            await _pr_closed_teardown(runner, run, self.run_repository)
        else:
            await self._teardown_without_runner(run)
        return True

    async def _pr_closed_reason(self, run: GraphRun) -> str | None:
        """Reason text when the run's trigger PR is closed/merged, else None.

        Fails open: no PR context, no GitHub integration or an API error all
        read as "not closed".
        """
        pr_ref = self._trigger_pr(run)
        if pr_ref is None or self.github is None:
            return None
        repo, pr_number, installation = pr_ref
        try:
            client = await self.github.client_for(installation or None, [repo])
            pr = await client.get_pull(repo, pr_number)
        except Exception as exc:
            logger.warning("run %s: could not check PR state (%s); treating as open", run.id, exc)
            return None
        merged = bool(pr.get("merged"))
        if str(pr.get("state") or "open").lower() != "closed" and not merged:
            return None
        return f"PR #{pr_number} in {repo} is {'merged' if merged else 'closed'} — nothing to do"

    @staticmethod
    def _trigger_pr(run: GraphRun) -> tuple[str, int, str] | None:
        """(repo, pr_number, installation_id) of the run's trigger PR, or None."""
        trigger = (run.state or {}).get("trigger_payload") or {}
        repo = str(trigger.get("repo") or "").strip()
        raw = str(trigger.get("pr_number") or "").strip()
        if not (repo and raw):
            return None
        try:
            return repo, int(raw), str(trigger.get("installation_id") or "").strip()
        except ValueError:
            return None

    async def _teardown_without_runner(self, run: GraphRun) -> None:
        """Runner-independent teardown for a run that ends without its workflow.

        Cancels child job runs (fenced), terminates agents, releases PVCs and
        gives the claim label back.  ``on_finish`` steps cannot run without a
        runner, hence the direct label release.  Every part is best effort.
        """
        from app.infrastructure.orchestration.yaml_graph import _cancel_child_runs, _cleanup_pvc
        from app.services.agent_cleanup import cleanup_run_agents
        try:
            await _cancel_child_runs(run, self.run_repository)
        except Exception:
            logger.warning("run %s: child cancel failed during runner-less teardown", run.id, exc_info=True)
        try:
            await cleanup_run_agents(
                run.id, self.settings, warm_pod_repository=self.warm_pod_repository,
                run_repository=self.run_repository,
            )
        except Exception:
            logger.warning("run %s: agent cleanup failed during runner-less teardown", run.id, exc_info=True)
        if self.pvc_lease_repository is not None:
            await _cleanup_pvc(run, self.pvc_lease_repository, self.settings.agent_namespace)
        await self._try_release_carrier_label(run)

    _DEFAULT_CLAIM_LABEL = "carrier-fixing"

    @classmethod
    def _claim_labels(cls, run: GraphRun, runner: Any = None) -> list[str]:
        """Labels the run's workflow releases on finish.

        Taken from the ``on_finish`` ``github remove_labels`` steps: of the
        runner when given, else of the run's stored definition snapshot (which
        survives even when no runner can be built).  Templated labels are
        skipped.  Falls back to ``carrier-fixing`` only when nothing is known.
        """
        steps = getattr(runner, "on_finish_steps", None) if runner is not None else None
        if not isinstance(steps, list):
            definition = run.workflow_definition
            steps = definition.get("on_finish") if isinstance(definition, dict) else None
        labels: list[str] = []
        for step in steps if isinstance(steps, list) else []:
            if not (isinstance(step, dict) and step.get("type") == "github" and step.get("operation") == "remove_labels"):
                continue
            raw = step.get("labels") or []
            for item in raw if isinstance(raw, list) else str(raw).split(","):
                text = str(item).strip()
                if text and "{" not in text and text not in labels:
                    labels.append(text)
        return labels or [cls._DEFAULT_CLAIM_LABEL]

    async def _try_release_carrier_label(self, run: GraphRun, runner: Any = None) -> None:
        """Best-effort: remove the claim label(s) directly, without ``on_finish``.

        Used when no runner is available (or the run is failed without one),
        so a full ``run_on_finish`` cannot run.  Labels come from
        :meth:`_claim_labels`; repo and PR number from the trigger payload.
        """
        if self.github is None:
            return
        pr_ref = self._trigger_pr(run)
        if pr_ref is None:
            return
        repo, pr_number, installation = pr_ref
        try:
            client = await self.github.client_for(installation or None, [repo])
        except Exception as exc:
            logger.warning("run %s: could not release claim label directly: %s", run.id, exc)
            return
        for label in self._claim_labels(run, runner):
            try:
                await client.remove_label(repo, pr_number, label)
                logger.info("run %s: released '%s' label directly (no runner available)", run.id, label)
            except Exception as exc:
                logger.warning("run %s: could not release '%s' label directly: %s", run.id, label, exc)

    async def _recover_run(self, run: GraphRun) -> None:
        if run.status == "waiting_quota":
            # Parked in a runtime's quota queue: nothing runs it, the queue
            # resumes it (app.application.quota_queue).
            return
        if run.kind == "job":
            # A dynamic job attempt has no graph of its own: the parent's dynamic
            # step re-dispatches lost attempts when the parent recovers. Close
            # this one and free whatever agent it was holding.
            from app.services.agent_cleanup import cleanup_run_agents
            await cleanup_run_agents(
                run.id, self.settings, warm_pod_repository=self.warm_pod_repository, run_repository=self.run_repository,
            )
            run.status = "cancelled"
            run.state = {**(run.state or {}), "error": "Backend restarted; the parent run retries this job"}
            run.touch()
            await self.run_repository.update(run)
            return
        runner = self._build_runner_for_recovery(run)
        if runner is None:
            logger.warning("run %s: cannot recover — workflow '%s' not available", run.id, run.graph_id)
            closed_reason = await self._pr_closed_reason(run)
            if closed_reason is not None:
                run.status = "cancelled"
                run.state = {**(run.state or {}), "error": closed_reason, "_pr_closed_cancel": True}
            else:
                run.status = "failed"
                # Keep trigger_payload etc.: the reconciler / claim release need it.
                run.state = {**(run.state or {}), "error": "Workflow definition not available after server restart"}
            run.touch()
            await self.run_repository.update(run)
            # The run ends here whatever the PR state, and nobody else will
            # release its claim label or stop its children/agents.
            await self._teardown_without_runner(run)
            return

        # Reconstruct accumulated state from persisted step outputs (in step order)
        accumulated: dict[str, Any] = {"request": run.user_request}
        last_done: str | None = None
        for step in runner.steps:
            sid = step["id"]
            if run.step_statuses.get(sid) in ("finished", "skipped"):
                last_done = sid
                output = run.step_outputs.get(sid)
                if output and isinstance(output, dict):
                    accumulated.update(output)

        # Seed internal state keys (e.g. _openhands_conv_*, _conv_map) persisted
        # mid-step by _save_conv_id — these exist in run.state but not yet in
        # step_outputs when the server crashed before the step completed.
        if run.state and isinstance(run.state, dict):
            for k, v in run.state.items():
                if k.startswith("_") and v is not None:
                    accumulated.setdefault(k, v)
            # Event-triggered runs are saved with their trigger before the
            # Pub/Sub message is acked, so a run that died before its first
            # step finished still has the event to start over from.
            for k in ("trigger_payload", "trigger_info"):
                v = run.state.get(k)
                if isinstance(v, dict) and not v.get("__ref__"):
                    accumulated.setdefault(k, v)

        config = {"configurable": {"thread_id": run.id}}

        if run.status == "waiting_agent":
            # PR-state guard: if the trigger PR was closed/merged while the agent
            # was running, cancel now instead of reconnecting or failing.
            if await self._cancel_if_pr_closed(run, runner):
                return
            # If the agent URL is known, probe it — the pod may still be running.
            agent_url = run.agent_url
            agent_alive = False
            if agent_url:
                try:
                    from app.runtime.k8s import K8sRuntime
                    agent_alive = await K8sRuntime(namespace=self.settings.agent_namespace).is_alive(agent_url)
                except Exception:
                    pass
                if not agent_alive:
                    try:
                        from app.runtime.docker import DockerRuntime
                        agent_alive = await DockerRuntime(
                            registry_username=self.settings.docker_registry_username,
                            registry_password=self.settings.docker_registry_password,
                        ).is_alive(agent_url)
                    except Exception:
                        pass

            if agent_alive:
                # Pod survived the restart — reconnect by restoring the runner so
                # agent callbacks (/agent/output, /agent/question, etc.) can reach it.
                self.live_runners[run.id] = runner
                logger.info(
                    "run %s: waiting_agent on restart — agent at %s still alive, reconnected",
                    run.id, agent_url,
                )
                return

            # Agent is gone — clean up and mark failed.
            try:
                from app.runtime.k8s import K8sRuntime
                await K8sRuntime(namespace=self.settings.agent_namespace).terminate_by_run_id(None, run.id)
            except Exception:
                logger.debug("run %s: k8s release cleanup on recovery failed", run.id, exc_info=True)
            try:
                from app.runtime.docker import DockerRuntime
                await DockerRuntime(
                    registry_username=self.settings.docker_registry_username,
                    registry_password=self.settings.docker_registry_password,
                ).terminate_by_run_id(None, run.id)
            except Exception:
                logger.debug("run %s: docker cleanup on recovery failed", run.id, exc_info=True)
            run.status = "failed"
            run.agent_url = None
            run.state = {**(run.state or {}), "error": "Agent container lost due to server restart"}
            run.touch()
            await self.run_repository.update(run)
            logger.info("run %s: waiting_agent on restart — agent gone, marked failed", run.id)
            return

        if run.status == "waiting_approval":
            # PR-state guard: if the trigger PR was closed/merged while waiting
            # for approval, cancel now instead of restoring the checkpoint.
            if await self._cancel_if_pr_closed(run, runner):
                return
            # With MongoDB checkpointer the interrupt state is already persisted.
            # Check for a valid checkpoint before falling back to re-execution.
            try:
                snap = await runner.graph.aget_state(config)
                has_checkpoint = bool(snap.next) or bool(getattr(snap, "interrupts", ()))
            except Exception:
                has_checkpoint = False

            if has_checkpoint:
                self.live_runners[run.id] = runner
                logger.info("run %s: waiting_approval restored from MongoDB checkpoint", run.id)
                return

            # No checkpoint (pre-MongoDB run) — fall back to re-execution
            if last_done is not None:
                try:
                    await runner.graph.aupdate_state(config, accumulated, as_node=last_done)
                except Exception:
                    logger.exception("run %s: aupdate_state failed during recovery", run.id)
                    run.status = "failed"
                    run.state = {"error": "State recovery failed after server restart"}
                    run.touch()
                    await self.run_repository.update(run)
                    return

            resume_input: Any = None if last_done else accumulated
            try:
                async for _ in runner.graph.astream(resume_input, config, stream_mode="updates"):
                    pass
            except Exception:
                logger.exception("run %s: approval interrupt refire failed", run.id)
                run.status = "failed"
                run.state = {"error": "Approval state recovery failed after server restart"}
                run.touch()
                await self.run_repository.update(run)
                return
            self.live_runners[run.id] = runner
            logger.info("run %s: waiting_approval re-armed (approval_step=%s)", run.id, run.current_step)

        else:  # "running"
            if last_done is not None:
                try:
                    await runner.graph.aupdate_state(config, accumulated, as_node=last_done)
                except Exception:
                    logger.exception("run %s: aupdate_state failed during recovery", run.id)
                    run.status = "failed"
                    run.state = {"error": "State recovery failed after server restart"}
                    run.touch()
                    await self.run_repository.update(run)
                    return

            resume_input = None if last_done else accumulated
            self.live_runners[run.id] = runner
            asyncio.create_task(self._resume_run(runner, run, resume_input))
            logger.info("run %s: resuming execution from last completed step=%s", run.id, last_done)

    async def _resume_run(self, runner: YamlGraphRunner, run: GraphRun, input_value: Any) -> None:
        try:
            await stream_graph_to_pause(runner, run, self.run_repository, input_value)
        except Exception:
            logger.exception("run %s: resumed execution failed", run.id)
        finally:
            if run.status in ("completed", "failed", "cancelled", "rejected"):
                self.live_runners.pop(run.id, None)

    def _build_runner_for_recovery(self, run: GraphRun) -> YamlGraphRunner | None:
        if run.workflow_definition is not None:
            # Build from the exact definition snapshot stored at run-start time
            try:
                runner = YamlGraphRunner(
                    run.workflow_definition,
                    llm=self.llm,
                    llm_factory=self.llm_factory,
                    mcp_tools_provider=self.mcp_tools_provider,
                    openhands=self.openhands,
                    checkpointer=self.checkpointer,
                )
                runner._registry = self.yaml_graph_registry
                runner._run_repository = self.run_repository
                self._inject_runner_dependencies(runner)
                runner._callback_base_url = self.settings.agent_callback_url or self.settings.base_url
                return runner
            except Exception:
                logger.exception("run %s: failed to build runner from definition snapshot", run.id)
        # Fall back to the live registry (e.g. legacy runs without a snapshot)
        return self.yaml_graph_registry.get(run.graph_id)

    async def _fail_lost_agent_run(self, run: GraphRun, reason: str) -> None:
        """Mark a waiting_agent run as failed and best-effort terminate its pod."""
        run.status = "failed"
        run.agent_url = None
        run.state = {**(run.state or {}), "error": reason}
        if run.current_step:
            run.step_statuses = {**(run.step_statuses or {}), run.current_step: "failed"}
            run.step_outputs = {**(run.step_outputs or {}), run.current_step: {"error": reason}}
        run.touch()
        await self.run_repository.update(run)
        try:
            from app.runtime.k8s import K8sRuntime
            await K8sRuntime(namespace=self.settings.agent_namespace).terminate_by_run_id(None, run.id)
        except Exception:
            logger.debug("run %s: k8s cleanup in watcher failed", run.id, exc_info=True)
        try:
            from app.runtime.docker import DockerRuntime
            await DockerRuntime(
                registry_username=self.settings.docker_registry_username,
                registry_password=self.settings.docker_registry_password,
            ).terminate_by_run_id(None, run.id)
        except Exception:
            logger.debug("run %s: docker cleanup in watcher failed", run.id, exc_info=True)

    async def _cleanup_expired_warm_pods(self) -> None:
        """Periodic sweep: helm-uninstall warm pods whose TTL has expired."""
        if self.warm_pod_repository is None:
            return
        try:
            now = datetime.datetime.now(datetime.timezone.utc)
            expired = await self.warm_pod_repository.list_expired(now)
            for record in expired:
                try:
                    from app.runtime.k8s import K8sRuntime
                    rt = K8sRuntime(namespace=self.settings.agent_namespace)
                    await rt.uninstall_release(record.release_name)
                except Exception:
                    logger.debug("warm pod cleanup: uninstall '%s' failed", record.release_name, exc_info=True)
                try:
                    await self.warm_pod_repository.delete(record.run_id, record.agent_id)
                except Exception:
                    logger.debug("warm pod cleanup: delete record failed for %s|%s", record.run_id, record.agent_id, exc_info=True)
        except Exception:
            logger.exception("_cleanup_expired_warm_pods sweep failed")

    async def _watch_waiting_agents(self) -> None:
        """Periodic sweep: detect crashed agent pods for waiting_agent runs."""
        try:
            runs = await self.run_repository.list_incomplete()
            candidates = [r for r in runs if r.status == "waiting_agent" and r.agent_url]
            for run in candidates:
                try:
                    import httpx
                    alive = False
                    try:
                        async with httpx.AsyncClient(timeout=5.0) as http:
                            resp = await http.get(f"{run.agent_url}/health")
                            alive = resp.is_success
                    except Exception:
                        alive = False
                    if not alive:
                        # TOCTOU guard: re-fetch before marking failed
                        fresh = await self.run_repository.get(run.id)
                        if fresh is not None and fresh.status == "waiting_agent":
                            logger.info(
                                "run %s: agent at %s unreachable — marking failed",
                                run.id, run.agent_url,
                            )
                            await self._fail_lost_agent_run(fresh, "Agent pod health check failed")
                except Exception:
                    logger.exception("run %s: error in waiting_agent watcher sweep", run.id)
        except Exception:
            logger.exception("_watch_waiting_agents sweep failed")

    async def shutdown(self) -> None:
        await self._stop_execution_services()
        if self.run_ownership is not None:
            # Graceful stop is a hand-over, not a crash: no quarantine count,
            # and the leases end now so a peer resumes the runs right away.
            for run_id in self.run_ownership.held_run_ids():
                try:
                    await self.run_repository.reset_recovery_attempts(run_id)
                except Exception:
                    logger.debug("run %s: resetting recovery attempts on shutdown failed", run_id, exc_info=True)
            await self.run_ownership.stop()
            set_run_ownership(None)
        if self.pubsub_subscriber is not None:
            self.pubsub_subscriber.stop()
        for task in (self._recover_task, self._datasources_mcp_task, self._takeover_task):
            if task is not None and not task.done():
                task.cancel()
        if self.instance_takeover is not None:
            await self.instance_takeover.stop()
        if self.instance_generation_backend is not None:
            try:
                await self.instance_generation_backend.close()
            except Exception:
                logger.debug("closing the instance generation backend failed", exc_info=True)
        await self.mcp_tools_provider.stop()
        if self.schedule_backend is not None:
            try:
                await self.schedule_backend.close()
            except Exception:
                logger.debug("closing the schedule backend failed", exc_info=True)
        await self.mongo_provider.close()
        if self.checkpointer is not None:
            self.checkpointer.close()
        if isinstance(unwrap(self.workflow_backend), MongoWorkflowBackend):
            await unwrap(self.workflow_backend).close()
        if isinstance(unwrap(self.agent_backend), MongoAgentBackend):
            await unwrap(self.agent_backend).close()
        close = getattr(self.definition_repo_backend, "close", None)
        if close is not None:
            await close()
        if self.runner_backend is not None and hasattr(self.runner_backend, "close"):
            await self.runner_backend.close()
        if hasattr(unwrap(self.runtime_pool_backend), "close"):
            await unwrap(self.runtime_pool_backend).close()
        if self.concurrency_backend is not None and hasattr(self.concurrency_backend, "close"):
            await self.concurrency_backend.close()
        if isinstance(unwrap(self.data_source_backend), MongoDataSourceBackend):
            await unwrap(self.data_source_backend).close()
        if isinstance(self.approval_backend, MongoApprovalBackend):
            await self.approval_backend.close()
        if isinstance(self.event_backend, MongoEventBackend):
            await self.event_backend.close()


def _pubsub_source_id(topic: str) -> str:
    """Stable event id for a topic: ``pubsub-<last path segment>``."""
    name = topic.rsplit("/", 1)[-1] if topic else "topic"
    slug = re.sub(r"[^a-zA-Z0-9_-]+", "-", name).strip("-").lower() or "topic"
    return f"pubsub-{slug}"


def _fake_llm(reason: str) -> BaseChatModel:
    from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
    from langchain_core.messages import AIMessage
    return FakeMessagesListChatModel(responses=[AIMessage(content=reason)])


def build_llm_for(provider: str | None, model: str | None, settings: Settings) -> BaseChatModel:
    """Build an LLM for an integration name + optional model override.

    `provider` is the `name` of an entry in `LLM_INTEGRATIONS`. All integrations
    are treated as OpenAI/LiteLLM-compatible: a single ChatOpenAI client is
    constructed with the integration's `base_url`, `api_key`, and `model`.

    Resolution order for the model: step override > integration's `default_model`.
    """
    if not provider:
        return _fake_llm("LLM not configured. Set LLM_PROVIDER to one of the configured LLM_INTEGRATIONS.")
    integration = settings.get_llm_integration(provider)
    if integration is None:
        return _fake_llm(
            f"LLM integration '{provider}' is not defined in LLM_INTEGRATIONS."
        )
    from langchain_openai import ChatOpenAI
    if integration.uses_google_adc():
        # The Bearer is a ~1h ADC access token, so it must not be captured
        # here: the httpx auth hook sets a current one on every request and
        # overrides the SDK's placeholder key.
        import httpx

        from app.infrastructure.auth.google_adc_token import GoogleAdcAuth

        return ChatOpenAI(
            model=model or integration.default_model,
            api_key="google-adc",  # type: ignore[arg-type]  # placeholder, replaced per request
            base_url=integration.base_url,
            max_tokens=16000,
            http_client=httpx.Client(auth=GoogleAdcAuth(), timeout=httpx.Timeout(600, connect=15)),
            http_async_client=httpx.AsyncClient(auth=GoogleAdcAuth(), timeout=httpx.Timeout(600, connect=15)),
        )
    return ChatOpenAI(
        model=model or integration.default_model,
        api_key=integration.resolved_api_key(),  # type: ignore[arg-type]
        base_url=integration.base_url,
        max_tokens=16000,
    )


def build_llm(settings: Settings) -> BaseChatModel:
    return build_llm_native(settings.llm_provider, None, settings)


def build_llm_native(
    provider: str | None,
    model: str | None,
    settings: Settings,
    max_tokens: int = 8096,
) -> BaseChatModel:
    """Build an LLM supporting both LLM_INTEGRATIONS and standalone API keys.

    Resolution order:
    1. LLM_INTEGRATIONS lookup (OpenAI-compatible endpoint) — if a matching
       integration is configured, use it.
    2. Native provider via standalone API key fields on Settings.
       Supported: ``anthropic``, ``openai``, ``google``.
    3. Falls back to a fake LLM with an informative error message.
    """
    resolved_provider = provider or settings.llm_provider

    # 1. Try LLM_INTEGRATIONS first
    if resolved_provider and settings.get_llm_integration(resolved_provider):
        return build_llm_for(resolved_provider, model, settings)

    # 2. Native providers via standalone Settings fields
    if resolved_provider == "anthropic" or (not resolved_provider and settings.anthropic_api_key):
        from langchain_anthropic import ChatAnthropic
        return ChatAnthropic(
            model=model or "claude-opus-4-7",
            api_key=settings.anthropic_api_key,  # type: ignore[arg-type]
            max_tokens=max_tokens,
        )
    if resolved_provider == "openai" or (not resolved_provider and settings.openai_api_key):
        from langchain_openai import ChatOpenAI
        return ChatOpenAI(
            model=model or "gpt-4o",
            api_key=settings.openai_api_key,  # type: ignore[arg-type]
            max_tokens=max_tokens,
        )
    if resolved_provider == "google" or (not resolved_provider and settings.google_api_key):
        from langchain_google_genai import ChatGoogleGenerativeAI
        return ChatGoogleGenerativeAI(
            model=model or "gemini-2.0-flash",
            google_api_key=settings.google_api_key,
            max_output_tokens=max_tokens,
        )

    return _fake_llm(
        f"No LLM configured for provider '{resolved_provider}'. "
        "Set LLM_PROVIDER and configure either LLM_INTEGRATIONS or a standalone API key."
    )


def _make_llm_factory(settings: Settings) -> Callable[[str | None, str | None], BaseChatModel]:
    """Return a factory that builds an LLM with optional per-step provider/model overrides."""
    def factory(provider: str | None, model: str | None) -> BaseChatModel:
        return build_llm_for(provider or settings.llm_provider, model, settings)
    return factory


def _build_workflow_backend(settings: Settings) -> WorkflowDefinitionBackend:
    if settings.workflow_backend_type == "mongodb":
        return MongoWorkflowBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    # Local-files backend: treat every loaded definition as read-only because
    # in production the directory is a k8s ConfigMap volume (readOnly: true).
    return LocalFilesWorkflowBackend(settings.graph_definitions_path, readonly=False)


def _build_stream_store(settings: Settings) -> DataStreamStore:
    """The store every data source result is written to.

    Object storage is a second implementation of the same ABC, not a second
    kind of storage bolted alongside it, so selecting it changes nothing about
    how a result is produced or read — only where the bytes end up.  ``local``
    stays the default: an unconfigured deployment must keep behaving exactly as
    it did before this choice existed.
    """
    backend = (settings.stream_backend or "local").strip().lower()
    if backend == "gcs":
        from app.infrastructure.datasources.datastream_gcs import GcsStreamStore

        logger.info(
            "data stream store: gcs bucket '%s'%s%s",
            settings.stream_gcs_bucket,
            f" prefix '{settings.stream_gcs_prefix}'" if settings.stream_gcs_prefix else "",
            f" project '{settings.stream_gcs_project}'" if settings.stream_gcs_project else "",
        )
        return GcsStreamStore(
            settings.stream_gcs_bucket,
            prefix=settings.stream_gcs_prefix,
            project=settings.stream_gcs_project,
        )
    if backend != "local":
        # Refused rather than silently defaulted: a typo in STREAM_BACKEND
        # would otherwise put a deployment that meant to be durable back on
        # ephemeral pod disk, and nothing would say so until a restart.
        raise ValueError(
            f"STREAM_BACKEND '{settings.stream_backend}' is not a known data "
            f"stream store; use 'local' or 'gcs'"
        )
    return LocalDiskStreamStore(settings.stream_dir)


def build_container(settings: Settings) -> ApplicationContainer:
    from app.infrastructure.persistence.claims import MongoClaimStore
    from app.infrastructure.persistence.integration_pack_backend import MongoIntegrationPackMarkerStore
    from app.infrastructure.brain.integration import GbrainIntegration, set_current
    from app.infrastructure.integration_settings import MongoIntegrationSettingsStore

    llm = build_llm(settings)
    llm_factory = _make_llm_factory(settings)
    mcp_tools_provider = McpToolsProvider(settings)
    openhands = OpenHandsAdapter(settings)
    mongo_provider = MongoClientProvider(settings)
    run_repository = mongo_provider.get_repository()
    pvc_lease_repository = mongo_provider.get_pvc_lease_repository()
    agent_task_repository = mongo_provider.get_agent_task_repository()
    warm_pod_repository = mongo_provider.get_warm_pod_repository()
    workflow_backend = _build_workflow_backend(settings)
    # Agent definitions are always stored in MongoDB (no local-files backend).
    agent_backend = MongoAgentBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    # Data source definitions are likewise MongoDB-only.
    data_source_backend = MongoDataSourceBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    # Events (Pub/Sub topics workflows subscribe to) are likewise MongoDB-only.
    event_backend = MongoEventBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    # Python script library is likewise MongoDB-only.
    script_backend = MongoScriptBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    # Per-workflow storage: one collection, entries owned by workflow id.
    workflow_storage = MongoWorkflowStorageBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    service_token_provider = ServiceTokenProvider(settings)
    # Where every data source result is written.
    # Required, not optional: results do not travel as values, so every
    # data source call needs somewhere to write its stream.
    stream_store = _build_stream_store(settings)
    data_source_executor = DataSourceExecutor(
        token_provider=service_token_provider, stream_store=stream_store
    )
    approval_backend = MongoApprovalBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    approval_service = ApprovalService(
        approval_backend,
        settings,
        workflow_backend=workflow_backend,
        run_repository=run_repository,
    )
    checkpointer = MongoDBCheckpointSaver(
        MongoClient(settings.resolved_mongodb_uri()),
        db_name=settings.mongodb_database,
    )
    team_directory = MongoTeamDirectory(settings.resolved_mongodb_uri(), settings.mongodb_database)
    from app.infrastructure.persistence.runner_backend import MongoRunnerBackend
    runner_backend = MongoRunnerBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    from app.infrastructure.persistence.definition_repo_backend import MongoDefinitionRepoBackend
    from app.infrastructure.persistence.runtime_pool_backend import MongoRuntimePoolBackend
    runtime_pool_backend = MongoRuntimePoolBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    from app.infrastructure.persistence.concurrency_backend import MongoConcurrencyBackend
    concurrency_backend = MongoConcurrencyBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    from app.infrastructure.brain.integration import MongoTeamBrainStores

    brain = GbrainIntegration(
        settings,
        MongoIntegrationSettingsStore(settings.resolved_mongodb_uri(), settings.mongodb_database, "gbrain"),
        team_stores=MongoTeamBrainStores(settings.resolved_mongodb_uri(), settings.mongodb_database),
        team_directory=team_directory,
    )
    set_current(brain)
    from app.infrastructure.persistence.schedule_backend import MongoScheduleBackend

    schedule_backend = MongoScheduleBackend(settings.resolved_mongodb_uri(), settings.mongodb_database)
    run_ownership = (
        RunOwnershipService(
            run_repository,
            lease_ttl_s=settings.run_lease_ttl_s,
            heartbeat_s=settings.run_heartbeat_s,
            acquire_wait_s=settings.run_acquire_wait_s,
        )
        if settings.run_ownership_enabled
        else None
    )
    # Registry starts empty; populated asynchronously in startup().
    return ApplicationContainer(
        settings=settings,
        llm=llm,
        llm_factory=llm_factory,
        mcp_tools_provider=mcp_tools_provider,
        yaml_graph_registry=YamlGraphRegistry({}),
        mongo_provider=mongo_provider,
        run_repository=run_repository,
        openhands=openhands,
        workflow_backend=workflow_backend,
        agent_backend=agent_backend,
        data_source_backend=data_source_backend,
        data_source_executor=data_source_executor,
        stream_store=stream_store,
        data_artifact_backend=MongoDataArtifactBackend(
            settings.resolved_mongodb_uri(), settings.mongodb_database
        ),
        approval_backend=approval_backend,
        approval_service=approval_service,
        event_backend=event_backend,
        script_backend=script_backend,
        workflow_storage=workflow_storage,
        service_token_provider=service_token_provider,
        checkpointer=checkpointer,
        pvc_lease_repository=pvc_lease_repository,
        agent_task_repository=agent_task_repository,
        warm_pod_repository=warm_pod_repository,
        runner_backend=runner_backend,
        runtime_pool_backend=runtime_pool_backend,
        definition_repo_backend=MongoDefinitionRepoBackend(settings.resolved_mongodb_uri(), settings.mongodb_database),
        concurrency_backend=concurrency_backend,
        schedule_backend=schedule_backend,
        run_ownership=run_ownership,
        team_directory=team_directory,
        login_script_store=MongoLoginScriptStore(team_directory.database),
        brain=brain,
        sentry=SentryIntegration(
            settings, MongoSentrySettingsStore(settings.resolved_mongodb_uri(), settings.mongodb_database)
        ),
        sentry_dedup=MongoSentryDedupStore(settings.resolved_mongodb_uri(), settings.mongodb_database),
        quota_lock_store=MongoQuotaLockStore(settings.resolved_mongodb_uri(), settings.mongodb_database),
        gbrain_wake_nonces=MongoClaimStore(settings.resolved_mongodb_uri(), settings.mongodb_database, "gbrain_wake_nonces"),
        integration_pack_markers=MongoIntegrationPackMarkerStore(settings.resolved_mongodb_uri(), settings.mongodb_database),
        github=GitHubIntegration(
            settings,
            github_store.mongo_settings_store(settings.resolved_mongodb_uri(), settings.mongodb_database),
            installations=MongoInstallationStore(settings.resolved_mongodb_uri(), settings.mongodb_database),
            policy_store=github_store.mongo_policy_store(settings.resolved_mongodb_uri(), settings.mongodb_database),
            claims=github_store.mongo_claim_store(settings.resolved_mongodb_uri(), settings.mongodb_database),
            oauth_checker=user_sees_installation,
        ),
    )
