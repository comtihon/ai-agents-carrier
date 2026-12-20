from __future__ import annotations

import json
import logging
import os
import re
from functools import lru_cache
from typing import Annotated, Any, Literal

from pydantic import BaseModel, Field, PrivateAttr, field_validator
from pydantic_settings import BaseSettings, NoDecode, SettingsConfigDict


def _default_api_key_env(name: str) -> str:
    """Derive the env var name that carries the API key for an integration."""
    return name.upper().replace("-", "_") + "_API_KEY"


class LLMIntegrationConfig(BaseModel):
    """One LLM provider integration — any OpenAI/LiteLLM-compatible endpoint."""

    name: str
    base_url: str
    default_model: str
    # Name of the env var holding the API key. Defaults to `<NAME>_API_KEY`
    # so a single helm secret-ref is enough for built-in providers.
    api_key_env: str | None = None
    # Models an agent may request through the carrier LLM proxy
    # (MCP_BROKER_ENABLED), as fnmatch globs. ["*"] allows any.
    allowed_models: list[str] = Field(default_factory=lambda: ["*"])
    # Wire format of the upstream, for the LLM proxy: "anthropic" (Messages
    # API, x-api-key) or "openai" (Bearer). "auto" infers it from the URL.
    api_style: Literal["auto", "anthropic", "openai"] = "auto"
    # How carrier authenticates upstream. "api_key": the key named by
    # api_key_env. "google_adc": a short-lived OAuth2 access token from the
    # service's own Google identity (Application Default Credentials /
    # Workload Identity), minted per request; no key is stored. For Vertex AI's
    # OpenAI-compatible endpoint.
    auth: Literal["api_key", "google_adc"] = "api_key"

    def uses_google_adc(self) -> bool:
        return self.auth == "google_adc"

    def is_configured(self) -> bool:
        """Usable without further setup: ADC needs no key, otherwise one must resolve."""
        return self.uses_google_adc() or bool(self.resolved_api_key())

    def resolved_api_style(self) -> str:
        if self.api_style != "auto":
            return self.api_style
        return "anthropic" if "anthropic.com" in self.base_url else "openai"

    def resolved_api_key_env(self) -> str:
        return self.api_key_env or _default_api_key_env(self.name)

    def resolved_api_key(self) -> str | None:
        # Through the secret provider: env, or Secret Manager at time of use.
        return get_settings().get_config_value(self.resolved_api_key_env())


DEFAULT_SERVICE_IDENTITY = "default"


class ServiceIdentityConfig(BaseModel):
    """One outbound OAuth2 service identity (RFC 7523 JWT bearer grant).

    Nothing here is provider-specific: ``scopes`` is forwarded verbatim, so a
    deployment may use plain scopes or any provider's scope URNs. The private
    key may be inlined (``private_key``) or, so a JSON blob in config need not
    embed a PEM, named via ``private_key_env``.
    """

    name: str = DEFAULT_SERVICE_IDENTITY
    # OAuth2 token endpoint of the authorization server.
    token_url: str
    client_id: str
    # `aud` of the client assertion — usually the authorization server issuer.
    audience: str
    # Space-separated scope string, opaque to this code.
    scopes: str = "openid"
    # `kid` header of the signing key, as registered with the provider.
    key_id: str | None = None
    # PEM-encoded RSA private key; literal "\n" escapes are normalized.
    private_key: str | None = None
    # Name of an env var holding the PEM instead of inlining it here.
    private_key_env: str | None = None

    def resolved_private_key(self) -> str | None:
        """The PEM with literal ``\\n`` escapes turned into real newlines.

        Secret managers and env-var injection frequently deliver PEM blocks as
        a single line with escaped newlines, which no PEM parser accepts.
        """
        raw = self.private_key
        if not raw and self.private_key_env:
            raw = get_settings().get_config_value(self.private_key_env)
        if not raw:
            return None
        return raw.replace("\\n", "\n")


class McpIntegrationConfig(BaseModel):
    """One MCP server an agent may be granted.

    Declared entirely in configuration (``MCP_INTEGRATIONS``) so that neither
    the backend nor the agent image carries knowledge of any specific server —
    the same contract ``AgentToolSpec`` has for bash-level tools.  Adding a
    server is a values.yaml entry, not a code change.

    Secrets are named, not inlined: ``api_key_env`` points at an env var the
    deployment fills from a k8s Secret, so the JSON blob itself is safe to keep
    in a ConfigMap.  ``api_key`` remains available for local ``.env`` use.
    """

    name: str
    enabled: bool = True
    transport: Literal["streamable_http", "sse", "stdio"] = "streamable_http"
    # HTTP transports
    url: str | None = None
    # How an HTTP transport authenticates. "bearer" (the default) sends the
    # token below; "none" states that the endpoint genuinely wants no
    # credential, which is what keeps a tokenless entry from being reported as
    # ready when it is really just unconfigured.  Ignored for stdio servers,
    # which authenticate through ``env`` / ``env_from_config`` instead.
    # "github_app" mints a GitHub App installation token per request inside
    # carrier (app.infrastructure.integrations.github_app). Agents reach such
    # a server only through the MCP broker, so it is always proxied; the
    # backend's own MCP client sends a fresh token on every request.
    auth: Literal["bearer", "none", "github_app"] = "bearer"
    # Bearer token: inlined (local dev) or named (production).
    api_key: str | None = None
    api_key_env: str | None = None
    # stdio transport
    command: str | None = None
    args: list[str] = []
    env: dict[str, str] = {}
    # env var name → env var to copy the value from, for stdio servers whose
    # credentials live in the deployment's own secrets.
    env_from_config: dict[str, str] = {}
    # False for stdio servers whose CLI cannot be re-hosted over HTTP by the
    # agent (no --transport/--port flags): the agent then wires them as plain
    # stdio entries instead of pre-starting an HTTP proxy.
    prestart_http: bool = True
    # False for servers the backend must not dial during startup: an agent-side
    # stdio binary absent from the backend container, or a server this very
    # process hosts (only reachable once the HTTP server accepts requests).
    # Such servers are connected later via ``McpToolsProvider.refresh_server``.
    eager_start: bool = True
    # "self_datasources" resolves ``url`` to this process's own mounted
    # /mcp/datasources endpoint at read time; "value" uses ``url`` verbatim.
    url_from: Literal["value", "self_datasources"] = "value"
    # Endpoint a spawned agent must dial when it differs from the one the
    # backend uses — a loopback or in-cluster address the agent's own pod cannot
    # resolve. Empty means the agent gets ``url``.
    agent_url: str | None = None
    # MCP broker (MCP_BROKER_ENABLED): "auto" proxies the server through
    # carrier's /mcp/proxy/<name> whenever it carries a credential (a bearer
    # token, env_from_config, or a GitHub App), so the agent gets only a grant;
    # "proxy" always proxies, "direct" never does (a credential-free server,
    # or an agent-side stdio binary such as a local code index).
    broker: Literal["auto", "proxy", "direct"] = "auto"
    # Operator ceiling on the tools an agent may call through the broker
    # (fnmatch globs). None: every tool the server lists. An agent's mcp
    # addon may narrow this further, never widen it.
    allowed_tools: list[str] | None = None
    # GitHub App servers only (auth "github_app"): also hand agents read-only
    # git clone credentials through the broker
    # (POST /mcp/proxy/<name>/git-credentials, app.api.broker). The token is
    # contents:read on the step's ``github_repositories`` only; a step that
    # lists none gets nothing. Off by default.
    git_read: bool = False

    def git_read_enabled(self) -> bool:
        return self.git_read and self.auth == "github_app"

    def carries_credential(self) -> bool:
        return bool(
            self.auth == "github_app"
            or (self.transport != "stdio" and self.auth == "bearer" and (self.api_key or self.api_key_env))
            or self.env_from_config
        )

    def brokered(self) -> bool:
        """Whether agents reach this server only through carrier's MCP proxy."""
        if self.broker == "proxy" or self.auth == "github_app":
            return True
        if self.broker == "direct":
            return False
        return self.carries_credential()

    def resolved_agent_url(self) -> str | None:
        """The endpoint to hand a spawned agent for this server."""
        return self.agent_url or self.url

    def resolved_api_key(self) -> str | None:
        """The bearer token, from the inline value or the named env var."""
        if self.api_key:
            return self.api_key
        if self.api_key_env:
            return get_settings().get_config_value(self.api_key_env) or None
        return None


class AgentToolEnvSpec(BaseModel):
    """How one env var of a tool is filled.

    One of: a literal ``value``; ``from_config`` naming a backend env var /
    ``.env`` key whose value is copied; or ``github_app: true``, a GitHub App
    installation token (1 hour) minted by carrier when the agent starts —
    narrowed to the step's ``github_repositories`` when it lists any, and to
    ``permissions`` (GitHub permission name → ``read`` / ``write``) when given.
    Nothing here is tool-specific — the operator decides which secret feeds
    which variable.
    """

    value: str | None = None
    from_config: str | None = None
    github_app: bool = False
    permissions: dict[str, str] | None = None


class AgentToolCliSpec(BaseModel):
    """A CLI invocation exposed to the agent as an MCP-style tool call.

    ``args`` is an argv template: ``{name}`` placeholders are filled from the
    tool-call arguments, ``{name|fallback}`` supplies a default.  ``optional``
    appends extra argv only when that argument is present.  Lets a CLI-only
    tool (no HTTP MCP mode) be routed through the agent's mcp() gateway without
    the agent knowing the command's grammar.
    """

    args: list[str] = Field(default_factory=list)
    # Tool-call arguments that must be present; missing ones are an error.
    required: list[str] = Field(default_factory=list)
    # arg-name → argv fragment appended when the caller supplied that arg.
    optional: dict[str, list[str]] = Field(default_factory=dict)
    # Working directory template, e.g. "{repo}".
    cwd: str | None = None
    # Files that must exist under cwd for the call to make sense.
    requires_files: list[str] = Field(default_factory=list)
    timeout_seconds: int = 60
    description: str = ""


class AgentToolWorkspaceHook(BaseModel):
    """A command run once per restored workspace repo before the agent starts.

    Used by tools that keep a per-repo cache or index — the agent runs the hook
    only in repos that already contain ``requires_files``, and never fails the
    run because of it.
    """

    args: list[str] = Field(default_factory=list)
    requires_files: list[str] = Field(default_factory=list)
    timeout_seconds: int = 120


class AgentToolSpec(BaseModel):
    """One bash-level tool an agent may be granted.

    Declared entirely in configuration (``AGENT_TOOLS``) so that neither the
    backend nor the agent image carries knowledge of any specific tool: the
    backend resolves ``env`` and ships it with the tool, the agent checks that
    ``command`` exists locally and registers what it can actually run.
    """

    label: str = ""
    description: str = ""
    # Binary the agent needs on PATH for this tool to be usable.
    command: str | None = None
    # env var name → how to fill it.
    env: dict[str, AgentToolEnvSpec] = Field(default_factory=dict)
    # Regex matching bash commands that exercise this tool (UI/gating hint).
    bash_match: str | None = None
    # MCP-style tool name → CLI invocation template.
    cli_tools: dict[str, AgentToolCliSpec] = Field(default_factory=dict)
    # Optional per-repo command run after the workspace is restored.
    workspace_hook: AgentToolWorkspaceHook | None = None


# Env vars that look like credentials by suffix but belong to the backend only.
_SYSTEM_ONLY_ALIASES = {
    "WEBHOOK_SECRET",
    "SLACK_BOT_TOKEN",
    "SLACK_SIGNING_SECRET",
    "OPENHANDS_API_KEY",
    "DOCKER_REGISTRY_PASSWORD",
    "DOCKER_REGISTRY_USERNAME",
    # The upstream shared-memory credential. Agents reach gbrain only through
    # /mcp/brain with a scoped grant; forwarding this key would hand them
    # unscoped read/write access to the whole company memory.
    "GBRAIN_API_KEY",
    # Per-team gbrain settings, API keys included (see Settings.gbrain_teams).
    "GBRAIN_TEAMS",
    # carrier's executor client at gbrain (client_credentials) and the secret
    # gbrain signs its wake pushes with: either one lets its holder run gbrain
    # maintenance or forge wake-ups.
    "GBRAIN_CLIENT_SECRET",
    "GBRAIN_WAKE_SECRET",
    # Sentry integration credentials. Steps reach Sentry only through the
    # built-in `sentry` step / trigger; the token can resolve and reassign
    # every issue of the organisation, the client secret forges webhooks.
    "SENTRY_AUTH_TOKEN",
    "SENTRY_CLIENT_SECRET",
    # carrier's own error-reporting DSN: lets its holder send fake events
    # into carrier's Sentry project.
    "SENTRY_DSN",
    # GitHub integration credentials (app.infrastructure.github). The private
    # key mints tokens for every installation of the App, the webhook secret
    # forges GitHub events, the client secret impersonates the App in OAuth.
    "GITHUB_APP_PRIVATE_KEY",
    "GITHUB_APP_WEBHOOK_SECRET",
    "GITHUB_APP_CLIENT_SECRET",
    # The backend's own access keys and signing material. Whoever holds one
    # of these controls carrier itself, so no agent, data source or step may
    # ever receive it (Nov 2026 incident hardening).
    "MANAGEMENT_MCP_API_KEY",
    "MCP_DATASOURCES_API_KEY",
    "DATASOURCE_GRANT_SIGNING_KEY",
    "BRAIN_GRANT_SIGNING_KEY",
    "SERVICE_AUTH_PRIVATE_KEY",
    "SERVICE_AUTH_CLIENT_SECRET",
    "GOOGLE_APPLICATION_CREDENTIALS_JSON",
}

