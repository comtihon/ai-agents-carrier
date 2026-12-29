use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::RunListener;
use carrier_core::Result;

use crate::runners::RunnerWorkspaces;
use crate::runtimes::Desk;

/// Frees what the agents of a run held besides themselves, which
/// [`carrier_core::ports::AgentRuntime::cleanup`] stops: credentials, places
/// in queues, directories on machines.
pub struct AgentCleanup {
    pub desk: Desk,
    pub workspaces: RunnerWorkspaces,
}

impl AgentCleanup {
    async fn free(&self, run_id: &str) -> Result<()> {
        self.desk.inbox.forget(run_id);
        self.desk.grants.revoke_run(run_id).await?;
        for record in self.desk.records_of(run_id).await? {
            for key in record.slot_keys() {
                self.desk.slots.release(key, &record.id).await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl RunListener for AgentCleanup {
    async fn ended(&self, run: &Run) -> Result<()> {
        let freed = self.free(&run.id).await;
        // A failed run can be retried in its directories.
        if run.status != RunStatus::Failed {
            self.workspaces.remove(run, true).await;
        }
        freed
    }

    async fn deleted(&self, run: &Run) -> Result<()> {
        let freed = self.free(&run.id).await;
        self.workspaces.remove(run, false).await;
        for record in self.desk.records_of(&run.id).await? {
            self.desk.tasks.delete(&record.id).await?;
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use carrier_core::model::RunnerWorkspace;
    use chrono::Utc;

    use super::*;
    use crate::model::AgentTaskRecord;
    use crate::testing::Bench;

    #[tokio::test]
    async fn what_a_run_held_is_freed() {
        let bench = Bench::new().await;
        // `slot` alone: what a version with one slot per task stored.
        let record = AgentTaskRecord {
            id: "t".into(),
            run_id: "r".into(),
            slot: Some("agent:a".into()),
            slots: vec!["runner:m:x".into()],
            ..Default::default()
        };
        bench.desk.tasks.insert(&record).await.unwrap();
        bench.desk.inbox.send("r", "late", false);
        let leases = bench.store.leases();
        let ttl = std::time::Duration::from_secs(60);
        for key in ["agent:a", "runner:m:x"] {
            assert!(carrier_core::ports::LeaseStore::acquire(&leases, key, "t", 1, ttl, Utc::now()).await.unwrap());
        }
        let used = RunnerWorkspace {
            step_id: "s".into(),
            runner_id: "gone".into(),
            dir: "/w/r".into(),
            recorded_at: Utc::now(),
        };
        bench.desk.runs.add_workspace("r", &used).await.unwrap();
        let cleanup = AgentCleanup {
            desk: bench.desk.clone(),
            workspaces: RunnerWorkspaces::new(bench.hub.clone(), Arc::clone(&bench.desk.runs)),
        };
        let run = bench.desk.runs.get("r").await.unwrap().unwrap();
        cleanup.ended(&run).await.unwrap();
        for key in ["agent:a", "runner:m:x"] {
            assert!(carrier_core::ports::LeaseStore::acquire(&leases, key, "other", 1, ttl, Utc::now()).await.unwrap());
        }
        assert!(bench.desk.inbox.take("r").is_empty());
        assert_eq!(*bench.grants.revoked.lock().unwrap(), ["r"]);
        // The machine is offline: the directory stays on record.
        assert_eq!(bench.desk.runs.get("r").await.unwrap().unwrap().runner_workspaces.len(), 1);
        assert_eq!(bench.records().await.len(), 1);
        cleanup.deleted(&run).await.unwrap();
        assert!(bench.records().await.is_empty());
    }
}
