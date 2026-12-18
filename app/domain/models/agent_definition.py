from __future__ import annotations

from datetime import datetime
from typing import Literal

from pydantic import Field

from app.domain.models.definition_repo import ItemSource
from app.domain.models.agent_addon import (
    AnyAgentAddon,
    DatasourceAddon,
    MCPAddon,
    S3Addon,
    ToolsAddon,
)
from app.domain.models.brain_access import BrainAccess
from app.domain.models.ownership import GrantableResource


class AgentDefinition(GrantableResource):
    """Persistent definition of a registered agent.

    Agents are invoked by ``langgraph-agent`` and ``claude-agent`` workflow
    step types.  The ``default_runtime`` field controls how the agent process
    is spawned when no per-step override is provided.

    Fields
    ------
    description:
        What the agent is for, in the author's words. Shown in the UI and given
        to the dynamic-workflow dispatcher, which picks agents for jobs by it
        (together with the agent's addons). NOT forwarded to the agent itself.
    agent_input:
        All runtime configuration sent to the agent on every run.
        Typical keys: ``system_prompt``, ``model``, ``tools``, ``max_tokens``.
        ACP agents: ``claude_code_options`` is passed through as the ACP
        session's ``_meta.claudeCode.options`` (Claude Agent SDK options such
        as ``disallowedTools``), on session/new and session/load.
        Further ACP options, generic across adapters: ``acp_session_mode``
        (set with ``session/set_mode`` on every new or loaded session; the
        step fails if the adapter refuses it), ``acp_config_options``
        ({configId: value}, each set with ``session/set_config_option`` on every
        new or loaded session, e.g. ``{"model": "gpt-6-luna"}`` for codex-acp;
        refused on a new session the step fails before its first prompt, on a
        reloaded one it is logged and the session continues), ``system_prompt_in_prompt``
        (also send the system prompt at the top of the first prompt, for
        adapters without a system-prompt slot), ``reject_tool_kinds`` (ACP
        tool kinds whose permission requests are rejected) and
        ``blocked_commands`` (commands whose permission requests are rejected).
        Populates ``AgentConfig`` fields and ``extra`` for every runtime.
    image:
        Docker image (docker runtime only — ``local`` runs the agent from
        ``LOCAL_AGENT_DIR``, ``k8s`` from a Helm chart).  The CMD is baked into
        the image; no entrypoint override is needed.
    helm_chart:
        Helm chart reference (k8s runtime only), e.g.
        ``"oci://ghcr.io/org/chart"`` or a local path.
    helm_values:
        Dict of Helm value overrides (k8s runtime only).
    """

    id: str
    name: str = ""
    description: str | None = None          # UI + dispatcher roster — NOT sent to agent
    # "runner": an ACP agent on a user's machine connected with acp-web-proxy
    # (app.application.runners); needs ``runner_id`` and ``protocol: "acp"``.
    # "pool": the next online member of a runtime pool (app.application.runtime_pools),
    # kept for the whole workflow run; needs ``pool_id`` and ``protocol: "acp"``.
    default_runtime: Literal["local", "docker", "k8s", "runner", "pool"] = "local"
    runner_id: str | None = None
    pool_id: str | None = None

    # Sent to the agent on every run:
    agent_input: dict = Field(default_factory=dict)

    # Docker-specific (only relevant when default_runtime == "docker"):
    image: str | None = None
    health_timeout: int = 300  # seconds to wait for /health after container starts

    # K8s-specific (only relevant when default_runtime == "k8s"):
    helm_chart: str | None = None
    helm_values: dict = Field(default_factory=dict)

    # Addons
    addons: list[AnyAgentAddon] = Field(default_factory=list)

    # How carrier talks to the agent process:
    #   "http-poll" — the pi-cloud-agent HTTP API (/start, /poll, /terminate)
    #   "acp"       — ACP over WebSocket through acp-web-proxy in the pod
    protocol: Literal["http-poll", "acp"] = "http-poll"
    # ACP only: which agent of the proxy's config to launch (e.g. "pi",
    # "claude", "codex"); None = the proxy's default agent.
    acp_agent: str | None = None

    # Shared company memory (gbrain) clearance. What a step actually gets is
    # min(this, the workflow's brain_access) — see app.domain.models.brain_access.
    brain_access: BrainAccess = "none"

    # Most runs of this agent's runtime executing at once, across every workflow
    # and user (app.application.concurrency); more runs queue. None: no limit.
    # Runner agents share the limit of their machine's agent ("runner:<id>:<agent>").
    max_concurrency: int | None = Field(default=None, ge=1)

    # Carrier's own agent (app.application.default_agent): seeded at startup,
    # never edited, shared or deleted through the API.
    builtin: bool = False
    # Set when the agent comes from a definition repository (docs/definition-repos.md);
    # only the repository sync sets it.
    source: ItemSource | None = None

    # Timestamps
    created_at: datetime | None = None
    updated_at: datetime | None = None

    @property
    def mcp_addon(self) -> MCPAddon | None:
        for addon in self.addons:
            if addon.type == "mcp":
                return addon  # type: ignore[return-value]
        return None

    @property
    def s3_addon(self) -> S3Addon | None:
        for addon in self.addons:
            if addon.type == "s3":
                return addon  # type: ignore[return-value]
        return None

    @property
    def tools_addon(self) -> ToolsAddon | None:
        for addon in self.addons:
            if addon.type == "tools":
                return addon  # type: ignore[return-value]
        return None

    @property
    def datasource_addons(self) -> list[DatasourceAddon]:
        """Every attached data source addon, in declaration order.

        A list rather than a singleton (unlike ``mcp_addon`` above) because an
        agent may legitimately need two sources — the effective grant is the
        union across them.  ``get_addon("datasource")`` would return only the
        first and silently drop the rest, so never use it for this type.
        """
        return [a for a in self.addons if a.type == "datasource"]  # type: ignore[misc]

    def get_addon(self, addon_type: str) -> AnyAgentAddon | None:
        for addon in self.addons:
            if addon.type == addon_type:
                return addon
        return None

    def touch(self) -> None:
        from datetime import timezone
        self.updated_at = datetime.now(timezone.utc)
        if self.created_at is None:
            self.created_at = self.updated_at
