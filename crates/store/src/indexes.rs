//! Every index, in one table. Names and options of the collections shared with
//! other carrier versions must not change: MongoDB refuses to create an index
//! that differs from an existing one of the same name.

use std::time::Duration;

/// The collections this crate has its own code for; the others are named by
/// their [`carrier_core::model::Document`].
pub(crate) mod collections {
    pub const RUNS: &str = "graph_runs";
    pub const LEASES: &str = "agent_runtime_leases";
    pub const WORKFLOW_STORAGE: &str = "workflow_storage";
    pub const KEY_VALUES: &str = "carrier_key_values";
    pub const CHECKPOINTS: &str = "carrier_checkpoints";
    pub const CHECKPOINT_ENTRIES: &str = "carrier_checkpoint_entries";
    pub const CHECKPOINT_VALUES: &str = "carrier_checkpoint_values";
}

pub(crate) const UNIQUE_TRIGGER: &str = "uniq_graph_trigger_message";
pub(crate) const UNIQUE_PR_HEAD: &str = "uniq_pr_head_dedup";

pub(crate) struct Index {
    pub collection: &'static str,
    pub keys: &'static [(&'static str, i32)],
    /// `None` = MongoDB's default, `field_1_other_-1`.
    name: Option<&'static str>,
    pub unique: bool,
    pub sparse: bool,
    /// Index only documents where this field is a string.
    pub only_strings: Option<&'static str>,
    pub expire_after: Option<Duration>,
}

impl Index {
    const fn on(collection: &'static str, keys: &'static [(&'static str, i32)]) -> Self {
        Self { collection, keys, name: None, unique: false, sparse: false, only_strings: None, expire_after: None }
    }

    const fn named(self, name: &'static str) -> Self {
        Self { name: Some(name), ..self }
    }

    const fn unique(self) -> Self {
        Self { unique: true, ..self }
    }

    const fn only_strings(self, field: &'static str) -> Self {
        Self { only_strings: Some(field), ..self }
    }

    const fn expiring(self, after: Duration) -> Self {
        Self { expire_after: Some(after), ..self }
    }

    pub(crate) fn name(&self) -> String {
        match self.name {
            Some(name) => name.to_owned(),
            None => self.keys.iter().map(|(k, d)| format!("{k}_{d}")).collect::<Vec<_>>().join("_"),
        }
    }
}

/// How long a pool remembers which member a run was given.
const ASSIGNMENT_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

use collections as c;

pub(crate) const INDEXES: &[Index] = &[
    // Unindexed, the run list would sort whole documents in memory and hit
    // MongoDB's sort limit.
    Index::on(c::RUNS, &[("created_at", -1)]),
    Index::on(c::RUNS, &[("graph_id", 1), ("created_at", -1)]),
    Index::on(c::RUNS, &[("status", 1), ("created_at", -1)]),
    Index::on(c::RUNS, &[("graph_id", 1), ("trigger_message_id", 1)])
        .named(UNIQUE_TRIGGER)
        .unique()
        .only_strings("trigger_message_id"),
    Index::on(c::RUNS, &[("graph_id", 1), ("pr_head_dedup_key", 1)])
        .named(UNIQUE_PR_HEAD)
        .unique()
        .only_strings("pr_head_dedup_key"),
    Index::on(c::RUNS, &[("status", 1), ("lease_expires_at", 1)]).named("status_lease"),
    Index::on(c::RUNS, &[("parent_run_id", 1)]).named("parent_run").only_strings("parent_run_id"),
    // An answer in a Slack thread is matched to the run that asked there.
    Index { sparse: true, ..Index::on(c::RUNS, &[("state._slack_ask_context_ts", 1)]).named("slack_thread") },
    // No expiry here: only the entries inside a document say whether it is in
    // use, see `MongoLeaseStore::sweep`.
    Index::on(c::LEASES, &[("updated_at", 1)]),
    Index::on(c::WORKFLOW_STORAGE, &[("workflow_id", 1), ("key", 1)]),
    Index::on(c::WORKFLOW_STORAGE, &[("expires_at", 1)]).expiring(Duration::ZERO),
    Index::on(c::KEY_VALUES, &[("namespace", 1), ("key", 1)]),
    Index::on(c::KEY_VALUES, &[("expires_at", 1)]).expiring(Duration::ZERO),
    Index::on(c::CHECKPOINT_ENTRIES, &[("run_id", 1)]),
    Index::on(c::CHECKPOINT_VALUES, &[("run_id", 1)]),
    Index::on("approvals", &[("status", 1), ("created_at", -1)]),
    Index::on("approvals", &[("history_key", 1), ("decided_at", -1)]),
    Index::on("approvals", &[("run_id", 1), ("status", 1)]),
    Index::on("data_artifacts", &[("run_id", 1), ("created_at", -1)]),
    Index::on("schedules", &[("enabled", 1), ("next_fire_at", 1)]).named("due"),
    Index { sparse: true, ..Index::on("schedules", &[("inflight.until", 1)]).named("inflight_until") },
    Index::on("schedules", &[("workflow_id", 1)]).named("workflow"),
    Index::on("chat_sessions", &[("owner", 1)]),
    Index::on("chat_sessions", &[("has_work", 1)]),
    Index::on("chat_sessions", &[("visibility", 1), ("team_id", 1)]),
    Index::on("teams", &[("name", 1)]).unique(),
    Index::on("users", &[("team_id", 1)]),
    Index::on("integration_pack_markers", &[("integration", 1)]),
    Index::on("acp_runtime_pool_assignments", &[("assigned_at", 1)]).expiring(ASSIGNMENT_TTL),
    Index::on("acp_runtime_pool_assignments", &[("pool_id", 1), ("assigned_at", -1)]),
    Index::on("dynamic_token_usage", &[("subject", 1)]),
    Index::on("usage_buckets", &[("slot", 1)]),
    Index::on("usage_marks", &[("kind", 1)]),
    Index::on("agent_grant_revocations", &[("expires_at", 1)]).expiring(Duration::ZERO),
];

/// Fields of `collection`, other than the id, that no two documents share.
pub(crate) fn unique_fields(collection: &str) -> impl Iterator<Item = &'static str> + '_ {
    let unique = INDEXES.iter().filter(move |i| i.collection == collection && i.unique && i.keys.len() == 1);
    unique.map(|i| i.keys[0].0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn default_names_follow_mongodb() {
        assert_eq!(Index::on("c", &[("graph_id", 1), ("created_at", -1)]).name(), "graph_id_1_created_at_-1");
        assert_eq!(unique_fields("teams").collect::<Vec<_>>(), ["name"]);
        assert_eq!(unique_fields(c::RUNS).count(), 0);
    }

    #[test]
    fn names_are_unique_per_collection() {
        let names: BTreeSet<_> = INDEXES.iter().map(|i| (i.collection, i.name())).collect();
        assert_eq!(names.len(), INDEXES.len());
    }
}
