//! What a concurrency limit is about, and how its queue is polled.
//!
//! A run passes up to three stages, always in this order: its workflow, the
//! agent definition of a step, the agent on a machine that does the work. One
//! that waits at a stage holds slots of earlier stages only, so no two can wait
//! for each other. Each stage is a key of [`crate::ports::LeaseStore`].

use std::fmt;
use std::time::Duration;

/// What a limit is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LimitKey {
    /// Runs of a workflow.
    Workflow(String),
    /// Steps done by an agent definition, wherever it runs.
    Agent(String),
    /// Steps on an ACP agent of a machine. An empty name is the agent the
    /// machine starts when none is named.
    Runner { runner_id: String, acp_agent: String },
}

impl fmt::Display for LimitKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workflow(id) => write!(f, "workflow:{id}"),
            Self::Agent(id) => write!(f, "agent:{id}"),
            Self::Runner { runner_id, acp_agent } => write!(f, "runner:{runner_id}:{acp_agent}"),
        }
    }
}

impl LimitKey {
    pub fn parse(key: &str) -> Option<Self> {
        match key.split_once(':')? {
            ("workflow", id) => Some(Self::Workflow(id.into())),
            ("agent", id) => Some(Self::Agent(id.into())),
            ("runner", rest) => {
                let (runner, agent) = rest.split_once(':').unwrap_or((rest, ""));
                Some(Self::Runner { runner_id: runner.into(), acp_agent: agent.into() })
            }
            _ => None,
        }
    }

    /// The stage, as clients know it.
    pub const fn stage(&self) -> &'static str {
        match self {
            Self::Workflow(_) => "workflow",
            Self::Agent(_) => "agent",
            Self::Runner { .. } => "runtime",
        }
    }
}

const TTL: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(2);
const LONGEST_LOOK: Duration = Duration::from_secs(20);
/// Asking more often than this only loads the database.
const SHORTEST_LOOK: Duration = Duration::from_millis(100);

/// When slots expire and how often they are asked for. All replicas must use
/// the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotTiming {
    pub ttl: Duration,
    pub poll: Duration,
}

impl Default for SlotTiming {
    fn default() -> Self {
        Self { ttl: TTL, poll: POLL }
    }
}

impl SlotTiming {
    /// `ttl`: how long a slot, or a place in the queue, outlives the last sign
    /// of its holder. `poll`: how often the next in turn asks for a slot,
    /// shortened where a place would not survive it.
    pub fn new(ttl: Duration, poll: Duration) -> Self {
        let longest = Self { ttl, poll }.longest_look();
        Self { ttl, poll: poll.max(SHORTEST_LOOK).min(longest) }
    }

    /// Whoever holds a slot or queues for one, and nothing else, must look at
    /// it at least this often, or it loses its place.
    pub fn longest_look(&self) -> Duration {
        LONGEST_LOOK.min(self.ttl / 3)
    }

    /// When to ask again at `position` (from 1): the next in turn soon, the
    /// others less often.
    pub fn look_again(&self, position: usize) -> Duration {
        let position = u32::try_from(position).unwrap_or(u32::MAX);
        self.poll.saturating_mul(position).min(self.longest_look())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        for key in ["workflow:a:b", "agent:x", "runner:rnr-1:claude", "runner:rnr-1:"] {
            assert_eq!(LimitKey::parse(key).unwrap().to_string(), key);
        }
        assert_eq!((LimitKey::parse("other"), LimitKey::parse("pool:p")), (None, None));
    }

    #[test]
    fn who_is_next_asks_most_often() {
        let looks = |timing: SlotTiming| [1, 3, 500].map(|position| timing.look_again(position).as_millis());
        assert_eq!(looks(SlotTiming::default()), [2000, 6000, 20_000]);
        let with = |ttl, poll| SlotTiming::new(Duration::from_secs(ttl), Duration::from_secs(poll));
        assert_eq!(looks(with(120, 5)), [5000, 15_000, 20_000]);
        // A place must survive a late look.
        assert_eq!(looks(with(3, 5)), [1000, 1000, 1000]);
        assert_eq!(looks(with(120, 0)), [100, 300, 20_000]);
    }
}