# Suffixes that identify credential/secret fields worth forwarding to agents.
_CREDENTIAL_SUFFIXES = ("_API_KEY", "_TOKEN", "_SECRET", "_JSON", "_CREDENTIALS")

# Name of the built-in, in-process data sources MCP bridge.  Named here because
# three places have to agree on it: the built-in registry entry, the addon
# picker that must NOT offer it (see list_mcp_candidates), and the agent
# spawn path that reaches it only through a scoped grant
# (app.steps.agent_executor).
DATASOURCES_MCP_NAME = "datasources"

# Name of the in-process shared memory (gbrain) bridge entry handed to agents.
# Reserved the same way: it is granted only by ``brain_access``, never by an
# ``mcp`` addon checkbox (app.steps.agent_executor).
BRAIN_MCP_NAME = "brain"

_logger = logging.getLogger(__name__)

# Settings fields that hold a secret. With SECRETS_SOURCE=gsm and the field's
# env name listed in SECRET_REFS, reading the attribute returns the value from
# Secret Manager (cached in memory) instead of anything in the environment —
# so every existing ``settings.slack_bot_token``-style call site reads it at
# time of use without being rewritten.
_SECRET_FIELDS: dict[str, str] = {
    "webhook_secret": "WEBHOOK_SECRET",
    "slack_signing_secret": "SLACK_SIGNING_SECRET",
    "slack_bot_token": "SLACK_BOT_TOKEN",
    "openhands_api_key": "OPENHANDS_API_KEY",
    "anthropic_api_key": "ANTHROPIC_API_KEY",
    "openai_api_key": "OPENAI_API_KEY",
    "google_api_key": "GOOGLE_API_KEY",
    "groq_api_key": "GROQ_API_KEY",
    "mistral_api_key": "MISTRAL_API_KEY",
    "google_application_credentials_json": "GOOGLE_APPLICATION_CREDENTIALS_JSON",
    "docker_registry_password": "DOCKER_REGISTRY_PASSWORD",
    "mcp_datasources_api_key": "MCP_DATASOURCES_API_KEY",
    "datasource_grant_signing_key": "DATASOURCE_GRANT_SIGNING_KEY",
    "gbrain_api_key": "GBRAIN_API_KEY",
    "gbrain_client_secret": "GBRAIN_CLIENT_SECRET",
    "gbrain_wake_secret": "GBRAIN_WAKE_SECRET",
    "sentry_auth_token": "SENTRY_AUTH_TOKEN",
    "sentry_client_secret": "SENTRY_CLIENT_SECRET",
    "sentry_dsn": "SENTRY_DSN",
    "github_app_private_key": "GITHUB_APP_PRIVATE_KEY",
    "github_app_webhook_secret": "GITHUB_APP_WEBHOOK_SECRET",
    "github_app_client_secret": "GITHUB_APP_CLIENT_SECRET",
    "brain_grant_signing_key": "BRAIN_GRANT_SIGNING_KEY",
    "callback_grant_signing_key": "CALLBACK_GRANT_SIGNING_KEY",
    "management_mcp_api_key": "MANAGEMENT_MCP_API_KEY",
    "service_auth_client_id": "SERVICE_AUTH_CLIENT_ID",
    "service_auth_key_id": "SERVICE_AUTH_KEY_ID",
    "service_auth_private_key": "SERVICE_AUTH_PRIVATE_KEY",
    "agent_grant_signing_key": "AGENT_GRANT_SIGNING_KEY",
    "mongodb_uri": "MONGODB_URI",
}


def normalize_brain_write_prefix(prefix: Any) -> str | None:
    """Normalize a gbrain write prefix to ``a/b/`` form, or ``None`` if unsafe.

    Strips whitespace and a leading ``/`` and ensures a trailing ``/``. Rejects
    empty values, backslashes, ``.`` / ``..`` / empty segments, and prefixes
    with fewer than two segments (``kb/`` alone is too broad).
    """
    if not isinstance(prefix, str):
        return None
    raw = prefix.strip().lstrip("/")
    if not raw or "\\" in raw:
        return None
    parts = raw.rstrip("/").split("/")
    if any(p in ("", ".", "..") for p in parts):
        return None
    if len(parts) < 2:
        return None
    return "/".join(parts) + "/"


def prefix_allowed(prefix: str, allowed: Any) -> bool:
    """Whether normalized *prefix* is, or lies inside, an allowlisted prefix."""
    return any(prefix.startswith(a) for a in (allowed or []) if isinstance(a, str) and a)


