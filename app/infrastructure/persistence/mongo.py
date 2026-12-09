from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

from motor.motor_asyncio import AsyncIOMotorClient, AsyncIOMotorCollection
from pymongo import ReturnDocument
from pymongo.errors import DuplicateKeyError

from app.core.config import Settings
from app.domain.models.graph_run import GraphRun
from app.infrastructure.net.secret_mask import mask_secrets


class DuplicateTriggerError(Exception):
    """A run for this workflow was already started by the same Pub/Sub message."""

    def __init__(self, graph_id: str, trigger_message_id: str) -> None:
        super().__init__(f"workflow '{graph_id}' already has a run for message {trigger_message_id}")
        self.graph_id = graph_id
        self.trigger_message_id = trigger_message_id


# Fields the run list never draws. This is where the weight sits: step_inputs
# alone averages 471 KB per run against 611 KB for the whole document, so a
# 13-row page was shipping — and sorting — megabytes to render a list of
# statuses.
_LIST_PROJECTION = {
    "state": 0,
    "step_inputs": 0,
    "step_outputs": 0,
    "routing_log": 0,
    "trace_data": 0,
    "dynamic": 0,
}


INCOMPLETE_STATUSES = ("running", "waiting_approval", "waiting_agent")


@dataclass(frozen=True)
class RecoveryCandidate:
    """The few fields of an incomplete run startup recovery decides on."""

    id: str
    graph_id: str
    status: str
    kind: str = "workflow"
    recovery_attempts: int = 0


class MongoGraphRunRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._collection = collection

    async def ensure_indexes(self) -> None:
        """Index the key the run list sorts on.

        Unindexed, Mongo sorts the whole matching set in memory, and these
        documents are large: 90 runs made a 55 MB collection, past the 32 MB
        sort limit, so `GET /workflows/runs` answered 500
        (QueryExceededMemoryLimitNoDiskUseAllowed) rather than a page.
        """
        await self._collection.create_index([("created_at", -1)])
        await self._collection.create_index([("graph_id", 1), ("created_at", -1)])
        await self._collection.create_index([("status", 1), ("created_at", -1)])
        # One run per Pub/Sub message and workflow: Pub/Sub delivers at least
        # once, and a redelivery must not start the run again.
        await self._collection.create_index(
            [("graph_id", 1), ("trigger_message_id", 1)],
            name="uniq_graph_trigger_message",
            unique=True,
            partialFilterExpression={"trigger_message_id": {"$type": "string"}},
        )

    async def create(self, run: GraphRun) -> None:
        """Insert a new run.

        Raises ``DuplicateTriggerError`` when the run carries a
        ``trigger_message_id`` that already started a run of the same workflow.
        """
        run.touch()
        try:
            await self._collection.insert_one(self._to_doc(run))
        except DuplicateKeyError as exc:
            if run.trigger_message_id:
                raise DuplicateTriggerError(run.graph_id, run.trigger_message_id) from exc
            raise

    async def update(self, run: GraphRun) -> None:
        run.touch()
        await self._collection.replace_one({"_id": run.id}, self._to_doc(run), upsert=True)

    async def get(self, run_id: str) -> GraphRun | None:
        doc = await self._collection.find_one({"_id": run_id})
        return self._from_doc(doc) if doc else None

    async def claim_for_resume(self, run_id: str) -> GraphRun | None:
        """Atomically flip status waiting_approval → running.

        Returns the updated run when the swap succeeds, otherwise None.
        Without this guard the /approve and /reject handlers had a TOCTOU
        race: two near-simultaneous clicks would both read status=
        waiting_approval and both schedule their own resume task on the
        same langgraph runner, which corrupted state and observably left
        the run stuck back at waiting_approval after the user had clicked
        through.
        """
        doc = await self._collection.find_one_and_update(
            {"_id": run_id, "status": "waiting_approval"},
            {"$set": {"status": "running", "updated_at": datetime.now(timezone.utc)}},
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def find_by_ask_context_ts(self, thread_ts: str) -> GraphRun | None:
        doc = await self._collection.find_one({
            "status": "waiting_approval",
            "state._slack_ask_context_ts": thread_ts,
        })
        return self._from_doc(doc) if doc else None

    async def list_incomplete(self) -> list[GraphRun]:
        cursor = self._collection.find({"status": {"$in": list(INCOMPLETE_STATUSES)}})
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]

    async def list_recovery_candidates(self) -> list[RecoveryCandidate]:
        """Incomplete runs, projected down to what startup recovery decides on.

        Startup used to load every incomplete run in full at once; one of them
        can be close to Mongo's 16 MB limit. Recovery now reads this light
        list, decides per run, and loads a single full document at a time.
        """
        cursor = self._collection.find(
            {"status": {"$in": list(INCOMPLETE_STATUSES)}},
            {"_id": 1, "graph_id": 1, "status": 1, "kind": 1, "recovery_attempts": 1},
        ).sort("created_at", 1)
        docs = await cursor.to_list(length=None)
        return [
            RecoveryCandidate(
                id=d["_id"],
                graph_id=d.get("graph_id", ""),
                status=d.get("status", ""),
                kind=d.get("kind", "workflow"),
                recovery_attempts=int(d.get("recovery_attempts") or 0),
            )
            for d in docs
        ]

    async def begin_recovery(self, run_id: str) -> GraphRun | None:
        """Record a startup recovery attempt, then return the run in full.

        The ``$inc`` is committed before the caller resumes anything, so the
        count survives the process being killed mid-resume (OOMKill,
        DocumentTooLarge crash loop). Atomic, and does not rewrite the
        (possibly huge) document. Returns None when the run is no longer
        incomplete.
        """
        doc = await self._collection.find_one_and_update(
            {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {
                "$inc": {"recovery_attempts": 1},
                "$set": {"last_recovery_at": datetime.now(timezone.utc)},
            },
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def reset_recovery_attempts(self, run_id: str) -> None:
        await self._collection.update_one({"_id": run_id}, {"$set": {"recovery_attempts": 0}})

    async def fail_incomplete(self, run_id: str, error: str) -> bool:
        """Mark an incomplete run failed without loading or rewriting it.

        Used for runs too dangerous to load and resume. Returns True when the
        run was still incomplete and is now failed.
        """
        result = await self._collection.update_one(
            {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {"$set": {
                "status": "failed",
                "state.error": mask_secrets(error),
                "agent_url": None,
                "updated_at": datetime.now(timezone.utc),
            }},
        )
        return result.modified_count == 1

    def _build_run_query(
        self,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
    ) -> dict:
        # Dynamic-workflow job attempts are runs of their own, but belong to
        # their parent's DAG, not to the run list.
        query: dict = {"kind": {"$ne": "job"}}
        if workflow_id and not exclude_workflow_ids:
            query["graph_id"] = workflow_id
        elif exclude_workflow_ids and not workflow_id:
            query["graph_id"] = {"$nin": exclude_workflow_ids}
        elif workflow_id and exclude_workflow_ids:
            query["$and"] = [
                {"graph_id": workflow_id},
                {"graph_id": {"$nin": exclude_workflow_ids}},
            ]
        if status:
            query["status"] = status
        if search:
            query["user_request"] = {"$regex": search, "$options": "i"}
        return query

    async def list_recent(
        self,
        limit: int = 50,
        offset: int = 0,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
        summary: bool = False,
    ) -> list[GraphRun]:
        """Newest-first page of runs.

        With ``summary`` the per-step payloads stay in the database and the
        returned runs carry their model defaults for those fields. A caller
        that renders one run in full asks for it by id instead.
        """
        query = self._build_run_query(workflow_id, status, search, exclude_workflow_ids)
        projection = _LIST_PROJECTION if summary else None
        cursor = (
            self._collection.find(query, projection)
            .sort("created_at", -1)
            .skip(offset)
            .limit(limit)
        )
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]

    async def count_recent(
        self,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
    ) -> int:
        query = self._build_run_query(workflow_id, status, search, exclude_workflow_ids)
        return await self._collection.count_documents(query)

    @staticmethod
    def _to_doc(run: GraphRun) -> dict[str, Any]:
        data = run.model_dump(mode="python")
        data["_id"] = data.pop("id")
        # Run documents are what GET /runs hands back: no backend secret value
        # is stored in one. The definition snapshot is left alone -- it is a
        # copy of the stored definition, which a resume rebuilds the graph from.
        definition = data.pop("workflow_definition", None)
        data = mask_secrets(data)
        data["workflow_definition"] = definition
        return data

    @staticmethod
    def _from_doc(doc: dict[str, Any]) -> GraphRun:
        data = dict(doc)
        data["id"] = data.pop("_id")
        return GraphRun.model_validate(data)


    async def delete(self, run_id: str) -> None:
        await self._collection.delete_one({"_id": run_id})

    async def set_dynamic(self, run_id: str, step_id: str, data: dict[str, Any]) -> None:
        """Write one dynamic step's DAG without touching the rest of the run."""
        await self._collection.update_one(
            {"_id": run_id}, {"$set": {f"dynamic.{step_id}": mask_secrets(data)}}
        )

    async def list_children(self, parent_run_id: str) -> list[GraphRun]:
        """Dynamic job attempts spawned by *parent_run_id* (summary projection)."""
        cursor = self._collection.find(
            {"parent_run_id": parent_run_id, "kind": "job"},
            {"step_inputs": 0, "routing_log": 0, "trace_data": 0},
        )
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]


_PVC_COLLECTION = "pvc_leases"


class MongoPvcLeaseRepository:
    def __init__(self, collection) -> None:
        self._col = collection

    async def save(self, lease: dict) -> None:
        await self._col.replace_one({"_id": lease["pvc_name"]}, {**lease, "_id": lease["pvc_name"]}, upsert=True)

    async def get_expired(self, now) -> list[dict]:
        cursor = self._col.find({"expires_at": {"$lte": now}})
        return await cursor.to_list(length=1000)

    async def delete(self, pvc_name: str) -> None:
        await self._col.delete_one({"_id": pvc_name})

    async def delete_by_run(self, run_id: str) -> list[dict]:
        docs = await self._col.find({"run_id": run_id}).to_list(length=100)
        if docs:
            await self._col.delete_many({"run_id": run_id})
        return docs


_AGENT_TASK_COLLECTION = "agent_tasks"


class MongoAgentTaskRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._col = collection

    async def save_task(self, task: dict[str, Any]) -> None:
        """Upsert a task doc.

        Uses disjoint ``$setOnInsert``/``$set`` operators so a re-entrant call
        with the same ``_id`` (e.g. the warm-reuse or idle-resend path) can
        update mutable fields like ``input``/``status`` without clobbering
        fields that must only be set once on creation (``outputs``,
        ``loop_count``, ``created_at``, etc). Mongo raises
        ConflictingUpdateOperators if the same field appears in both operators,
        so each field present in *task* is routed to exactly one of them.
        """
        _insert_only_keys = {"run_id", "step_id", "agent_id", "created_at", "max_loops", "outputs", "loop_count"}
        set_on_insert: dict[str, Any] = {}
        set_fields: dict[str, Any] = {}
        task = mask_secrets(task)
        for key, value in task.items():
            if key == "_id":
                continue
            if key in _insert_only_keys:
                set_on_insert[key] = value
            else:
                set_fields[key] = value
        set_on_insert.setdefault("outputs", [])
        set_on_insert.setdefault("loop_count", 0)

        update: dict[str, Any] = {}
        if set_on_insert:
            update["$setOnInsert"] = set_on_insert
        if set_fields:
            update["$set"] = set_fields
        await self._col.update_one({"_id": task["_id"]}, update, upsert=True)

    async def get_task(self, task_id: str) -> dict[str, Any] | None:
        return await self._col.find_one({"_id": task_id})

    async def update_task(self, task_id: str, fields: dict[str, Any]) -> None:
        fields = dict(mask_secrets(fields))
        fields["updated_at"] = datetime.now(timezone.utc)
        await self._col.update_one({"_id": task_id}, {"$set": fields})

    async def append_outputs(self, task_id: str, outputs: list[dict]) -> None:
        if outputs:
            await self._col.update_one(
                {"_id": task_id},
                {"$push": {"outputs": {"$each": mask_secrets(outputs)}}, "$set": {"updated_at": datetime.now(timezone.utc)}},
            )

    async def list_running_tasks(self) -> list[dict[str, Any]]:
        cursor = self._col.find({"status": {"$in": ["pending", "running"]}})
        return await cursor.to_list(length=None)

    async def list_stale_tasks(self, cutoff: datetime) -> list[dict[str, Any]]:
        cursor = self._col.find({
            "status": {"$in": ["pending", "running"]},
            "updated_at": {"$lt": cutoff},
        })
        return await cursor.to_list(length=None)


_WARM_POD_COLLECTION = "warm_pods"


@dataclass
class WarmPodRecord:
    run_id: str
    agent_id: str
    agent_url: str
    release_name: str
    created_at: datetime
    expires_at: datetime

    def to_doc(self) -> dict:
        return {
            "_id": f"{self.run_id}|{self.agent_id}",
            "run_id": self.run_id,
            "agent_id": self.agent_id,
            "agent_url": self.agent_url,
            "release_name": self.release_name,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
        }

    @classmethod
    def from_doc(cls, doc: dict) -> "WarmPodRecord":
        return cls(
            run_id=doc["run_id"],
            agent_id=doc["agent_id"],
            agent_url=doc["agent_url"],
            release_name=doc["release_name"],
            created_at=doc["created_at"],
            expires_at=doc["expires_at"],
        )


class MongoWarmPodRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._col = collection

    async def get(self, run_id: str, agent_id: str) -> WarmPodRecord | None:
        doc = await self._col.find_one({"_id": f"{run_id}|{agent_id}"})
        return WarmPodRecord.from_doc(doc) if doc else None

    async def upsert(self, record: WarmPodRecord) -> None:
        await self._col.replace_one(
            {"_id": f"{record.run_id}|{record.agent_id}"},
            record.to_doc(),
            upsert=True,
        )

    async def delete(self, run_id: str, agent_id: str) -> None:
        await self._col.delete_one({"_id": f"{run_id}|{agent_id}"})

    async def delete_by_run(self, run_id: str) -> None:
        await self._col.delete_many({"run_id": run_id})

    async def list_expired(self, now: datetime) -> list[WarmPodRecord]:
        cursor = self._col.find({"expires_at": {"$lte": now}})
        docs = await cursor.to_list(length=None)
        return [WarmPodRecord.from_doc(d) for d in docs]


class MongoClientProvider:
    _COLLECTION = "graph_runs"

    def __init__(self, settings: Settings) -> None:
        self._settings = settings
        self._client: AsyncIOMotorClient | None = None

    def get_repository(self) -> MongoGraphRunRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoGraphRunRepository(db[self._COLLECTION])

    def get_pvc_lease_repository(self) -> MongoPvcLeaseRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoPvcLeaseRepository(db[_PVC_COLLECTION])

    def get_agent_task_repository(self) -> MongoAgentTaskRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoAgentTaskRepository(db[_AGENT_TASK_COLLECTION])

    def get_warm_pod_repository(self) -> MongoWarmPodRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoWarmPodRepository(db[_WARM_POD_COLLECTION])

    async def close(self) -> None:
        if self._client is not None:
            self._client.close()
            self._client = None
