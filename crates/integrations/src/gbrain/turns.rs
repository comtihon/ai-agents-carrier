//! A server-wide phase runs once at a time and once for each time it is due,
//! whichever workflows, brains and replicas ask for it.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Object, Result, Value};
use carrier_steps::triggers::TRIGGER_INFO;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::brain::Brain;
use super::brains::BrainRef;
use super::jobs::{server_job, Place, ServerJobs};
use crate::shared::json::{first_text, text};

/// Key-value namespace of "this phase had its run for this time".
const SERVED: &str = "gbrain_job_runs";
/// Longer than any schedule catches up.
const SERVED_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// The end of a turn nobody gave back. Usually it ends with its run.
const TURN_TTL: Duration = Duration::from_secs(24 * 3600);

/// A phase some step wants to run.
pub(super) struct Work<'a> {
    pub team: Option<&'a str>,
    pub brain: BrainRef,
    pub phase: &'a str,
    pub run: &'a str,
    /// The step that needs the turn; `None`: the run needs it until it ends,
    /// because agents work between its steps.
    pub node: Option<&'a str>,
    /// See [`occasion`].
    pub occasion: Option<String>,
}

/// The right to run a phase; give it back with [`ServerJobs::give_back`]. A
/// step that waits keeps it in its scratch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Turn {
    key: String,
    holder: String,
    /// The mark that this run serves its time or event.
    served: Option<String>,
    /// The mark was made with this turn, so the run did nothing for it before.
    pub is_first: bool,
}

impl Turn {
    /// Whether both are the same hold on the same phase.
    pub fn is_same(&self, other: &Self) -> bool {
        (&self.key, &self.holder) == (&other.key, &other.holder)
    }
}

pub(super) enum Admission {
    /// A phase that is limited to one source needs no turn.
    Go(Arc<Brain>, Option<Turn>),
    /// Not allowed, or done already.
    Skip(String),
    /// Another run is at it.
    Busy(String),
}

/// What makes two runs the same one: the time of their schedule, or gbrain's
/// event. `None`: a person started it. `schedule_of` gives the schedule of a
/// step, so that two schedules meeting at one time both get their run.
pub(super) fn occasion(state: &Object, schedule_of: impl Fn(&str) -> Option<String>) -> Option<String> {
    let info = state.get(TRIGGER_INFO)?;
    if info["type"] == "cron" {
        let schedule = schedule_of(info["step_id"].as_str()?)?;
        return Some(format!("{schedule} at {}", info["scheduled_at"].as_str()?));
    }
    // What a run is started once for; those of earlier versions have the id only.
    let event = first_text([&info["event_key"], &info["event_id"]]);
    (from_event(state) && !event.is_empty()).then(|| format!("event {event}"))
}

/// Whether an event of gbrain started the run.
pub(super) fn from_event(state: &Object) -> bool {
    state.get(TRIGGER_INFO).is_some_and(|info| info["source"] == "gbrain")
}

impl ServerJobs {
    /// Find the brain for `work` and, for a server-wide phase, take the turn.
    /// Asking again for the same run is fine.
    pub(super) async fn admit(&self, work: &Work<'_>) -> Result<Admission> {
        let brain = match self.place(work.team, &work.brain, work.phase).await? {
            Place::At(brain) => brain,
            Place::Nowhere(why) => return Ok(Admission::Skip(why)),
        };
        if server_job(work.phase).is_none() {
            return Ok(Admission::Go(brain, None));
        }
        let what = format!("{}:{}", brain.server().await.unwrap_or_default(), work.phase);
        let served = work.occasion.as_ref().map(|occasion| format!("{what}:{occasion}"));
        if let Some(why) = self.served_by_other(served.as_deref(), work).await? {
            return Ok(Admission::Skip(why));
        }
        let holder = work.node.map_or_else(|| work.run.to_owned(), |node| format!("{}/{node}", work.run));
        let mut turn = Turn { key: format!("gbrain:{what}"), holder, served, is_first: false };
        if !self.take(&turn).await? {
            let why = format!("another run is working on '{}' of this gbrain server", work.phase);
            return Ok(Admission::Busy(why));
        }
        if let Some(key) = &turn.served {
            // Between the look above and the turn somebody may have been faster.
            let mine = json!({ "run": work.run });
            turn.is_first = self.deps.values.set_once(SERVED, key, mine, Some(SERVED_TTL)).await?;
            if !turn.is_first {
                if let Some(why) = self.served_by_other(Some(key), work).await? {
                    self.give_back(turn).await;
                    return Ok(Admission::Skip(why));
                }
            }
        }
        Ok(Admission::Go(brain, Some(turn)))
    }

    async fn served_by_other(&self, key: Option<&str>, work: &Work<'_>) -> Result<Option<String>> {
        let Some(key) = key else { return Ok(None) };
        let by = self.deps.values.get(SERVED, key).await?.map(|value| text(&value["run"]));
        Ok(by.filter(|run| run != work.run).map(|run| {
            format!("run {run} already has '{}' of this gbrain server for the same time or event", work.phase)
        }))
    }

    async fn take(&self, turn: &Turn) -> Result<bool> {
        let leases = &self.deps.leases;
        let ask = || leases.acquire(&turn.key, &turn.holder, 1, TURN_TTL, Utc::now());
        if ask().await? {
            return Ok(true);
        }
        // A run that ended without giving its turn back must not block others.
        let (holders, waiting) = leases.inspect(&turn.key).await?;
        for lease in holders.iter().chain(&waiting).filter(|lease| lease.holder != turn.holder) {
            let run = lease.holder.split('/').next().unwrap_or_default();
            if self.deps.runs.get(run).await?.is_none_or(|run| run.status.is_terminal()) {
                leases.release(&turn.key, &lease.holder).await?;
            }
        }
        if ask().await? {
            return Ok(true);
        }
        // Leaves the queue: who comes first is not worth waiting for.
        leases.release(&turn.key, &turn.holder).await?;
        Ok(false)
    }

    /// Leave the time or event of `turn` to others: nothing was done for it.
    /// Only while the turn is held, which keeps them from looking meanwhile.
    pub(super) async fn unserve(&self, turn: &Turn) {
        let Some(key) = &turn.served else { return };
        if let Err(error) = self.deps.values.delete(SERVED, key).await {
            tracing::warn!(turn = turn.key, %error, "a time was not given back; only a retry of its run serves it");
        }
    }

    pub(super) async fn give_back(&self, turn: Turn) {
        if let Err(error) = self.deps.leases.release(&turn.key, &turn.holder).await {
            tracing::warn!(turn = turn.key, %error, "a turn was not given back; it ends with its run");
        }
    }
}

/// What a step that had nothing to do leaves behind.
pub(super) fn skipped(why: &str) -> Object {
    let fields: [(&str, Value); 2] = [("skipped", json!(true)), ("reason", json!(why))];
    fields.into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
}
