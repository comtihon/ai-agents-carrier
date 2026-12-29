use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::Run;

/// What was used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    /// A run that ended.
    #[default]
    Run,
    /// One attempt of an agent.
    Agent,
    /// Carrier's own calls of a language model for a run.
    Llm,
    /// An answer in the chat.
    Chat,
    /// A call of a data source.
    Datasource,
    /// An event that arrived, or what one trigger made of it.
    Event,
    /// A script from the library that ran.
    Script,
}

impl UsageKind {
    pub const ALL: [Self; 7] =
        [Self::Run, Self::Agent, Self::Llm, Self::Chat, Self::Datasource, Self::Event, Self::Script];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Agent => "agent",
            Self::Llm => "llm",
            Self::Chat => "chat",
            Self::Datasource => "datasource",
            Self::Event => "event",
            Self::Script => "script",
        }
    }
}

/// What usage is told apart by. Ids and fixed words only, never a text
/// somebody wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageKey {
    pub kind: UsageKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// `local`, `docker`, `k8s`, `runner` or `pool`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// The machine, also when a pool chose it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_id: Option<String>,
    /// The agent of the pool that did the work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_id: Option<String>,
    /// The person it was done for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    /// The team it counts for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// How much. Signed, so that a correction can take something back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageCount {
    pub count: i64,
    /// Runs that used this runtime for the first time.
    pub runs: i64,
    pub duration_ms: i64,
    /// All input, from the prompt cache or not.
    pub input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub bytes_in: i64,
    pub bytes_out: i64,
}

impl UsageCount {
    /// Its fields, by name.
    pub const FIELDS: [&'static str; 8] = [
        "count",
        "runs",
        "duration_ms",
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "bytes_in",
        "bytes_out",
    ];

    pub const fn once() -> Self {
        Self {
            count: 1,
            runs: 0,
            duration_ms: 0,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            bytes_in: 0,
            bytes_out: 0,
        }
    }

    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl std::ops::AddAssign for UsageCount {
    fn add_assign(&mut self, other: Self) {
        self.count += other.count;
        self.runs += other.runs;
        self.duration_ms += other.duration_ms;
        self.input_tokens += other.input_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.output_tokens += other.output_tokens;
        self.bytes_in += other.bytes_in;
        self.bytes_out += other.bytes_out;
    }
}

/// Something that was used at a moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub at: DateTime<Utc>,
    pub key: UsageKey,
    pub count: UsageCount,
    /// Names what is counted: seen again within a week, it does not count.
    pub once: Option<String>,
}

impl UsageRecord {
    pub fn now(key: UsageKey, count: UsageCount) -> Self {
        Self { at: Utc::now(), key, count, once: None }
    }

    #[must_use]
    pub fn once(self, name: impl Into<String>) -> Self {
        Self { once: Some(name.into()), ..self }
    }
}

/// Remembers what was used, apart from the runs: deleting those does not
/// shrink any statistics.
#[async_trait]
pub trait UsageLog: Send + Sync {
    /// Never fails for whoever works: what cannot be stored is logged.
    async fn record(&self, usage: UsageRecord);
}

/// Remembers nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoUsageLog;

#[async_trait]
impl UsageLog for NoUsageLog {
    async fn record(&self, _: UsageRecord) {}
}

/// The team the workflow of a run was shared with when the run started.
pub fn team_of_run(run: &Run) -> Option<String> {
    let definition = run.workflow_definition.as_ref()?;
    let shared = definition.get("visibility")?.as_str()? == "team";
    let team = definition.get("team_id")?.as_str().filter(|team| shared && !team.is_empty());
    team.map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn the_fields_are_those_of_the_counters() {
        let fields = json!(UsageCount::default());
        let names: Vec<_> = fields.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(names, UsageCount::FIELDS);
    }

    #[test]
    fn a_team_counts_only_while_the_workflow_is_shared_with_it() {
        let team = |definition| {
            let run = Run { workflow_definition: Some(definition), ..Run::new("r", "w", "") };
            team_of_run(&run)
        };
        assert_eq!(team(json!({"visibility": "team", "team_id": "t"})).as_deref(), Some("t"));
        assert_eq!(team(json!({"visibility": "private", "team_id": "t"})), None);
        assert_eq!(team(json!({"visibility": "team", "team_id": null})), None);
        assert_eq!(team_of_run(&Run::new("r", "w", "")), None);
    }
}
