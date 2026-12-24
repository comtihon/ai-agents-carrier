//! What a running agent step shows on its run: progress lines, active tools,
//! what it waits for.
//!
//! These keys are written straight to the run document. They are for people
//! and other steps to look at; nothing here decides how a run continues.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::RunStore;
use carrier_core::{json, Object, Value};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::text::clip;

const FLUSH_EVERY: Duration = Duration::from_secs(2);
/// Progress lines kept for an attempt that continues this one.
const RECENT_LINES: usize = 40;
const PLAN: &str = "plan:";

#[derive(Default)]
struct Lines {
    /// Everything shown so far; `None` until the stored lines were read.
    shown: Option<Vec<Value>>,
    pending: Vec<String>,
    recent: VecDeque<String>,
    plan: Option<String>,
    fields: Object,
    flushed: Option<Instant>,
}

/// The live notes of one step.
#[derive(Clone)]
pub struct Notes {
    runs: Arc<dyn RunStore>,
    pub run_id: String,
    pub step_id: String,
    lines: Arc<Mutex<Lines>>,
}

impl Notes {
    pub fn new(runs: Arc<dyn RunStore>, run_id: &str, step_id: &str) -> Self {
        Self { runs, run_id: run_id.into(), step_id: step_id.into(), lines: Arc::default() }
    }

    fn key(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.step_id)
    }

    pub async fn add(&self, line: impl AsRef<str>) {
        let line = line.as_ref().trim();
        if line.is_empty() {
            return;
        }
        let mut lines = self.lines.lock().await;
        lines.pending.push(clip(line, 4000).to_owned());
        if lines.recent.len() == RECENT_LINES {
            lines.recent.pop_front();
        }
        lines.recent.push_back(clip(line, 1000).to_owned());
        if let Some(plan) = line.strip_prefix(PLAN) {
            lines.plan = Some(clip(plan.trim(), 4000).to_owned());
        }
    }

    /// The last lines and the last plan.
    pub async fn recent(&self) -> (Vec<String>, Option<String>) {
        let lines = self.lines.lock().await;
        (lines.recent.iter().cloned().collect(), lines.plan.clone())
    }

    /// Set a state key with the next flush; `{prefix}{step}` when `own`.
    pub async fn show(&self, key: &str, own: bool, value: Value) {
        let key = if own { self.key(key) } else { key.to_owned() };
        self.lines.lock().await.fields.insert(key, value);
    }

    /// Set `{prefix}{step}` now; `None` removes it.
    pub async fn set(&self, prefix: &str, value: Option<Value>) {
        let Some(value) = value else {
            self.flush().await;
            if let Err(error) = self.runs.unset_state(&self.run_id, &[self.key(prefix)]).await {
                tracing::debug!(run = self.run_id, step = self.step_id, %error, "a live note could not be removed");
            }
            return;
        };
        self.show(prefix, true, value).await;
        self.flush().await;
    }

    /// Read `{prefix}{step}` from the stored run.
    pub async fn stored(&self, prefix: &str) -> Option<Value> {
        let run = self.runs.get(&self.run_id).await.ok().flatten()?;
        run.state.get(&self.key(prefix)).filter(|v| !v.is_null()).cloned()
    }

    pub async fn flush_soon(&self) {
        let due = self.lines.lock().await.flushed.is_none_or(|at| at.elapsed() >= FLUSH_EVERY);
        if due {
            self.flush().await;
        }
    }

    /// Write what is new. A run that cannot be written loses progress lines,
    /// never the agent's work.
    pub async fn flush(&self) {
        let mut lines = self.lines.lock().await;
        lines.flushed = Some(Instant::now());
        let mut fields = std::mem::take(&mut lines.fields);
        if !lines.pending.is_empty() {
            let progress = self.key(carrier_core::live::AGENT_PROGRESS);
            if lines.shown.is_none() {
                let run = self.runs.get(&self.run_id).await.ok().flatten();
                let stored = run.and_then(|r| r.state.get(&progress).and_then(Value::as_array).cloned());
                lines.shown = Some(stored.unwrap_or_default());
            }
            let new = std::mem::take(&mut lines.pending).into_iter().map(Value::String);
            let shown = lines.shown.get_or_insert_default();
            shown.extend(new);
            fields.insert(progress, json!(shown));
        }
        if fields.is_empty() {
            return;
        }
        let fields = fields.into_iter().map(|(k, v)| (format!("state.{k}"), v)).collect();
        if let Err(error) = self.runs.patch(&self.run_id, fields).await {
            tracing::debug!(run = self.run_id, step = self.step_id, %error, "progress of an agent could not be stored");
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::model::Run;
    use carrier_store::memory::MemoryStore;

    use super::*;

    #[tokio::test]
    async fn lines_continue_what_an_earlier_attachment_wrote() {
        let runs: Arc<dyn RunStore> = Arc::new(MemoryStore::new().runs());
        runs.create(&Run::new("r", "w", "")).await.unwrap();
        for part in ["one", "plan:\n- [pending] x"] {
            let notes = Notes::new(runs.clone(), "r", "s");
            notes.add(part).await;
            notes.add("  ").await;
            notes.set("_queue_wait_", Some(json!({"position": 1}))).await;
            if part.starts_with("plan") {
                assert_eq!(notes.recent().await, (vec![part.to_owned()], Some("- [pending] x".into())));
                notes.set("_queue_wait_", None).await;
            }
        }
        let state = runs.get("r").await.unwrap().unwrap().state;
        assert_eq!(state["_agent_progress_s"], json!(["one", "plan:\n- [pending] x"]));
        assert!(!state.contains_key("_queue_wait_s"));
        assert_eq!(Notes::new(runs, "r", "s").stored("_queue_wait_").await, None);
    }
}