class Settings(BaseSettings):
    app_name: str = "AI Agents Carrier"
    environment: str = "local"
    api_prefix: str = "/api/v1"
    debug: bool = False
    graph_definitions_path: str = Field(default="graphs", alias="GRAPH_DEFINITIONS_PATH")

    # --- CORS ---
    allowed_origins: list[str] = Field(
        default=["http://localhost:3000"],
        alias="ALLOWED_ORIGINS",
    )

    # --- Public base URL (used to build callback URLs in approval notifications) ---
    base_url: str = Field(default="http://localhost:8000", alias="BASE_URL")

    # --- Startup run recovery crash-loop guard ---
    # A run resumed on startup this many times in a row without completing a
    # single step (i.e. the server died each time) is not resumed again: it is
    # marked failed and its workflow disabled. 0 turns the guard off.
    run_recovery_max_attempts: int = Field(default=3, alias="RUN_RECOVERY_MAX_ATTEMPTS")

    # --- Distributed run ownership (app.application.run_ownership) ---
    # The replica executing a run holds a lease on it in MongoDB; run writes
    # are fenced on the run's epoch, and a peer takes over a run whose lease
    # ran out. Off: no leases or fencing; this process resumes the runs left
    # running when it starts (one replica only).
    run_ownership_enabled: bool = Field(default=True, alias="RUN_OWNERSHIP_ENABLED")
    # How long a run's lease lasts without a heartbeat. A replica that died
    # mid-run is taken over this long (plus a sweep) after its last heartbeat.
    run_lease_ttl_s: float = Field(default=60.0, gt=0, alias="RUN_LEASE_TTL_S")
    # How often the executing replica renews its leases (well under the TTL).
    run_heartbeat_s: float = Field(default=15.0, gt=0, alias="RUN_HEARTBEAT_S")
    # Longest a resume waits for another replica to let go of a run it is
    # just pausing (an approval clicked while the pause is still being written).
    run_acquire_wait_s: float = Field(default=15.0, ge=0, alias="RUN_ACQUIRE_WAIT_S")
    # How often every replica looks for runs to take over.
    run_takeover_interval_s: float = Field(default=15.0, gt=0, alias="RUN_TAKEOVER_INTERVAL_S")
    # A running run with no lease at all (written before ownership existed, or
    # set running by a resume that never claimed it) is taken over once it
    # has not been written for this long.
    run_unowned_grace_s: float = Field(default=60.0, ge=0, alias="RUN_UNOWNED_GRACE_S")

    # --- Distributed schedules (app.application.schedules) ---
    # Cron triggers and carrier's periodic sweepers live in the MongoDB
    # `schedules` collection; every replica polls it this often and a fire is
    # claimed by exactly one. Also the worst-case delay of a cron fire.
    schedule_poll_s: float = Field(default=5.0, gt=0, alias="SCHEDULE_POLL_S")
    # A claimed fire whose replica stopped renewing the claim for this long
    # is re-run by another replica (with the same fire key).
    schedule_claim_ttl_s: float = Field(default=120.0, gt=0, alias="SCHEDULE_CLAIM_TTL_S")
    # A cron fire found later than this after its time is a misfire: dropped
    # (misfire: skip, the default) or run once (misfire: catch_up_once).
    cron_misfire_grace_s: float = Field(default=300.0, ge=0, alias="CRON_MISFIRE_GRACE_S")

    # --- Instance takeover (app.application.instance_takeover) ---
    # The newest process claims a generation in MongoDB and older ones hand
    # over (close runner sockets, exit) so only one serves runners and runs.
    # Unset: on when running on Cloud Run (K_SERVICE set) with the MongoDB
    # backend, off elsewhere (local, tests, Kubernetes, whose rollout already
    # stops the old pod). True needs MongoDB.
    instance_takeover_enabled: bool | None = Field(default=None, alias="INSTANCE_TAKEOVER_ENABLED")
    # How often every process reads the generation document.
    instance_takeover_poll_s: float = Field(default=5.0, alias="INSTANCE_TAKEOVER_POLL_S")
    # How often the serving process refreshes its live entry; one without a
    # refresh for 2x this plus a poll counts as dead.
    instance_takeover_heartbeat_s: float = Field(default=15.0, alias="INSTANCE_TAKEOVER_HEARTBEAT_S")
    # Delay after startup before claiming, so the process can already serve
    # (and the platform routes traffic to it) when the old one lets go.
    instance_takeover_claim_delay_s: float = Field(default=10.0, alias="INSTANCE_TAKEOVER_CLAIM_DELAY_S")
    # Longest a new process waits for the old one to hand over before it
    # runs startup recovery and its schedulers anyway.
    instance_takeover_handover_timeout_s: float = Field(default=60.0, alias="INSTANCE_TAKEOVER_HANDOVER_TIMEOUT_S")
    # While an older process is alive, claim only once a real request reached
    # this process (traffic is routed here). Probes on these path prefixes and
    # loopback self-calls do not count. Off: claim after the delay.
    instance_takeover_traffic_gate: bool = Field(default=True, alias="INSTANCE_TAKEOVER_TRAFFIC_GATE")
    instance_takeover_probe_paths: list[str] = Field(
        default_factory=lambda: ["/health", "/ready"], alias="INSTANCE_TAKEOVER_PROBE_PATHS",
    )
    # Churn breaker: more than this many claims within the window means
    # instances keep displacing each other; processes then stop claiming
    # and yielding (ERROR log). 0 turns the breaker off.
    instance_takeover_churn_max_claims: int = Field(default=4, alias="INSTANCE_TAKEOVER_CHURN_MAX_CLAIMS")
    instance_takeover_churn_window_s: float = Field(default=900.0, alias="INSTANCE_TAKEOVER_CHURN_WINDOW_S")
    # Key of the generation document; unset: K_SERVICE (Cloud Run), else
    # "carrier". Two carrier services sharing a database need different keys
    # (set this outside Cloud Run).
    instance_takeover_key: str | None = Field(default=None, alias="INSTANCE_TAKEOVER_KEY")
    # Set by Cloud Run: the service and revision of this instance.
    cloud_run_service: str | None = Field(default=None, alias="K_SERVICE")
    cloud_run_revision: str | None = Field(default=None, alias="K_REVISION")

    def instance_takeover_doc_key(self) -> str:
        """The generation document's ``_id``: one per carrier service."""
        return self.instance_takeover_key or self.cloud_run_service or "carrier"

    def instance_takeover_active(self) -> bool:
        """Whether this process takes part in the instance takeover."""
        if self.instance_takeover_enabled is not None:
            return self.instance_takeover_enabled
        return bool(self.cloud_run_service) and self.workflow_backend_type == "mongodb"

    # --- Webhook / HTTP trigger ---
    webhook_secret: str | None = Field(default=None, alias="WEBHOOK_SECRET")

    # --- Pub/Sub trigger ---
    # Off by default: with no GCP project (tests, local runs) a subscriber
    # would only produce credential errors on every startup.
    pubsub_enabled: bool = Field(default=False, alias="PUBSUB_ENABLED")
    # Project the short topic / subscription names of a `pubsub` trigger step
    # resolve against. Fully qualified paths in a step ignore this.
    pubsub_project_id: str | None = Field(default=None, alias="PUBSUB_PROJECT_ID")
    # Prefix for subscriptions the backend creates itself, so they are
    # recognisable in the console and cannot collide with hand-made ones.
    pubsub_subscription_prefix: str = Field(default="aac-", alias="PUBSUB_SUBSCRIPTION_PREFIX")
    pubsub_ack_deadline_seconds: int = Field(default=60, alias="PUBSUB_ACK_DEADLINE_SECONDS")
    # Upper bound on messages pulled concurrently per subscription.
    pubsub_max_messages: int = Field(default=10, alias="PUBSUB_MAX_MESSAGES")
    # A message that does not match the step's schema is acknowledged and
    # dropped by default — redelivering it forever would be a poison pill.
    # Set false to nack instead (topic-level retry / dead-lettering).
    pubsub_drop_invalid_messages: bool = Field(default=True, alias="PUBSUB_DROP_INVALID_MESSAGES")
    # When the last trigger step using a backend-created subscription goes away
    # (node removed, workflow deleted), delete the subscription too instead of
    # leaving it to accrue a backlog. Subscriptions named by a step or
    # datasource are never deleted — they are not the backend's to remove.
    pubsub_delete_orphaned_subscriptions: bool = Field(
        default=True, alias="PUBSUB_DELETE_ORPHANED_SUBSCRIPTIONS",
    )

    # Topics a `pubsub_publish` step may publish to: comma-separated fnmatch
    # globs, matched against the full projects/<p>/topics/<t> path and the
    # short topic name. Empty (default) disables publishing altogether.
    pubsub_publish_allowed_topics: str = Field(default="", alias="PUBSUB_PUBLISH_ALLOWED_TOPICS")

    # --- Egress policy (see app.infrastructure.net.egress) ---
    # Hosts a data source / http_call may reach although they resolve to a
    # private address, e.g. '["rc-auto-automate.default.svc.cluster.local"]'.
    # Subdomains match. Link-local and metadata targets stay blocked regardless.
    egress_allowed_internal_hosts: list[str] = Field(
        default_factory=list, alias="EGRESS_ALLOWED_INTERNAL_HOSTS"
    )
    # Hosts the backend's own service-identity token may be sent to
    # (http_call ``auth: service_identity`` and data sources with
    # ``type: service_identity``). Subdomains match.
    service_identity_allowed_hosts: list[str] = Field(
        default_factory=list, alias="SERVICE_IDENTITY_ALLOWED_HOSTS"
    )
    # Which hosts a ``from_config`` secret may be stored against, e.g.
    # '{"LEXOFFICE_API_KEY": ["api.lexoffice.io"]}'. A key that is not listed
    # cannot be used through from_config at all.
    secret_host_bindings: dict[str, list[str]] = Field(
        default_factory=dict, alias="SECRET_HOST_BINDINGS"
    )
    # Backend credentials forwarded to every agent step besides the LLM
    # integration keys. Empty by default: tools carry their own secrets
    # (AGENT_TOOLS), anything else must be listed here deliberately. Also the
    # only keys a step's env_vars may take ``from_config``.
    agent_forwarded_config_keys: list[str] = Field(
        default_factory=list, alias="AGENT_FORWARDED_CONFIG_KEYS"
    )
    # Environment variables a workflow template may read as ``{env.NAME}``.
    # Empty by default: templates get no process environment at all. Only
    # non-secret config belongs here; secret-looking names (*_KEY, *_TOKEN,
    # *_SECRET, *_PASSWORD, MONGODB_URI, ...) are refused even when listed.
    template_env_allowlist: list[str] = Field(
        default_factory=list, alias="TEMPLATE_ENV_ALLOWLIST"
    )

    # --- Secrets source (app.core.secrets) ---
    # "env": secrets are read from the process environment (historical).
    # "gsm": every name in SECRET_REFS is read from Secret Manager at time of
    # use with the pod's Workload Identity, cached in memory for
    # SECRETS_CACHE_TTL_SECONDS, and never placed in the environment.
    secrets_source: Literal["env", "gsm"] = Field(default="env", alias="SECRETS_SOURCE")
    # {"NAME": "<secret>[#property][@version]" | "projects/.../versions/N"}.
    # Names, not values: safe to keep in a ConfigMap.
    secret_refs: dict[str, str] = Field(default_factory=dict, alias="SECRET_REFS")
    # Project short secret names resolve in; empty uses GOOGLE_CLOUD_PROJECT.
    secrets_gsm_project: str | None = Field(default=None, alias="SECRETS_GSM_PROJECT")
    secrets_cache_ttl_seconds: float = Field(default=300.0, alias="SECRETS_CACHE_TTL_SECONDS")

    # --- MongoDB authentication ---
    # "uri": MONGODB_URI carries the credential (from env, or from Secret
    # Manager when SECRET_REFS names MONGODB_URI). "gcp-oidc": MONGODB_URI is
    # a credential-free URI and the driver authenticates with the pod's
    # Google identity (MONGODB-OIDC, ENVIRONMENT:gcp) for MONGODB_OIDC_AUDIENCE.
    mongodb_auth: Literal["uri", "gcp-oidc"] = Field(default="uri", alias="MONGODB_AUTH")
    mongodb_oidc_audience: str | None = Field(default=None, alias="MONGODB_OIDC_AUDIENCE")

    # --- Data source credential storage (app.infrastructure.auth.datasource_secrets) ---
    # "plaintext": historical — secrets (and from_config values) are stored
    # in the definition. "protected": from_config / secret_ref are stored as
    # references and resolved per request; a hand-typed secret is encrypted
    # with DATASOURCE_SECRET_KMS_KEY before it is stored.
    datasource_secret_storage: Literal["plaintext", "protected"] = Field(
        default="plaintext", alias="DATASOURCE_SECRET_STORAGE"
    )
    # projects/*/locations/*/keyRings/*/cryptoKeys/* (symmetric).
    datasource_secret_kms_key: str | None = Field(default=None, alias="DATASOURCE_SECRET_KMS_KEY")

    # --- Credential broker for agents (app.api.broker) ---
    # On: agents get a signed, run-bound grant instead of MCP tokens and LLM
    # keys; MCP servers that carry a credential are reached through
    # /mcp/proxy/<name> and LLM providers through /llm-proxy/<name>, where
    # carrier injects the real credential. Off: historical behaviour.
    mcp_broker_enabled: bool = Field(default=False, alias="MCP_BROKER_ENABLED")
    # Asymmetric KMS key version (EC_SIGN_P256_SHA256) that signs agent
    # grants; carrier verifies with its public key. Preferred.
    agent_grant_kms_key_version: str | None = Field(default=None, alias="AGENT_GRANT_KMS_KEY_VERSION")
    # HMAC alternative (a secret; give it through SECRET_REFS). Used only when
    # no KMS key is configured. Deliberately not MCP_DATASOURCES_API_KEY.
    agent_grant_signing_key: str | None = Field(default=None, alias="AGENT_GRANT_SIGNING_KEY")
    # Grants live as long as the step that minted them, capped here.
    agent_grant_max_ttl_seconds: int = Field(default=12 * 3600, alias="AGENT_GRANT_MAX_TTL_SECONDS")
    # Seconds a broker tool list is cached per upstream server.
    mcp_proxy_tools_cache_seconds: float = Field(default=300.0, alias="MCP_PROXY_TOOLS_CACHE_SECONDS")

    # --- Agent identity (app.infrastructure.auth.agent_identity) ---
    # On: a grant is honoured only together with proof of the agent it was
    # issued to — a cluster agent's projected ServiceAccount token (verified
    # with TokenReview and matched to the pod carrier created for the run),
    # or a runner's request signed with its enrolled device key.
    agent_identity_required: bool = Field(default=False, alias="AGENT_IDENTITY_REQUIRED")
    agent_identity_audience: str = Field(default="carrier", alias="AGENT_IDENTITY_AUDIENCE")
    # Ask helm agents for their identity token: the runtime deploys them with
    # ``agentIdentity.enabled=true`` / ``agentIdentity.audience=<audience>``
    # (charts that know the value mount a projected ServiceAccount token and
    # send it as X-Carrier-Agent-Token). Implied by AGENT_IDENTITY_REQUIRED.
    # Needs the TokenReview RBAC (chart: agentIdentity.enabled), since a token
    # that is presented is always verified.
    agent_identity_pod_tokens: bool = Field(default=False, alias="AGENT_IDENTITY_POD_TOKENS")
    # Image digests (sha256:...) an agent pod's containers may run. Empty:
    # the digest is not checked (pod name/UID/namespace still are).
    agent_image_digest_allowlist: list[str] = Field(
        default_factory=list, alias="AGENT_IMAGE_DIGEST_ALLOWLIST"
    )
    # Accepted clock skew for a runner's signed request proof.
    runner_proof_max_age_seconds: int = Field(default=300, alias="RUNNER_PROOF_MAX_AGE_SECONDS")

    # --- GitHub App (app.infrastructure.integrations.github_app) ---
    # Non-secret: the App's private key lives in Cloud KMS and signs the App
    # JWT there (asymmetricSign); it is never in carrier's memory.
    github_app_id: str | None = Field(default=None, alias="GITHUB_APP_ID")
    github_app_installation_id: str | None = Field(default=None, alias="GITHUB_APP_INSTALLATION_ID")
    github_app_kms_key_version: str | None = Field(default=None, alias="GITHUB_APP_KMS_KEY_VERSION")
    github_api_url: str = Field(default="https://api.github.com", alias="GITHUB_API_URL")
    # --- GitHub integration (app.infrastructure.github) ---
    # The same App, connected to any number of installations through the UI
    # (Administration -> GitHub -> Install on GitHub). Settings saved in the UI
    # override these, like Sentry's. GITHUB_APP_ID and GITHUB_APP_KMS_KEY_VERSION
    # above are shared; GITHUB_APP_INSTALLATION_ID stays the MCP default.
    github_app_slug: str | None = Field(default=None, alias="GITHUB_APP_SLUG")
    # PEM private key, when the App key is not held in KMS. Secret.
    github_app_private_key: str | None = Field(default=None, alias="GITHUB_APP_PRIVATE_KEY")
    # Verifies X-Hub-Signature-256 on every GitHub event. Secret. Unset: the
    # event endpoint refuses everything.
    github_app_webhook_secret: str | None = Field(default=None, alias="GITHUB_APP_WEBHOOK_SECRET")
    # Optional OAuth credentials of the App: with them, the setup callback also
    # checks that the installing user can see the installation.
    github_app_client_id: str | None = Field(default=None, alias="GITHUB_APP_CLIENT_ID")
    github_app_client_secret: str | None = Field(default=None, alias="GITHUB_APP_CLIENT_SECRET")
    # Where the App's install page lives (GitHub Enterprise: https://ghe.example.com).
    github_web_url: str = Field(default="https://github.com", alias="GITHUB_WEB_URL")
    # KMS key for GitHub secrets typed into the UI; falls back to
    # INTEGRATION_SECRET_KMS_KEY, then DATASOURCE_SECRET_KMS_KEY.
    github_secret_kms_key: str | None = Field(default=None, alias="GITHUB_SECRET_KMS_KEY")
    # A redelivered X-GitHub-Delivery within this window is acknowledged, not processed again.
    github_delivery_dedup_seconds: int = Field(default=259200, alias="GITHUB_DELIVERY_DEDUP_SECONDS")
    # Default window in which one routing rule starts at most one workflow run
    # per repository, pull request (or branch) and commit. 0 disables it.
    github_dedup_window_seconds: int = Field(default=3600, alias="GITHUB_DEDUP_WINDOW_SECONDS")
    github_timeout_seconds: float = Field(default=15.0, alias="GITHUB_TIMEOUT_SECONDS")

    # --- Trigger reconciler (app.application.trigger_reconciler) ---
    # Self-healing of event-triggered workflows: GitHub routing rules and
    # sentry_trigger steps with `reconcile: true` are re-evaluated on a
    # schedule, so a failed run is retried without a new event. Off: no pass.
    reconcile_enabled: bool = Field(default=True, alias="RECONCILE_ENABLED")
    # How often open pull requests are checked against `reconcile` rules.
    github_reconcile_interval_seconds: int = Field(default=900, alias="GITHUB_RECONCILE_INTERVAL_SECONDS")
    # How often unresolved Sentry issues are checked against `reconcile` triggers.
    sentry_reconcile_interval_seconds: int = Field(default=1800, alias="SENTRY_RECONCILE_INTERVAL_SECONDS")
    # Runs the reconciler starts for one pull request / issue (per workflow)
    # that may fail before it gives up and asks for a human.
    reconcile_max_attempts: int = Field(default=3, alias="RECONCILE_MAX_ATTEMPTS")
    # Reconciler-started runs of one workflow that may be active at a time.
    reconcile_concurrency: int = Field(default=1, alias="RECONCILE_CONCURRENCY")
    # Unresolved Sentry issues read per pass (one page, max 100).
    sentry_reconcile_max_issues: int = Field(default=100, alias="SENTRY_RECONCILE_MAX_ISSUES")

    # --- Helm agent runtime hardening (app.runtime.k8s) ---
    # Charts (fnmatch globs over the chart reference) an agent definition may
    # deploy. Empty: no helm chart may be deployed at all. Only ADMIN may set
    # helm_chart / helm_values on an agent definition.
    agent_helm_chart_allowlist: list[str] = Field(
        default_factory=list, alias="AGENT_HELM_CHART_ALLOWLIST"
    )
    # OCI registries (fnmatch over "<host>/<path>") the backend may log in to
    # with its own Workload Identity token. Empty: never.
    agent_helm_registry_login_allowlist: list[str] = Field(
        default_factory=list, alias="AGENT_HELM_REGISTRY_LOGIN_ALLOWLIST"
    )

    # --- OAuth ---
    oauth_enabled: bool = Field(default=False, alias="OAUTH_ENABLED")
    oauth_jwks_url: str | None = Field(default=None, alias="OAUTH_JWKS_URL")
    oauth_issuer: str | None = Field(default=None, alias="OAUTH_ISSUER")
    oauth_audience: str | None = Field(default=None, alias="OAUTH_AUDIENCE")
    # The identity provider's userinfo endpoint. Unset: derived from
    # OAUTH_ISSUER the Zitadel way (<issuer>/oidc/v1/userinfo). Used for opaque
    # tokens, and for every token with OAUTH_USERINFO_CLAIMS.
    oauth_userinfo_url: str | None = Field(default=None, alias="OAUTH_USERINFO_URL")
    # Add the userinfo response's claims to a validated JWT's (never replacing
    # one the token carries), for providers whose access tokens hold no
    # groups or email (Pocket ID). Cached per token for five minutes; a failed
    # call leaves the token's own claims.
    oauth_userinfo_claims: bool = Field(default=False, alias="OAUTH_USERINFO_CLAIMS")
    oauth_algorithms: list[str] = Field(default=["RS256"], alias="OAUTH_ALGORITHMS")

    # --- Role-based authorization (see app.infrastructure.auth.authorization) ---
    # Off by default so an upgrade cannot lock out an existing deployment; the
    # policy logs a warning at startup while it is off.
    auth_enforce_permissions: bool = Field(default=False, alias="AUTH_ENFORCE_PERMISSIONS")
    # Identity-provider project id, used to read the standard
    # urn:zitadel:iam:org:project:<id>:roles claim that machine-user tokens carry.
    auth_project_id: str | None = Field(default=None, alias="AUTH_PROJECT_ID")
    # Role names, supplied per deployment. Empty lists are meaningful: with
    # enforcement on, an empty AUTH_ACCESS_ROLES rejects everything (fail closed)
    # and an empty AUTH_ADMIN_ROLES means nobody can create unsandboxed steps.
    # AUTH_ACCESS_ROLES is an allow-list: it is what keeps an identity provider
    # shared with customers from granting them access to this API.
    auth_access_roles: list[str] = Field(default_factory=list, alias="AUTH_ACCESS_ROLES")
    auth_read_roles: list[str] = Field(default_factory=list, alias="AUTH_READ_ROLES")
    auth_write_roles: list[str] = Field(default_factory=list, alias="AUTH_WRITE_ROLES")
    auth_delete_roles: list[str] = Field(default_factory=list, alias="AUTH_DELETE_ROLES")
    auth_admin_roles: list[str] = Field(default_factory=list, alias="AUTH_ADMIN_ROLES")
    # System-wide visibility and team management (see app.application.teams).
    # Empty falls back to AUTH_ADMIN_ROLES, so a single admin role is enough
    # for a small deployment; set it where ADMIN is a broad operations role.
    auth_super_admin_roles: list[str] = Field(
        default_factory=list, alias="AUTH_SUPER_ADMIN_ROLES"
    )
    # Holding any of these denies everything, even alongside an allowed role.
    # Defaults to AFP's customer roles (ORG_USER_MANAGER is what AFP gives a
    # customer admin in their own org); staff never hold them. [] disables it.
    auth_deny_roles: list[str] = Field(
        default_factory=lambda: [
            "CLIENT", "CLIENT_ADMIN", "CLIENT_PROJECT_MANAGER", "CLIENT_VIEWER", "ORG_USER_MANAGER",
        ],
        alias="AUTH_DENY_ROLES",
    )
    # Login script (see app.infrastructure.auth.login_script): JavaScript run
    # once per new token to derive the caller's roles, profile and team. Give
    # the source inline or as a file path, not both (startup fails if both are
    # set). Unset: roles come from the token as they always have.
    auth_login_script: str | None = Field(default=None, alias="AUTH_LOGIN_SCRIPT")
    auth_login_script_path: str | None = Field(default=None, alias="AUTH_LOGIN_SCRIPT_PATH")
    # Wall-clock budget for one run of the script, in milliseconds.
    auth_login_script_timeout_ms: int = Field(
        default=1000, ge=1, le=60_000, alias="AUTH_LOGIN_SCRIPT_TIMEOUT_MS"
    )

    # --- Outbound service identity (OAuth2 JWT bearer grant, RFC 7523) ---
    # When enabled, the backend mints its own access tokens from an OAuth2
    # authorization server using a signed client assertion, and attaches them
    # to outbound calls that opt in (`service_identity` auth).
    #
    # Two ways to configure them, and both may be used at once:
    #   SERVICE_AUTH_IDENTITIES — a JSON array of named identities, for
    #     deployments that call several protected services with different
    #     credentials. Mirrors LLM_INTEGRATIONS.
    #   SERVICE_AUTH_* (below) — a single unnamed identity, registered under
    #     DEFAULT_SERVICE_IDENTITY. Simpler for the common one-identity case.
    service_auth_identities_json: str | None = Field(default=None, alias="SERVICE_AUTH_IDENTITIES")
    # Name of the identity used when an auth block names none. Defaults to the
    # sole configured identity when there is exactly one.
    service_auth_default_identity: str | None = Field(default=None, alias="SERVICE_AUTH_DEFAULT_IDENTITY")
    service_auth_enabled: bool = Field(default=False, alias="SERVICE_AUTH_ENABLED")
    # OAuth2 token endpoint of the authorization server.
    service_auth_token_url: str | None = Field(default=None, alias="SERVICE_AUTH_TOKEN_URL")
    service_auth_client_id: str | None = Field(default=None, alias="SERVICE_AUTH_CLIENT_ID")
    # `kid` header of the signing key, as registered with the provider.
    service_auth_key_id: str | None = Field(default=None, alias="SERVICE_AUTH_KEY_ID")
    # PEM-encoded RSA private key; literal "\n" escapes are normalized.
    service_auth_private_key: str | None = Field(default=None, alias="SERVICE_AUTH_PRIVATE_KEY")
    # `aud` of the client assertion — usually the authorization server issuer.
    service_auth_audience: str | None = Field(default=None, alias="SERVICE_AUTH_AUDIENCE")
    # Space-separated scope string, forwarded verbatim (opaque to this code).
    service_auth_scopes: str = Field(default="openid", alias="SERVICE_AUTH_SCOPES")

    # --- LLM ---
    # Name of the integration to use when a step has no explicit `llm_provider`.
    # Must match one of the entries in `LLM_INTEGRATIONS`.
    llm_provider: str | None = Field(default=None, alias="LLM_PROVIDER")
    # JSON-encoded list of LLM integrations. Each entry: {name, base_url,
    # default_model, api_key_env?}. Delivered via helm `llmIntegrations` list.
    # All integrations are treated as OpenAI/LiteLLM-compatible endpoints.
    llm_integrations_json: str | None = Field(default=None, alias="LLM_INTEGRATIONS")

    # --- Workflow backend ---
    # "localfiles" — read/write YAML files from graph_definitions_path (default).
    # "mongodb"    — read/write the workflow_definitions MongoDB collection.
    workflow_backend_type: Literal["localfiles", "mongodb"] = Field(
        default="localfiles", alias="WORKFLOW_BACKEND"
    )

    # --- MongoDB ---
    mongodb_uri: str = Field(default="mongodb://localhost:27017", alias="MONGODB_URI")
    mongodb_database: str = Field(default="langgraph_backend", alias="MONGODB_DATABASE")

    # --- Slack ---
    slack_signing_secret: str = Field(default="", alias="SLACK_SIGNING_SECRET")
    slack_bot_token: str = Field(default="", alias="SLACK_BOT_TOKEN")
    slack_approvals_channel: str = Field(default="", alias="SLACK_APPROVALS_CHANNEL")

    # --- Data-source deletion approvals ---
    # A workflow that reaches a destructive data-source operation (DELETE, or
    # one flagged ``destructive``) opens an approval case and waits. Turning
    # this off restores the pre-feature behaviour: deletes run unattended.
    approvals_enabled: bool = Field(default=True, alias="APPROVALS_ENABLED")
    # Unbroken identical *human* decisions on one workflow+source+operation
    # after which the meta-LLM decides the next case itself.
    approval_auto_decide_threshold: int = Field(
        default=10, alias="APPROVAL_AUTO_DECIDE_THRESHOLD"
    )
    # How long an autonomous decision stays cancellable before it takes effect.
    # Zero disables the window (the decision applies immediately).
    approval_veto_window_seconds: int = Field(
        default=60, alias="APPROVAL_VETO_WINDOW_SECONDS"
    )
    # How long a surface that cannot suspend (an agent's MCP tool call) blocks
    # waiting for a person before the case expires unapproved.
    approval_wait_timeout_seconds: float = Field(
        default=3600.0, alias="APPROVAL_WAIT_TIMEOUT_SECONDS"
    )
    approval_poll_interval_seconds: float = Field(
        default=3.0, alias="APPROVAL_POLL_INTERVAL_SECONDS"
    )

    # --- OpenHands ---
    openhands_base_url: str = Field(default="http://openhands:3000", alias="OPENHANDS_BASE_URL")
    openhands_api_key: str | None = Field(default=None, alias="OPENHANDS_API_KEY")
    openhands_timeout_seconds: float = Field(default=30.0, alias="OPENHANDS_TIMEOUT_SECONDS")
    openhands_task_timeout_seconds: float = Field(default=1800.0, alias="OPENHANDS_TASK_TIMEOUT_SECONDS")
    openhands_poll_interval_seconds: float = Field(default=10.0, alias="OPENHANDS_POLL_INTERVAL_SECONDS")
    openhands_mock_mode: bool = Field(default=True, alias="OPENHANDS_MOCK_MODE")

    # --- MCP server registry ---
    # JSON array declaring every MCP server agents may be granted:
    #   [{"name": "github", "transport": "streamable_http",
    #     "url": "https://...", "api_key_env": "GITHUB_MCP_TOKEN"}]
    # Empty by default: an agent's mcp addon can only enable what is declared
    # here, and a server that is not declared grants nothing.  The in-process
    # `datasources` server is always present (see _builtin_mcp_integrations).
    mcp_integrations_json: str = Field(default="", alias="MCP_INTEGRATIONS")

    # --- Standalone LLM API keys (forwarded to Docker/K8s agent containers) ---
    anthropic_api_key: str | None = Field(default=None, alias="ANTHROPIC_API_KEY")
    openai_api_key: str | None = Field(default=None, alias="OPENAI_API_KEY")
    google_api_key: str | None = Field(default=None, alias="GOOGLE_API_KEY")
    groq_api_key: str | None = Field(default=None, alias="GROQ_API_KEY")
    mistral_api_key: str | None = Field(default=None, alias="MISTRAL_API_KEY")
    google_application_credentials_json: str | None = Field(default=None, alias="GOOGLE_APPLICATION_CREDENTIALS_JSON")

    # --- Agent tool registry ---
    # JSON object declaring the bash-level tools agents may be granted:
    #   {"<name>": {"command": "...", "env": {"ENV": {"from_config": "KEY"}}}}
    # Empty by default: an agent's tools addon can only enable what is declared
    # here, and a tool that is not declared grants nothing.
    agent_tools_json: str = Field(default="", alias="AGENT_TOOLS")

    # --- K8s agent runtime ---
    # Namespace where K8sRuntime deploys agent Helm releases.
    # Must match the namespace the backend pod runs in so its ServiceAccount has RBAC.
    agent_namespace: str = Field(default="langgraph", alias="AGENT_NAMESPACE")
    # Override the callback URL passed to K8s agents. Useful when the default
    # base_url is an OAuth-protected external URL and agents need to call back
    # via an internal cluster URL instead. Defaults to base_url when not set.
    agent_callback_url: str | None = Field(default=None, alias="AGENT_CALLBACK_URL")
    # Existing KSA that agent pods run as. Empty means the agent chart creates
    # its own ServiceAccount, which carries no Workload Identity annotation and
    # no RBAC — fine locally, wrong in a cluster where agents need an identity
    # of their own (and must not inherit the backend's). A `serviceAccount.*`
    # entry in an agent's helm_values overrides this.
    agent_service_account: str | None = Field(default=None, alias="AGENT_SERVICE_ACCOUNT")

    # --- Local agent runtime (pi-cloud-agent as a child process) ---
    # Directory of a pi-cloud-agent checkout (https://github.com/comtihon/pi-cloud-agent).
    # Empty means the `local` runtime is unavailable and a step must use
    # `docker` / `k8s` instead — there is no in-process agent to fall back to.
    local_agent_dir: str = Field(default="", alias="LOCAL_AGENT_DIR")
    # Command that starts the agent's HTTP server, run with LOCAL_AGENT_DIR as cwd.
    local_agent_command: str = Field(default="node src/server.js", alias="LOCAL_AGENT_COMMAND")

    # --- Runners (acp-web-proxy dialling in from users' machines) ---
    # Enrollment endpoints are public (a machine has no credential yet); a
    # signed-in user approves each machine by typing the number it shows.
    acp_runners_enabled: bool = Field(default=True, alias="ACP_RUNNERS_ENABLED")
    acp_runner_enrollment_ttl_s: int = Field(default=600, alias="ACP_RUNNER_ENROLLMENT_TTL_S")
    # Roles allowed to approve machines, on top of WRITE. Empty: anyone with
    # WRITE. Super admins always may.
    acp_runner_enroll_roles: list[str] = Field(default_factory=list, alias="ACP_RUNNER_ENROLL_ROLES")
    # How long a step waits for an offline runner before failing (an agent may
    # override it with agent_input.runner_wait_s).
    acp_runner_wait_s: int = Field(default=600, alias="ACP_RUNNER_WAIT_S")
    # GitHub repository of acp-web-proxy, to look up the commit of a release
    # tag when an operator sets a runner version without one. Runners install
    # from the source in their own config, never from this.
    acp_proxy_repo: str = Field(default="comtihon/acp-web-proxy", alias="ACP_PROXY_REPO")
    # Release watcher (app.application.proxy_releases): carrier looks for a new
    # acp-web-proxy release on GitHub every PROXY_RELEASE_CHECK_INTERVAL_S and
    # makes it the default of runners with auto-update on. Off: nothing is
    # checked and the default only moves when an operator sets it.
    proxy_auto_update_enabled: bool = Field(default=True, alias="PROXY_AUTO_UPDATE_ENABLED")
    proxy_release_check_interval_s: int = Field(default=3600, ge=60, alias="PROXY_RELEASE_CHECK_INTERVAL_S")
    # --- Definition repositories (docs/definition-repos.md) ---
    # Git repositories super admins connect to sync agents, workflows, pools
    # and runners from. Off: the routes answer 404 and nothing is synced.
    definition_repos_enabled: bool = Field(default=True, alias="DEFINITION_REPOS_ENABLED")
    # Hosts a repository URL may resolve to a private address for (a company
    # git server); loopback, link-local and metadata stay blocked for others.
    definition_repo_private_hosts: list[str] = Field(default_factory=list, alias="DEFINITION_REPO_PRIVATE_HOSTS")
    # Timeout of one git command (fetch, push).
    definition_repo_git_timeout_s: int = Field(default=120, ge=10, le=900, alias="DEFINITION_REPO_GIT_TIMEOUT_S")
    # KMS key for typed-in repository credentials; falls back to
    # INTEGRATION_SECRET_KMS_KEY, then DATASOURCE_SECRET_KMS_KEY.
    definition_repo_secret_kms_key: str | None = Field(default=None, alias="DEFINITION_REPO_SECRET_KMS_KEY")
    # Author email of write-back commits (the author name is the user's).
    definition_repo_commit_email: str = Field(default="carrier@users.noreply.carrier", alias="DEFINITION_REPO_COMMIT_EMAIL")
    # A release is taken only once it is this old, so a bad one can be pulled first.
    proxy_release_soak_s: int = Field(default=3600, ge=0, alias="PROXY_RELEASE_SOAK_S")
    # Take only releases published by the release workflow's bot (not by hand).
    proxy_release_require_bot: bool = Field(default=True, alias="PROXY_RELEASE_REQUIRE_BOT")
    proxy_release_bot_logins: list[str] = Field(default_factory=lambda: ["github-actions[bot]"], alias="PROXY_RELEASE_BOT_LOGINS")
    # Runtime pools: how long a run's member may be offline before the run
    # moves to the next member (an agent may override it with
    # agent_input.pool_grace_s).
    acp_pool_grace_s: int = Field(default=120, alias="ACP_POOL_GRACE_S")
    # Runtime pools: how long a pool step waits while no member is online
    # (at the start, or after the run's last online member went away) before
    # failing. 0 = until one comes online. An agent may override it with
    # agent_input.pool_wait_s.
    acp_pool_wait_s: int = Field(default=0, alias="ACP_POOL_WAIT_S")
    # Validity of the signed URLs a runner syncs an s3-addon workspace with
    # (capped at 7 days); they are signed afresh on every launch.
    acp_runner_workspace_url_ttl_s: int = Field(default=86400, alias="ACP_RUNNER_WORKSPACE_URL_TTL_S")
    # carrier-bridge URL, for the approval link a runner prints.
    ui_base_url: str | None = Field(default=None, alias="UI_BASE_URL")

    # --- Usage limits of subscription agents (ACP) ---
    # Longest a step stays parked waiting for an agent's quota to reset
    # (agent_input.quota_max_wait_s overrides it per agent).
    acp_quota_max_wait_s: int = Field(default=86400, alias="ACP_QUOTA_MAX_WAIT_S")
    # Retry interval when the agent did not say when its limit resets.
    acp_quota_retry_s: int = Field(default=1800, alias="ACP_QUOTA_RETRY_S")

    # --- Usage limits of any runtime (app.infrastructure.orchestration.usage_limits) ---
    # An agent step or dynamic job that fails on its runtime's usage limit waits
    # for the reset and runs again instead of failing (no retry is used up).
    # Time zone of a reset time given without one ("try again at 4:42 PM"),
    # when the runner does not report its own.
    usage_limit_default_tz: str = Field(default="UTC", alias="USAGE_LIMIT_DEFAULT_TZ")
    # Added to the reset time before the step runs again.
    usage_limit_resume_margin_seconds: int = Field(default=120, alias="USAGE_LIMIT_RESUME_MARGIN_SECONDS")
    # First wait when the reset time is unknown; doubles per consecutive wait.
    usage_limit_backoff_seconds: int = Field(default=900, alias="USAGE_LIMIT_BACKOFF_SECONDS")
    # Longest single backoff wait.
    usage_limit_backoff_max_seconds: int = Field(default=14400, alias="USAGE_LIMIT_BACKOFF_MAX_SECONDS")
    # A wait ending later than this after the limit was first hit is not
    # taken: the step fails as before, saying why.
    usage_limit_max_wait_seconds: int = Field(default=93600, alias="USAGE_LIMIT_MAX_WAIT_SECONDS")

    # --- Agent runtime concurrency (AgentDefinition.max_concurrency, Runner.agent_concurrency) ---
    # A slot (or queue place) not heartbeated for this long is freed: a crashed
    # replica cannot hold a runtime forever.
    agent_concurrency_ttl_s: int = Field(default=120, alias="AGENT_CONCURRENCY_TTL_S")
    # How often a queued step checks whether it may start.
    agent_concurrency_poll_s: float = Field(default=2.0, alias="AGENT_CONCURRENCY_POLL_S")

    # --- Python script sandbox (workflow `python` steps with sandbox: true) ---
    # Image used by the docker / k8s sandbox runtimes.  Must contain a Python
    # interpreter on PATH; no backend dependencies are needed inside it.
    script_sandbox_image: str = Field(default="python:3.12-slim", alias="SCRIPT_SANDBOX_IMAGE")
    # Wall-clock limit for a sandboxed script, in seconds.
    script_sandbox_timeout: float = Field(default=60.0, alias="SCRIPT_SANDBOX_TIMEOUT")
    # Memory cap for a sandboxed script, in MiB.
    script_sandbox_memory_mb: int = Field(default=512, alias="SCRIPT_SANDBOX_MEMORY_MB")

    # --- Data source result streams (infrastructure/datasources/datastream.py) ---
    # Every data source result is written here and passed on as a reference.
    # Local disk is not durable across a pod restart, so keep this on a path
    # the node can spare and expect a run that outlives a restart to have to
    # re-fetch.
    # Which store implementation holds them. "local" is the pod's own
    # filesystem and stays the default, so an unconfigured deployment behaves
    # exactly as it did before object storage existed. "gcs" is the same ABC
    # over a bucket: durable across a restart, and the only sensible choice
    # where a `data` step offers a download hours after the run.
    stream_backend: str = Field(default="local", alias="STREAM_BACKEND")
    stream_gcs_bucket: str = Field(default="", alias="STREAM_GCS_BUCKET")
    # Optional key prefix inside the bucket, so one bucket can be shared with
    # other things. Empty means objects sit at the root.
    stream_gcs_prefix: str = Field(default="", alias="STREAM_GCS_PREFIX")
    # GCP project the bucket is billed to. Passed to the storage client
    # explicitly, because a bare ``storage.Client()`` cannot work it out under
    # Workload Identity: the credential the metadata server hands back carries
    # no project, so the client raises "Project was not passed and could not be
    # determined from the environment" -- on first use, which meant the first
    # data source call of the deployment rather than at startup.
    #
    # Empty falls back to GOOGLE_CLOUD_PROJECT (what google-cloud-storage reads
    # on its own) and then to the project of the ambient credential, so a
    # deployment that already sets the standard variable needs nothing here.
    stream_gcs_project: str = Field(default="", alias="STREAM_GCS_PROJECT")
    # Deadline for the startup readiness check on the stream store. Past it the
    # check is abandoned with a warning and the pod boots anyway: the check
    # runs before uvicorn binds its port, so making it unbounded turns a slow
    # bucket into a liveness-probe boot loop. A definitive failure -- no such
    # bucket, no access -- still refuses to start, because that is a
    # configuration error rather than a slow network.
    stream_ready_timeout_seconds: float = Field(
        default=10.0, alias="STREAM_READY_TIMEOUT_SECONDS"
    )
    stream_dir: str = Field(default="/tmp/carrier-streams", alias="STREAM_DIR")
    # Age at which an unreferenced stream file is swept, in seconds. A run that
    # outlives this and then reads its ref gets a clear "stream is gone" error
    # rather than a silently short result. Default 6 hours.
    stream_ttl_seconds: float = Field(default=21600.0, alias="STREAM_TTL_SECONDS")
    # How long a stream a `data` step named stays downloadable. Pinned streams
    # are held to this instead of the 6-hour sweep above: a person comes back
    # for a file the next morning, and having the sweep delete exactly the data
    # they were told they could download would be worse than keeping it a
    # while. Default 7 days.
    data_artifact_ttl_seconds: float = Field(
        default=7 * 24 * 3600.0, alias="DATA_ARTIFACT_TTL_SECONDS"
    )
    # Ceiling for `result_mode: ram` -- a step explicitly asking for a result
    # to be loaded whole. Well under the 16 MB BSON limit, because whatever is
    # loaded there also has to fit in the checkpoint.
    stream_read_all_max_bytes: int = Field(
        default=8 * 1024 * 1024, alias="STREAM_READ_ALL_MAX_BYTES"
    )
    # How much of a stream one `llm` map_reduce call receives. Both caps apply;
    # whichever binds first wins.
    stream_chunk_items: int = Field(default=5000, alias="STREAM_CHUNK_ITEMS")
    stream_chunk_bytes: int = Field(default=512 * 1024, alias="STREAM_CHUNK_BYTES")
    # Hard stop on how many chunks one map_reduce step will run: past some
    # number that is a runaway LLM bill, not a workflow.
    stream_max_chunks: int = Field(default=200, alias="STREAM_MAX_CHUNKS")

    # --- Step outputs in object storage (orchestration/step_outputs.py) ---
    # Every step's output is written to the stream store as
    # runs/<run_id>/<step_id>[-<n>].md and workflow state / the run document /
    # the checkpoint keep a small reference instead of the value. Off = the
    # pre-offload behaviour (values inline in state).
    step_output_offload: bool = Field(default=True, alias="STEP_OUTPUT_OFFLOAD")
    # Values whose JSON encoding is at most this many bytes also stay inline
    # (they are no bigger than their reference); everything larger is a ref.
    step_output_inline_max_bytes: int = Field(
        default=256, alias="STEP_OUTPUT_INLINE_MAX_BYTES"
    )
    # Ceiling on what one step may have resolved into memory before it runs.
    step_input_hydrate_max_bytes: int = Field(
        default=32 * 1024 * 1024, alias="STEP_INPUT_HYDRATE_MAX_BYTES"
    )
    # Bytes of stored outputs a run API response resolves inline for display;
    # the rest stay references carrying a download_url.
    step_output_display_max_bytes: int = Field(
        default=2 * 1024 * 1024, alias="STEP_OUTPUT_DISPLAY_MAX_BYTES"
    )

    # --- Run-state divergence probe (see stream_graph_to_pause) ---
    # Diagnostic for the dual-state cleanup: after every streamed chunk,
    # compare the hand-merged `current_state` the runner maintains against the
    # LangGraph checkpoint's own reducer-applied values, and log any key that
    # differs. Read-only — it never changes what is persisted. Costs one extra
    # checkpoint read per node, so it is meant to be switched off again once
    # the divergences it finds have been fixed.
    state_divergence_probe: bool = Field(default=False, alias="STATE_DIVERGENCE_PROBE")

    # --- Docker registry auth (used by DockerRuntime to pull private images) ---
    # Set DOCKER_REGISTRY_USERNAME + DOCKER_REGISTRY_PASSWORD to enable auth.
    # GAR:    username=oauth2accesstoken  password=$(gcloud auth print-access-token)
    # ECR:    username=AWS               password=$(aws ecr get-login-password)
    # Other:  plain username / password or personal access token
    docker_registry_username: str | None = Field(default=None, alias="DOCKER_REGISTRY_USERNAME")
    docker_registry_password: str | None = Field(default=None, alias="DOCKER_REGISTRY_PASSWORD")

    # --- Data sources MCP (served in-process at /mcp/datasources) ---
    # Connected lazily in the background, never during startup: the mounted
    # endpoint only answers once the HTTP server is accepting requests.
    mcp_datasources_enabled: bool = Field(default=True, alias="MCP_DATASOURCES_ENABLED")
    mcp_datasources_url: str | None = Field(default=None, alias="MCP_DATASOURCES_URL")
    mcp_datasources_api_key: str | None = Field(default=None, alias="MCP_DATASOURCES_API_KEY")
    # The static key above is unscoped (every data source tool). Its only
    # intended caller is this backend's own loopback MCP client, so by default
    # it is accepted from loopback only; agents present scoped grants, and an
    # off-pod caller holding the key gets 401 (Dec 2026 incident: the key was
    # used from outside through the ingress). Set false only for a deployment
    # whose MCP_DATASOURCES_URL points the backend at itself by another address.
    mcp_datasources_api_key_loopback_only: bool = Field(
        default=True, alias="MCP_DATASOURCES_API_KEY_LOOPBACK_ONLY"
    )
    # Signs the per-run capability grants an agent presents to /mcp/datasources
    # (see app.infrastructure.auth.datasource_grant).  A grant names the exact
    # source/operation pairs one agent may call; it is NOT a shared credential,
    # so it must not be the same secret an operator might hand out — hence its
    # own key, falling back to MCP_DATASOURCES_API_KEY so a deployment that
    # already has one keeps working without a new secret.  Neither set means no
    # grant can be minted or verified at all, and datasource addons grant
    # nothing (fail closed).
    datasource_grant_signing_key: str | None = Field(
        default=None, alias="DATASOURCE_GRANT_SIGNING_KEY"
    )
    # Lifetime of a minted grant.  Grants are stateless and therefore cannot be
    # revoked before they expire — terminating a run does not instantly kill its
    # grant — so this is the revocation window, not just a hygiene setting.
    datasource_grant_ttl_seconds: int = Field(
        default=86400, alias="DATASOURCE_GRANT_TTL_SECONDS"
    )
    # Host header values the /mcp/datasources DNS-rebinding guard accepts, on
    # top of loopback. Unset derives them from the agent-facing URL; set this
    # only when an agent reaches the backend under a name the backend does not
    # know it has. See Settings.datasources_mcp_allowed_hosts.
    mcp_datasources_allowed_hosts: list[str] | None = Field(
        default=None, alias="MCP_DATASOURCES_ALLOWED_HOSTS"
    )

    # --- Shared company memory: gbrain (proxied in-process at /mcp/brain) ---
    # gbrain's MCP streamable-http endpoint. Unset / blank: off unless a super
    # admin configures gbrain in the UI (a UI override always wins; see
    # app.infrastructure.brain.integration). Off means /mcp/brain answers 404,
    # no agent is offered the tools, /health/brain says "not_configured".
    gbrain_url: str | None = Field(default=None, alias="GBRAIN_URL")
    # Bearer for GBRAIN_URL. Never forwarded to agents (see _SYSTEM_ONLY_ALIASES).
    gbrain_api_key: str | None = Field(default=None, alias="GBRAIN_API_KEY")
    # Prepended to every upstream tool name. "" for gbrain itself; "gbrain_"
    # when GBRAIN_URL points at the Airteam MCP gateway, which prefixes them.
    gbrain_tool_prefix: str = Field(default="", alias="GBRAIN_TOOL_PREFIX")
    # Slug namespace every agent write lands under (`<namespace>/...`).
    gbrain_write_namespace: str = Field(default="carrier", alias="GBRAIN_WRITE_NAMESPACE")
    gbrain_timeout_seconds: float = Field(default=15.0, alias="GBRAIN_TIMEOUT_SECONDS")
    # Per-call timeout of the gbrain workflow steps (gbrain_maintenance,
    # gbrain_call, gbrain_next_item): gbrain works on one maintenance slice for
    # up to ~60 s (55 s slice + grace), far past GBRAIN_TIMEOUT_SECONDS.
    gbrain_maintenance_timeout_seconds: float = Field(default=90.0, alias="GBRAIN_MAINTENANCE_TIMEOUT_SECONDS")
    # Team brains configured by the deployment: a JSON object keyed by team id
    # or exact team name, each {"url", "api_key", "tool_prefix",
    # "write_namespace", "timeout_seconds"} like the GBRAIN_* settings above
    # (url required). A workflow of such a team reaches that brain instead of
    # the one above; a team's UI override wins over its entry here. Holds
    # secrets: never forwarded to agents (see _SYSTEM_ONLY_ALIASES).
    gbrain_teams: Annotated[dict[str, Any], NoDecode] = Field(default_factory=dict, alias="GBRAIN_TEAMS")
    # Operator allowlist of extra slug prefixes a workflow may let its agents
    # write under (besides the namespace above), via the workflow's
    # ``brain_write_prefixes``. Comma-separated, e.g. "kb/initiatives/".
    # Empty (default) turns the feature off. Each entry is normalized to
    # ``a/b/`` form; entries with traversal, backslashes or fewer than two
    # segments (too broad, e.g. "kb/") are dropped with a warning.
    gbrain_write_prefixes_allowed: Annotated[list[str], NoDecode] = Field(
        default_factory=list, alias="GBRAIN_WRITE_PREFIXES_ALLOWED"
    )
    # Signs the per-run brain grants (app.infrastructure.auth.brain_grant).
    # Falls back to the data source grant key, so a deployment that has one
    # needs no new secret.
    brain_grant_signing_key: str | None = Field(default=None, alias="BRAIN_GRANT_SIGNING_KEY")
    brain_grant_ttl_seconds: int = Field(default=86400, alias="BRAIN_GRANT_TTL_SECONDS")
    # carrier as gbrain's executor (docs/gbrain.md "Executor mode").
    # OAuth client_credentials for the brain above, instead of GBRAIN_API_KEY:
    # active when GBRAIN_TOKEN_URL and GBRAIN_CLIENT_ID are set. The client is
    # created in gbrain with grant profile "executor". Tokens are cached until
    # shortly before they expire.
    gbrain_token_url: str | None = Field(default=None, alias="GBRAIN_TOKEN_URL")
    gbrain_client_id: str | None = Field(default=None, alias="GBRAIN_CLIENT_ID")
    # Never forwarded to agents (see _SYSTEM_ONLY_ALIASES).
    gbrain_client_secret: str | None = Field(default=None, alias="GBRAIN_CLIENT_SECRET")
    # Space-separated scopes asked for; "" lets the token endpoint decide.
    gbrain_token_scope: str = Field(default="", alias="GBRAIN_TOKEN_SCOPE")
    # "client_secret_basic" (HTTP Basic) or "client_secret_post".
    gbrain_token_auth_method: str = Field(default="client_secret_basic", alias="GBRAIN_TOKEN_AUTH_METHOD")
    # Shared secret of gbrain's wake push (POST /api/v1/integrations/gbrain/wake,
    # HMAC-SHA256 over "ts.nonce.body"). Unset: wake pushes are refused and
    # gbrain_events triggers only poll.
    gbrain_wake_secret: str | None = Field(default=None, alias="GBRAIN_WAKE_SECRET")
    # Operations a `gbrain_call` step may call. Comma-separated; empty = the
    # default list (app.infrastructure.brain.executor.DEFAULT_CALL_OPERATIONS:
    # the executor contract's operations plus read-only ones).
    gbrain_call_operations: Annotated[list[str], NoDecode] = Field(
        default_factory=list, alias="GBRAIN_CALL_OPERATIONS"
    )
    # Integration workflow packs (docs/integration-packs.md): one folder per
    # integration with its default workflows. The image ships them outside
    # GRAPH_DEFINITIONS_PATH, which a ConfigMap may replace.
    integration_packs_path: str = Field(default="graphs/integrations", alias="INTEGRATION_PACKS_PATH")

    # --- Sentry integration (app.infrastructure.sentry) ---
    # Configured either here (env / Helm / Secret Manager through SECRET_REFS)
    # or in the UI (stored in Mongo with KMS-encrypted secrets). Env wins:
    # with SENTRY_AUTH_TOKEN set the UI shows the settings read-only.
    # Base URL of the Sentry instance: https://sentry.io, https://de.sentry.io
    # (EU region) or a self-hosted host.
    sentry_url: str = Field(default="https://sentry.io", alias="SENTRY_URL")
    sentry_org: str | None = Field(default=None, alias="SENTRY_ORG")
    # Internal integration token (scopes: event:read, event:write,
    # project:read, org:read). Never forwarded to agents.
    sentry_auth_token: str | None = Field(default=None, alias="SENTRY_AUTH_TOKEN")
    # The internal integration's client secret: signs Sentry-Hook-Signature.
    sentry_client_secret: str | None = Field(default=None, alias="SENTRY_CLIENT_SECRET")
    # KMS key that encrypts credentials typed into the UI; falls back to
    # DATASOURCE_SECRET_KMS_KEY. Without either the UI cannot store a typed
    # secret (only a Secret Manager reference).
    sentry_secret_kms_key: str | None = Field(default=None, alias="SENTRY_SECRET_KMS_KEY")
    # Shared KMS key for secrets typed into the UI of any integration
    # (Sentry, gbrain); per-integration keys win, DATASOURCE_SECRET_KMS_KEY is
    # the last fallback.
    integration_secret_kms_key: str | None = Field(default=None, alias="INTEGRATION_SECRET_KMS_KEY")
    # Default deduplication window of `sentry_trigger` steps: one run per
    # Sentry issue and workflow within this many seconds. 0 disables it.
    sentry_dedup_window_seconds: int = Field(default=86400, alias="SENTRY_DEDUP_WINDOW_SECONDS")
    sentry_timeout_seconds: float = Field(default=15.0, alias="SENTRY_TIMEOUT_SECONDS")

    # --- Error reporting to Sentry (app.infrastructure.error_reporting) ---
    # carrier's *own* exceptions and ERROR logs, sent with the Sentry SDK.
    # Unrelated to the Sentry integration above (which reads issues with an
    # auth token): a DSN can only send events. Empty DSN (the default) = off.
    # Events go out without PII, request bodies or local variables, and with
    # every known secret masked (see app.infrastructure.error_reporting).
    sentry_dsn: str | None = Field(default=None, alias="SENTRY_DSN")
    sentry_environment: str = Field(default="production", alias="SENTRY_ENVIRONMENT")
    # Empty = carrier's own version (the installed package's version).
    sentry_release: str | None = Field(default=None, alias="SENTRY_RELEASE")
    # Fraction of requests sent as performance traces; 0 = errors only.
    sentry_traces_sample_rate: float = Field(
        default=0.0, ge=0.0, le=1.0, alias="SENTRY_TRACES_SAMPLE_RATE"
    )

    # --- Agent callback grants (app.infrastructure.auth.callback_grant) ---
    # Signs the per-step grants HTTP-protocol agents present on
    # /runs/{run_id}/agent/{output,question,input,progress}. Falls back to the
    # data source grant key, so a deployment that has one needs no new secret.
    callback_grant_signing_key: str | None = Field(default=None, alias="CALLBACK_GRANT_SIGNING_KEY")
    callback_grant_ttl_seconds: int = Field(default=86400, alias="CALLBACK_GRANT_TTL_SECONDS")
    # Off (rollout): a callback without a grant is still accepted (and logged as
    # ``auth: run_id-only``) unless a grant was already seen for that run step.
    # On: every callback must carry a valid grant. A grant that is presented is
    # always checked, whatever this says. AGENT_IDENTITY_REQUIRED implies it.
    agent_callback_grant_required: bool = Field(default=False, alias="AGENT_CALLBACK_GRANT_REQUIRED")

    # --- Management MCP (served in-process at /mcp/management) ---
    # Exposes the platform's own CRUD + run control tools to external MCP
    # clients. Token-gated and fail-closed (see app.api.app._ManagementAuthWrapper).
    management_mcp_enabled: bool = Field(default=True, alias="MANAGEMENT_MCP_ENABLED")
    management_mcp_api_key: str | None = Field(default=None, alias="MANAGEMENT_MCP_API_KEY")
    # Host header values FastMCP's DNS-rebinding guard accepts for this endpoint.
    # Unset means the loopback defaults only (see
    # app.api.mcp.management_server.DEFAULT_ALLOWED_HOSTS), so a deployment that
    # is reached under a real hostname must list it here, e.g.
    # MANAGEMENT_MCP_ALLOWED_HOSTS='["carrier.example.com"]'.
    management_mcp_allowed_hosts: list[str] | None = Field(
        default=None, alias="MANAGEMENT_MCP_ALLOWED_HOSTS"
    )

    # --- Agent polling ---
    agent_poll_interval_seconds: int = Field(default=10, alias="AGENT_POLL_INTERVAL_SECONDS")
    agent_max_loops: int = Field(default=3, alias="AGENT_MAX_LOOPS")

    # --- Google Workspace (Sheets / Drive / Docs) ---
    # Service account the backend impersonates for `google` data source auth.
    # Not a secret: it is an email the backend holds
    # roles/iam.serviceAccountTokenCreator on, and the only principal a
    # `google` auth block is allowed to name. Documents are shared with this
    # address, so it is also what the UI tells the user to grant access to.
    # Unset means the feature is off — better than defaulting to some
    # account's authority nobody asked for.
    google_impersonate_sa: str | None = Field(default=None, alias="GOOGLE_IMPERSONATE_SA")
    # OAuth2 scopes to mint that token with. The metadata server's own token is
    # cloud-platform-scoped and Sheets/Drive reject it, so the scopes have to be
    # stated; an auth block may narrow them further but not widen them.
    # drive.metadata.readonly is what makes the access check work: drive.file
    # covers only documents this backend created, so a *shared* spreadsheet
    # answers 404 under it and the resolve endpoint used to report a document
    # as unshared while the Sheets API read it happily. Keep it in any narrowed
    # set, or resolve_google_file goes back to lying.
    google_impersonate_scopes: list[str] = Field(
        default=[
            "https://www.googleapis.com/auth/spreadsheets",
            "https://www.googleapis.com/auth/drive.file",
            "https://www.googleapis.com/auth/drive.metadata.readonly",
        ],
        alias="GOOGLE_IMPERSONATE_SCOPES",
    )

    # --- Sheet bindings, tier 2 (LLM-generated pure transforms) ---
    # Reads are on by default: a generated read computes a value and hands it
    # back, and the worst a bad one does is return a wrong number to the step
    # that asked.
    sheets_compute_enabled: bool = Field(default=True, alias="SHEETS_COMPUTE_ENABLED")
    # Writes are OFF by default, and this is not timidity. A generated read is
    # wrong in the response; a generated write is wrong *in somebody's
    # spreadsheet*, and a golden fixture over five sample rows is not evidence
    # over five hundred real ones. Turning this on is a deployment-level
    # decision, taken once the operators have looked at what tier 2 actually
    # generates for their sheets.
    sheets_compute_writes_enabled: bool = Field(
        default=False, alias="SHEETS_COMPUTE_WRITES_ENABLED"
    )
    # Human approvals a tier-2 write binding must accumulate before the
    # meta-LLM's autonomy streak is allowed to answer for it. Independent of
    # `approval_auto_decide_threshold` on purpose: that streak is about an
    # operation a person wrote and has watched work, this one is about code a
    # model wrote and nobody has watched at scale yet.
    sheets_compute_write_probation_runs: int = Field(
        default=5, alias="SHEETS_COMPUTE_WRITE_PROBATION_RUNS"
    )
    # Model the compile step calls, pinned. Recorded into every binding it
    # generates (`resolution.model_id`) and part of the cache key, so changing
    # it invalidates generated code rather than silently mixing two models'
    # output across one datasource.
    sheets_compute_model: str | None = Field(default=None, alias="SHEETS_COMPUTE_MODEL")
    # Attempts the compile loop makes, feeding each gate's exact rejection back
    # to the model. Three, then it stops and says so: a fourth attempt on the
    # same instruction has, in practice, nothing new to go on.
    sheets_compute_max_attempts: int = Field(
        default=3, alias="SHEETS_COMPUTE_MAX_ATTEMPTS"
    )
    # Wall-clock ceiling for one transform run in the sandbox. Far below a
    # workflow python step's 60s: a pure transform over a probe's worth of rows
    # either finishes at once or is looping.
    sheets_compute_timeout_seconds: float = Field(
        default=10.0, alias="SHEETS_COMPUTE_TIMEOUT_SECONDS"
    )

    # --- Meta-LLM (lightweight analysis after agent steps complete) ---
    meta_llm_provider: str | None = Field(default="openrouter", alias="META_LLM_PROVIDER")
    meta_llm_model: str = Field(default="moonshotai/kimi-k2.6", alias="META_LLM_MODEL")

    _secret_provider: Any = PrivateAttr(default=None)

    model_config = SettingsConfigDict(
        env_file=".env",
        env_file_encoding="utf-8",
        extra="ignore",
        populate_by_name=True,
    )

    @field_validator(
        "mcp_datasources_api_key",
        "management_mcp_api_key",
        "datasource_grant_signing_key",
        "gbrain_api_key",
        "gbrain_client_secret",
        "gbrain_wake_secret",
        "brain_grant_signing_key",
        "callback_grant_signing_key",
        "sentry_auth_token",
        "sentry_client_secret",
        "sentry_dsn",
        "github_app_webhook_secret",
        "github_app_client_secret",
    )
    @classmethod
    def _strip_api_key(cls, value: str | None) -> str | None:
        """Trim surrounding whitespace from the in-process MCP API keys.

        Secret Manager values routinely carry a trailing newline and an HTTP
        header value cannot contain one, so ``Bearer <key>\n`` can never equal
        any inbound Authorization header: the endpoint then rejects every caller
        (including this backend's own MCP self-connection) with no other signal.
        Empty / whitespace-only still normalizes to a falsy value, which both
        auth wrappers read as "no usable key" and fail closed on.
        """
        return value.strip() if isinstance(value, str) else value

    @field_validator(
        "egress_allowed_internal_hosts",
        "service_identity_allowed_hosts",
        "agent_forwarded_config_keys",
        "template_env_allowlist",
        "agent_image_digest_allowlist",
        "agent_helm_chart_allowlist",
        "agent_helm_registry_login_allowlist",
        mode="before",
    )
    @classmethod
    def _parse_str_list(cls, value: Any) -> list[str]:
        """Accept a JSON array or a comma-separated string."""
        if value is None or value == "":
            return []
        if isinstance(value, str):
            text = value.strip()
            if text.startswith("["):
                value = json.loads(text)
            else:
                value = text.split(",")
        return [str(v).strip() for v in value if str(v).strip()]

    @field_validator("secret_refs", mode="before")
    @classmethod
    def _parse_secret_refs(cls, value: Any) -> dict[str, str]:
        if value is None or value == "":
            return {}
        if isinstance(value, str):
            value = json.loads(value)
        if not isinstance(value, dict):
            raise ValueError("SECRET_REFS must be a JSON object of {NAME: secret reference}")
        return {str(k): str(v) for k, v in value.items() if str(v).strip()}

    @field_validator("gbrain_teams", mode="before")
    @classmethod
    def _parse_gbrain_teams(cls, value: Any) -> dict[str, Any]:
        if value is None or value == "":
            return {}
        if isinstance(value, str):
            value = json.loads(value)
        if not isinstance(value, dict):
            raise ValueError("GBRAIN_TEAMS must be a JSON object of {team id or name: {url, api_key, ...}}")
        return {str(k): v for k, v in value.items()}

    @field_validator("secret_host_bindings", mode="before")
    @classmethod
    def _parse_secret_bindings(cls, value: Any) -> dict[str, list[str]]:
        """``{"KEY": ["host", ...]}`` as JSON; a bare string host becomes a list."""
        if value is None or value == "":
            return {}
        if isinstance(value, str):
            value = json.loads(value)
        if not isinstance(value, dict):
            raise ValueError("SECRET_HOST_BINDINGS must be a JSON object")
        return {
            str(k): ([v] if isinstance(v, str) else [str(h) for h in v])
            for k, v in value.items()
        }

    @field_validator("gbrain_call_operations", mode="before")
    @classmethod
    def _parse_call_operations(cls, value: Any) -> list[str]:
        if value is None:
            return []
        items = value.split(",") if isinstance(value, str) else list(value)
        return [str(i).strip() for i in items if str(i).strip()]

    @field_validator("gbrain_write_prefixes_allowed", mode="before")
    @classmethod
    def _parse_write_prefixes(cls, value: Any) -> list[str]:
        """Parse the comma-separated allowlist and drop unsafe entries."""
        if value is None:
            return []
        items = value.split(",") if isinstance(value, str) else list(value)
        out: list[str] = []
        for item in items:
            normalized = normalize_brain_write_prefix(item)
            if normalized is None:
                if str(item or "").strip():
                    _logger.warning(
                        "GBRAIN_WRITE_PREFIXES_ALLOWED: dropping unsafe or too broad "
                        "prefix %r (needs at least two segments, no '..' or '\\')",
                        item,
                    )
                continue
            if normalized not in out:
                out.append(normalized)
        return out

    # ── Secrets ────────────────────────────────────────────────────────────

    def __getattribute__(self, name: str) -> Any:
        value = super().__getattribute__(name)
        env_name = _SECRET_FIELDS.get(name)
        if env_name is None:
            return value
        provider = super().__getattribute__("secret_provider")()
        if not provider.is_managed(env_name):
            return value
        fetched = provider.get(env_name)
        if fetched is None:
            # Unreadable (and nothing cached): behave as unset, never as the
            # stale env value, so a removed env secret cannot resurface.
            return "" if isinstance(value, str) else None
        return fetched

    def secret_provider(self):
        """This configuration's :class:`app.core.secrets.SecretProvider`."""
        provider = self._secret_provider
        if provider is None:
            from app.core.secrets import build_secret_provider

            provider = build_secret_provider(self)
            self._secret_provider = provider
        return provider

    def resolved_mongodb_uri(self) -> str:
        """The URI every Mongo client connects with.

        ``MONGODB_AUTH=gcp-oidc`` appends MONGODB-OIDC with the GCP built-in
        provider: the driver obtains an ID token for MONGODB_OIDC_AUDIENCE from
        the metadata server (Workload Identity), so the URI holds no password.
        Otherwise the URI is used as given — read from Secret Manager into
        memory when SECRET_REFS names MONGODB_URI.
        """
        provider = self.secret_provider()
        if provider.is_managed("MONGODB_URI"):
            # Startup cannot proceed without it: fail loudly, not with "".
            uri = provider.get("MONGODB_URI", required=True) or ""
        else:
            uri = super().__getattribute__("mongodb_uri")
        if self.mongodb_auth != "gcp-oidc":
            return uri
        audience = (self.mongodb_oidc_audience or "").strip()
        if not audience:
            raise ValueError("MONGODB_AUTH=gcp-oidc needs MONGODB_OIDC_AUDIENCE")
        from urllib.parse import quote, urlsplit

        if urlsplit(uri).password:
            raise ValueError("MONGODB_AUTH=gcp-oidc: MONGODB_URI must not carry a password")
        if "?" in uri:
            sep = "&"
        elif uri.endswith("/") or uri.split("://", 1)[-1].count("/") >= 1:
            sep = "?"
        else:
            sep = "/?"
        props = f"ENVIRONMENT:gcp,TOKEN_RESOURCE:{quote(audience, safe='')}"
        return f"{uri}{sep}authMechanism=MONGODB-OIDC&authMechanismProperties={props}"

    def resolved_mcp_datasources_url(self) -> str:
        """URL of the in-process data sources MCP server.

        Defaults to loopback so the backend talks to its own mounted endpoint
        without depending on the externally reachable base_url (which may be
        OAuth-protected).
        """
        if self.mcp_datasources_url:
            return self.mcp_datasources_url
        port = os.environ.get("PORT", "8000")
        return f"http://127.0.0.1:{port}/mcp/datasources"

    def datasources_mcp_allowed_hosts(self) -> list[str]:
        """Host header values the ``/mcp/datasources`` mount accepts.

        FastMCP's DNS-rebinding guard defaults to loopback-with-a-port only, so
        a spawned agent dialling this mount at the deployment's real address
        would be rejected with a 421 before its request was ever read.  The
        address is already declared (``AGENT_CALLBACK_URL`` / ``BASE_URL``), so
        it is derived from there rather than made an extra thing to configure;
        ``MCP_DATASOURCES_ALLOWED_HOSTS`` overrides when the agent reaches the
        backend under a name the backend does not know it has (a
        service-mesh or ingress rewrite, say).  Loopback is always allowed on
        top of whatever this returns.
        """
        if self.mcp_datasources_allowed_hosts is not None:
            return [h for h in self.mcp_datasources_allowed_hosts if h]
        from urllib.parse import urlsplit

        hosts: list[str] = []
        # Pod agents dial the callback address, runners the public one.
        for url in (self.resolved_agent_mcp_datasources_url(), self.resolved_runner_mcp_datasources_url()):
            netloc = urlsplit(url).netloc
            if not netloc:
                continue
            # Both forms: the declared address may or may not carry a port, and a
            # client is free to include or omit the default one for the scheme.
            host = netloc.split("@")[-1]
            bare = host.rsplit(":", 1)[0] if ":" in host and not host.endswith("]") else host
            hosts += [host, bare, f"{bare}:*"]
        return list(dict.fromkeys(hosts))

    def resolved_datasource_grant_signing_key(self) -> str | None:
        """Key that signs and verifies ``/mcp/datasources`` capability grants.

        Falls back to ``MCP_DATASOURCES_API_KEY`` so a deployment that already
        has one needs no new secret to start using scoped datasource addons.
        ``None`` means no grant can be signed or verified, which every caller
        treats as "no datasource access" rather than "unrestricted".
        """
        for candidate in (self.datasource_grant_signing_key, self.mcp_datasources_api_key):
            stripped = (candidate or "").strip()
            if stripped:
                return stripped
        return None

    def resolved_agent_mcp_datasources_url(self) -> str:
        """URL of the data sources MCP server as a *spawned agent* must dial it.

        The backend talks to its own mounted endpoint over loopback, which a
        docker or k8s agent in its own container cannot resolve.  Agents are
        given the same address they call back on instead — the deployment
        already has to make that one reachable from an agent.
        """
        base = (self.agent_callback_url or self.base_url).rstrip("/")
        return f"{base}/mcp/datasources"

    def resolved_runner_mcp_datasources_url(self) -> str:
        """URL of the data sources MCP server as a *runner* agent must dial it.

        A runner is a user's machine outside the cluster: the callback address
        is usually cluster-internal, so it gets the public ``BASE_URL``.
        """
        return f"{self.base_url.rstrip('/')}/mcp/datasources"

    # ── Shared memory (gbrain) ─────────────────────────────────────────────

    def sentry_env_configured(self) -> bool:
        """Whether the deployment configures Sentry (``SENTRY_AUTH_TOKEN`` set).

        Then the deployment owns the whole integration and the UI cannot
        change it.
        """
        return bool((self.sentry_auth_token or "").strip())

    def gbrain_configured(self) -> bool:
        """Whether the *deployment* configures gbrain (``GBRAIN_URL`` set).

        The effective state also depends on a UI override: ask the container's
        ``brain`` integration (:class:`GbrainIntegration`) for that."""
        return bool((self.gbrain_url or "").strip())

    def resolved_callback_grant_signing_key(self) -> str | None:
        """Key that signs and verifies agent callback grants, or ``None``."""
        stripped = (self.callback_grant_signing_key or "").strip()
        return stripped or self.resolved_datasource_grant_signing_key()

    def resolved_brain_grant_signing_key(self) -> str | None:
        """Key that signs and verifies ``/mcp/brain`` grants, or ``None``."""
        stripped = (self.brain_grant_signing_key or "").strip()
        return stripped or self.resolved_datasource_grant_signing_key()

    def resolved_mcp_brain_url(self) -> str:
        """Loopback URL of the mounted ``/mcp/brain`` endpoint."""
        port = os.environ.get("PORT", "8000")
        return f"http://127.0.0.1:{port}/mcp/brain"

    def resolved_agent_mcp_brain_url(self) -> str:
        """``/mcp/brain`` as a spawned (pod / docker / local) agent dials it."""
        base = (self.agent_callback_url or self.base_url).rstrip("/")
        return f"{base}/mcp/brain"

    def resolved_runner_mcp_brain_url(self) -> str:
        """``/mcp/brain`` as a runner (a user's machine) dials it: the public URL."""
        return f"{self.base_url.rstrip('/')}/mcp/brain"

    def brain_mcp_allowed_hosts(self) -> list[str]:
        """Host header values the ``/mcp/brain`` mount accepts besides loopback.

        Agents reach it at the same addresses as ``/mcp/datasources``, so the
        same derivation (and the same ``MCP_DATASOURCES_ALLOWED_HOSTS``
        override) applies.
        """
        return self.datasources_mcp_allowed_hosts()

    def resolved_service_auth_private_key(self) -> str | None:
        """Private key of the flat ``SERVICE_AUTH_*`` identity, newlines fixed."""
        if not self.service_auth_private_key:
            return None
        return self.service_auth_private_key.replace("\\n", "\n")

    def get_service_identities(self) -> list[ServiceIdentityConfig]:
        """Every configured outbound identity, in declaration order.

        The flat ``SERVICE_AUTH_*`` set, when present, is registered as
        :data:`DEFAULT_SERVICE_IDENTITY` and listed first — so deployments that
        predate ``SERVICE_AUTH_IDENTITIES`` keep working unchanged. A JSON entry
        of the same name wins, which is how such a deployment migrates.

        Raises ``ValueError`` when the JSON is not an array or an entry is
        missing a required field; the caller surfaces that at startup.
        """
        identities: list[ServiceIdentityConfig] = []
        # Any flat field at all means someone intended a single identity — so a
        # half-filled set is reported field by field rather than as "no identity
        # configured", which would hide what is actually missing.
        if any(
            (
                self.service_auth_token_url,
                self.service_auth_client_id,
                self.service_auth_audience,
                self.service_auth_private_key,
                self.service_auth_key_id,
            )
        ):
            identities.append(
                ServiceIdentityConfig(
                    name=DEFAULT_SERVICE_IDENTITY,
                    # Empty strings keep validation here lenient: completeness is
                    # reported per identity by the token provider, which can say
                    # *which* field is missing.
                    token_url=self.service_auth_token_url or "",
                    client_id=self.service_auth_client_id or "",
                    audience=self.service_auth_audience or "",
                    scopes=self.service_auth_scopes,
                    key_id=self.service_auth_key_id,
                    private_key=self.service_auth_private_key,
                )
            )
        if self.service_auth_identities_json:
            raw = json.loads(self.service_auth_identities_json)
            if not isinstance(raw, list):
                raise ValueError(
                    "SERVICE_AUTH_IDENTITIES must be a JSON array of identity objects"
                )
            for item in raw:
                parsed = ServiceIdentityConfig.model_validate(item)
                identities = [i for i in identities if i.name != parsed.name]
                identities.append(parsed)
        return identities

    def get_service_identity(self, name: str | None = None) -> ServiceIdentityConfig | None:
        """Look up an identity by name (case-insensitive); None → the default."""
        identities = self.get_service_identities()
        if not identities:
            return None
        target = (name or self.resolved_default_service_identity() or "").lower()
        for identity in identities:
            if identity.name.lower() == target:
                return identity
        return None

    def resolved_default_service_identity(self) -> str | None:
        """Identity used when an auth block names none.

        The explicit setting wins; otherwise a single configured identity is
        unambiguously the default. With several and no setting there is no
        default — an auth block must name one rather than silently borrowing
        another service's credentials.
        """
        if self.service_auth_default_identity:
            return self.service_auth_default_identity
        identities = self.get_service_identities()
        if len(identities) == 1:
            return identities[0].name
        return None

    def get_llm_integrations(self) -> list[LLMIntegrationConfig]:
        """Parse the LLM_INTEGRATIONS JSON env var into a typed list."""
        if not self.llm_integrations_json:
            return []
        raw = json.loads(self.llm_integrations_json)
        if not isinstance(raw, list):
            raise ValueError("LLM_INTEGRATIONS must be a JSON array of integration objects")
        return [LLMIntegrationConfig.model_validate(item) for item in raw]

    def get_llm_integration(self, name: str) -> LLMIntegrationConfig | None:
        """Look up an integration by name (case-insensitive)."""
        target = name.lower()
        for integration in self.get_llm_integrations():
            if integration.name.lower() == target:
                return integration
        return None

    def get_agent_tools(self) -> dict[str, AgentToolSpec]:
        """Parse the AGENT_TOOLS JSON object into a typed registry."""
        if not self.agent_tools_json:
            return {}
        raw = json.loads(self.agent_tools_json)
        if not isinstance(raw, dict):
            raise ValueError("AGENT_TOOLS must be a JSON object of {tool_name: spec}")
        return {name: AgentToolSpec.model_validate(spec) for name, spec in raw.items()}

    def get_config_value(self, key: str) -> str | None:
        """Read one config key from os.environ, falling back to the .env file.

        Used to resolve a tool's ``from_config`` references.  Unlike
        ``get_forwardable_config`` this does not filter by credential suffix —
        a tool needs its endpoint and identity variables too, and the operator
        named the key explicitly.
        """
        provider = self.secret_provider()
        if provider.is_managed(key):
            return provider.get(key)
        val = os.environ.get(key)
        if val:
            return val
        from dotenv import dotenv_values
        env_file = self.model_config.get("env_file", ".env")
        if not env_file:
            return None
        try:
            return (dotenv_values(env_file) or {}).get(key) or None
        except Exception:
            return None

    def resolve_tool_env(self, spec: AgentToolSpec) -> dict[str, str]:
        """Resolve a tool's declared env vars to concrete values.

        Unresolvable entries are dropped rather than sent empty, so the agent
        can tell "not configured" from "configured as empty".
        ``github_app`` entries are not resolved here: minting is async and
        per step (see ``app.application.agent_github_env``).
        """
        resolved: dict[str, str] = {}
        for env_name, env_spec in spec.env.items():
            if env_spec.github_app:
                continue
            if env_spec.value is not None:
                resolved[env_name] = env_spec.value
                continue
            if env_spec.from_config:
                val = self.get_config_value(env_spec.from_config)
                if val:
                    resolved[env_name] = val
        return resolved

    def github_env_configured(self) -> bool:
        """Whether the deployment configures the GitHub integration: an App id
        and a way to sign its JWT (KMS key version or PEM private key)."""
        return bool(
            (self.github_app_id or "").strip()
            and ((self.github_app_kms_key_version or "").strip() or (self.github_app_private_key or "").strip())
        )

    def github_app_configured(self) -> bool:
        """Whether the deployment-only App (``GITHUB_APP_*``, KMS-signed, one
        installation) is complete. The running app asks the GitHub integration
        instead (``github_app.github_app_tokens(settings).tokens_configured()``),
        which also covers an App saved in the UI."""
        return bool(
            self.github_app_id and self.github_app_installation_id and self.github_app_kms_key_version
        )

    def tool_env_keys(self) -> set[str]:
        """Every env var name claimed by some tool in the registry.

        These are stripped from the generic credential sweep so that a tool's
        secrets reach an agent only through that tool.
        """
        keys: set[str] = set()
        for spec in self.get_agent_tools().values():
            keys.update(spec.env)
            for env_spec in spec.env.values():
                if env_spec.from_config:
                    keys.add(env_spec.from_config)
        return keys

    def get_forwardable_config(self) -> dict[str, str]:
        """Return {NAME: value} for all credential-like env vars currently set.

        Sources (merged, os.environ wins on collision):
        - .env file via python-dotenv (covers local dev)
        - os.environ (covers Docker / K8s injection)

        Any var matching a credential suffix and not in _SYSTEM_ONLY_ALIASES is
        included.  No Settings field declaration required — users can forward
        any credential to agents by setting the env var, zero code changes.
        """
        from dotenv import dotenv_values
        env_file = self.model_config.get("env_file", ".env")
        dot: dict[str, str | None] = {}
        if env_file:
            try:
                dot = dotenv_values(env_file)  # type: ignore[assignment]
            except Exception:
                pass

        # os.environ takes precedence over .env file values
        merged = {k: v for k, v in dot.items() if v is not None}
        merged.update(os.environ)

        result: dict[str, str] = {}
        for key, val in merged.items():
            if not val:
                continue
            if key in _SYSTEM_ONLY_ALIASES:
                continue
            if any(key.endswith(s) for s in _CREDENTIAL_SUFFIXES):
                result[key] = val
        # Secrets read from Secret Manager are forwardable under the same
        # rules; their values are fetched (and cached) only here.
        provider = self.secret_provider()
        for key in provider.managed_names():
            if key in _SYSTEM_ONLY_ALIASES or not any(key.endswith(s) for s in _CREDENTIAL_SUFFIXES):
                continue
            value = provider.get(key)
            if value:
                result[key] = value
            else:
                result.pop(key, None)
        return result

    def forwardable_config_names(self) -> list[str]:
        """Names :meth:`get_forwardable_config` would return, reading no secret."""
        names = set()
        from dotenv import dotenv_values
        env_file = self.model_config.get("env_file", ".env")
        try:
            dot = dotenv_values(env_file) if env_file else {}
        except Exception:
            dot = {}
        for key, val in {**{k: v for k, v in dot.items() if v}, **os.environ}.items():
            if val:
                names.add(key)
        names.update(self.secret_provider().managed_names())
        return sorted(
            k for k in names
            if k not in _SYSTEM_ONLY_ALIASES and any(k.endswith(s) for s in _CREDENTIAL_SUFFIXES)
        )

    # ── MCP server registry ────────────────────────────────────────────────

    def _builtin_mcp_integrations(self) -> list[McpIntegrationConfig]:
        """Servers this deployment always knows about, without being declared.

        Only the in-process data sources bridge qualifies: it is not an external
        integration an operator could point at, it is this process, and it is
        how every configured data source reaches an agent.  A ``MCP_INTEGRATIONS``
        entry of the same name overrides the defaults set here.
        """
        return [
            McpIntegrationConfig(
                name=DATASOURCES_MCP_NAME,
                enabled=self.mcp_datasources_enabled,
                transport="streamable_http",
                url_from="self_datasources",
                # The mount is gated by MCP_DATASOURCES_API_KEY when there is
                # one, and open to in-cluster callers when there is not — so the
                # declared auth follows the key rather than assuming either way.
                auth="bearer" if (self.mcp_datasources_api_key or "").strip() else "none",
                api_key=self.mcp_datasources_api_key,
                eager_start=False,
            ),
        ]

    def _declared_mcp_integrations(self) -> list[McpIntegrationConfig]:
        """Parse the MCP_INTEGRATIONS JSON array into a typed list."""
        if not self.mcp_integrations_json:
            return []
        raw = json.loads(self.mcp_integrations_json)
        if not isinstance(raw, list):
            raise ValueError("MCP_INTEGRATIONS must be a JSON array of server objects")
        return [McpIntegrationConfig.model_validate(item) for item in raw]

    def all_mcp_integrations(self) -> list[McpIntegrationConfig]:
        """Every known MCP server, declared or built in, regardless of state.

        Declared entries win over built-in ones of the same name, so a
        deployment can retarget the data sources bridge without losing it.
        Placeholders (``url_from``, ``env_from_config``) are resolved here so
        every caller sees concrete values.
        """
        merged: dict[str, McpIntegrationConfig] = {
            intg.name: intg for intg in self._builtin_mcp_integrations()
        }
        for intg in self._declared_mcp_integrations():
            merged[intg.name] = intg
        return [self._resolve_mcp_integration(intg) for intg in merged.values()]

    def _resolve_mcp_integration(self, intg: McpIntegrationConfig) -> McpIntegrationConfig:
        """Fill in the fields that can only be known at read time."""
        updates: dict[str, Any] = {}
        if intg.url_from == "self_datasources":
            updates["url"] = self.resolved_mcp_datasources_url()
            if not intg.agent_url:
                updates["agent_url"] = self.resolved_agent_mcp_datasources_url()
        if intg.env_from_config:
            env = dict(intg.env)
            for env_name, config_key in intg.env_from_config.items():
                value = self.get_config_value(config_key)
                if value:
                    env[env_name] = value
            updates["env"] = env
        return intg.model_copy(update=updates) if updates else intg

    def get_mcp_integrations(self) -> list[McpIntegrationConfig]:
        """Every MCP server that is enabled and reachable as configured."""
        return [
            intg for intg in self.all_mcp_integrations()
            if intg.enabled and (intg.url or intg.transport == "stdio")
        ]

    def legacy_mcp_env_servers(self) -> list[str]:
        """Server names still configured the pre-registry way, if any.

        ``MCP_<NAME>_ENABLED=true`` used to declare a server on its own.  Those
        vars are inert now (``extra="ignore"``), which would silently drop a
        capability on upgrade, so startup logs whichever ones are still set and
        no longer backed by an ``MCP_INTEGRATIONS`` entry.
        """
        declared = {intg.name.upper().replace("-", "_") for intg in self.all_mcp_integrations()}
        # MCP_BROKER_ENABLED switches carrier's own broker on; it is not a server.
        reserved = {"DATASOURCES", "INTEGRATIONS", "BROKER"}
        legacy: list[str] = []
        for key, value in os.environ.items():
            match = re.fullmatch(r"MCP_(.+)_ENABLED", key)
            if not match or value.strip().lower() not in {"1", "true", "yes", "on"}:
                continue
            server = match.group(1)
            if server in reserved or server in declared:
                continue
            legacy.append(server.lower())
        return sorted(legacy)

    def mcp_server_enabled(self, name: str) -> bool:
        """True when *name* is declared and enabled (reachable or not)."""
        return any(intg.name == name and intg.enabled for intg in self.all_mcp_integrations())

    def list_mcp_candidates(self) -> list[dict[str, Any]]:
        """Return every grantable MCP server for the UI's mcp addon picker.

        ``configured`` is False when a server is declared but cannot actually be
        dialled: no URL, no stdio command, or ``auth: bearer`` with no token
        resolving behind it.  An HTTP endpoint that needs no credential has to
        say so with ``auth: none`` — otherwise a server whose token was never
        wired up would be reported as ready and fail only once an agent used it.

        The in-process ``datasources`` bridge is deliberately absent.  Ticking
        it here used to hand an agent the static ``MCP_DATASOURCES_API_KEY`` and
        with it *every* operation of *every* registered data source — writes and
        deletes included, executed under this backend's own identity.  Data
        source access is granted per source and per operation by the
        ``datasource`` addon instead, so offering the bridge as a single
        all-or-nothing checkbox would just be a way around that allow-list.
        """
        candidates: list[dict[str, Any]] = []
        for intg in self.all_mcp_integrations():
            if intg.name == DATASOURCES_MCP_NAME:
                continue
            if intg.transport == "stdio":
                configured = bool(intg.command)
            else:
                configured = bool(intg.url) and (
                    intg.auth == "none" or bool(intg.resolved_api_key())
                )
            candidates.append({
                "name": intg.name,
                "enabled": intg.enabled,
                "transport": intg.transport,
                "configured": configured,
            })
        return candidates


@lru_cache(maxsize=1)
def get_settings() -> Settings:
    return Settings()
