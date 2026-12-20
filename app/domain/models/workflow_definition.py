from __future__ import annotations

from datetime import datetime, timezone
from typing import Any, ClassVar

from pydantic import Field

from app.domain.models.definition_repo import ItemSource
from app.domain.models.brain_access import BrainAccess
from app.domain.models.ownership import GrantableResource


class WorkflowDefinition(GrantableResource):
    # Members of a team workflow's team may edit and run it, not only see it.
    team_editable: ClassVar[bool] = True

    id: str
    name: str = ""
    description: str = ""
    steps: list[dict[str, Any]] = []
    # Steps run once when a run ends in any terminal status
    # (app.infrastructure.orchestration.on_finish).
    on_finish: list[dict[str, Any]] = []
    ui: dict[str, Any] = Field(default_factory=dict)
    readonly: bool = False
    # Disabling a workflow stops every trigger and every manual start (see
    # app.application.run_control.ensure_workflow_enabled). Defaults to True so
    # documents stored before the field existed keep running as they did.
    enabled: bool = True
    use_meta_llm: bool = True
    # An agent's (or the meta-LLM's) runtime out of quota or credits: fail the
    # run (True), or park it in the runtime's queue until the quota is back
    # (False; app.application.quota_queue).
    fail_on_quota: bool = True
    # Opt-in per-workflow key/value storage (see
    # app.infrastructure.persistence.workflow_storage). Off by default: a
    # workflow that never asked for state should not silently accumulate any,
    # and `storage` steps fail loudly rather than no-op when it is off.
    use_storage: bool = False
    # Ceiling on the shared company memory (gbrain) access of this workflow's
    # agent steps; each step gets min(this, the agent's brain_access).
    brain_access: BrainAccess = "none"
    # Extra gbrain slug prefixes (e.g. "kb/initiatives/") this workflow's
    # agents may write under besides the carrier namespace. Only prefixes in
    # the operator allowlist GBRAIN_WRITE_PREFIXES_ALLOWED take effect, and only
    # for agents with effective brain_access "write".
    brain_write_prefixes: list[str] = Field(default_factory=list)
    # Integration workflows (docs/integration-packs.md). ``integration``: the
    # integration this workflow belongs to ("gbrain"); such a workflow, and
    # every copy of it, is visible only to users who may modify that
    # integration. ``managed_by`` ("integration:gbrain"), ``default_key`` and
    # ``pack_version`` mark a default workflow seeded from the integration's
    # pack: "recreate default workflows" resets exactly those. A duplicate
    # drops them, so recreate never touches a copy.
    integration: str | None = None
    managed_by: str | None = None
    default_key: str | None = None
    pack_version: str | None = None
    # From a definition repository (docs/definition-repos.md); set by the sync only.
    source: ItemSource | None = None
    created_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    updated_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))

    def touch(self) -> None:
        self.updated_at = datetime.now(timezone.utc)

    def to_raw_dict(self) -> dict[str, Any]:
        """Return the raw definition dict as expected by YamlGraphRunner."""
        d: dict[str, Any] = {
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "steps": self.steps,
        }
        if self.on_finish:
            d["on_finish"] = self.on_finish
        if self.ui:
            d["ui"] = self.ui
        d["use_meta_llm"] = self.use_meta_llm
        d["fail_on_quota"] = self.fail_on_quota
        d["use_storage"] = self.use_storage
        d["brain_access"] = self.brain_access
        d["brain_write_prefixes"] = list(self.brain_write_prefixes)
        d["enabled"] = self.enabled
        if self.integration:
            d["integration"] = self.integration
        if self.managed_by:
            d["managed_by"] = self.managed_by
            d["default_key"] = self.default_key
            d["pack_version"] = self.pack_version
        if self.source is not None:
            d["source"] = self.source.model_dump(mode="json")
        return d
