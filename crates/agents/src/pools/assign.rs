//! Choosing the member a run uses.

use std::time::Duration;

use carrier_core::{Error, Result};
use chrono::{DateTime, Utc};

use super::{Member, RuntimePools};
use crate::model::{edit, PoolAssignment, Runner, RuntimePool};
use crate::runtimes::is_over;

/// How long a run waits for machines.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// How long its member may be offline before the run moves on.
    pub grace: Duration,
    /// How long to wait for any member; `None`: until one comes online.
    pub wait: Option<Duration>,
}

/// The member a run uses.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub pool: RuntimePool,
    pub member: Member,
}

/// What a run has been waiting for, and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiting {
    No,
    /// For the member it has.
    ForOwn(DateTime<Utc>),
    ForAny(DateTime<Utc>),
}

/// What [`RuntimePools::assign`] found.
#[derive(Debug, Clone)]
pub enum Choice {
    Member(Box<Assignment>),
    /// The run's member is offline, for less than the grace time.
    WaitForOwn(Box<Runner>),
    /// `elsewhere`: a member is connected, but to another replica.
    WaitForAny {
        pool: Box<RuntimePool>,
        elsewhere: bool,
    },
}

impl RuntimePools {
    /// The next member in turn that is connected: one that can work now, else
    /// one that waits for quota, else one that is signed out.
    async fn next(&self, pool: &RuntimePool, exclude: &[String]) -> Result<Option<Member>> {
        let eligible: Vec<&str> =
            pool.members.iter().map(|m| m.agent_id.as_str()).filter(|id| !exclude.iter().any(|e| e == id)).collect();
        if eligible.is_empty() {
            return Ok(None);
        }
        let mut turn = 0;
        edit(&*self.pools, &pool.id, |pool| {
            turn = pool.cursor;
            pool.cursor = pool.cursor.wrapping_add(1);
            true
        })
        .await?;
        let start = usize::try_from(turn % eligible.len() as u64).unwrap_or_default();
        let (mut limited, mut signed_out) = (None, None);
        for id in eligible[start..].iter().chain(&eligible[..start]) {
            match self.member(id).await?.filter(|m| m.here) {
                // Its step then says that somebody has to sign in, or works
                // because somebody did.
                Some(member) if member.signed_out => signed_out = signed_out.or(Some(member)),
                Some(member) if member.limit.is_none() => return Ok(Some(member)),
                // Its step then waits for the quota.
                Some(member) => limited = limited.or(Some(member)),
                None => {}
            }
        }
        Ok(limited.or(signed_out))
    }

    /// Store `agent_id` as the run's member in place of `replaced`; the member
    /// that counts, which is another one when a parallel step was faster.
    async fn claim(&self, pool_id: &str, run_id: &str, agent_id: &str, replaced: Option<&str>) -> Result<String> {
        let id = PoolAssignment::key(pool_id, run_id);
        if replaced.is_none() {
            let new = PoolAssignment::new(pool_id, run_id, agent_id);
            match self.assignments.insert(&new).await {
                Ok(()) => return Ok(new.agent_id),
                Err(Error::Conflict(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let stored = edit(&*self.assignments, &id, |assignment| {
            let ours = Some(assignment.agent_id.as_str()) == replaced && assignment.agent_id != agent_id;
            if ours {
                let old = std::mem::replace(&mut assignment.agent_id, agent_id.to_owned());
                assignment.previous.push(old);
                assignment.assigned_at = Utc::now();
            }
            ours
        })
        .await?;
        Ok(stored.map_or_else(|| agent_id.to_owned(), |a| a.agent_id))
    }

    /// The member run `run_id` uses.
    ///
    /// A run keeps its member while that is connected, or offline for no longer
    /// than the grace time, and is not out of quota or signed out while another
    /// one can work. `lost`: the member the run was just thrown off; it moves on
    /// to another connected one. While nobody is connected all are eligible
    /// again, the run's own member first: it has the run's workspace.
    pub async fn assign(
        &self,
        pool_id: &str,
        run_id: &str,
        lost: Option<&str>,
        patience: Patience,
        waiting: Waiting,
    ) -> Result<Choice> {
        let any = matches!(waiting, Waiting::ForAny(_));
        let mut exclude: Vec<String> = lost.iter().filter(|_| !any).map(|id| (*id).to_owned()).collect();
        let pool = self.pools.get(pool_id).await?;
        let pool = pool.ok_or_else(|| Error::NotFound(format!("runtime pool '{pool_id}' no longer exists")))?;
        if pool.members.is_empty() {
            return Err(Error::Unavailable(format!("runtime pool '{}' has no members", pool.title())));
        }
        let stored = self.assignments.get(&PoolAssignment::key(pool_id, run_id)).await?;
        let current = stored.map(|a| a.agent_id);
        if let Some(id) = current.as_ref().filter(|id| pool.has(id) && !exclude.contains(id)) {
            let member = self.member(id).await?;
            // It cannot work while another member can: do not wait for it.
            let spent = !any
                && member.as_ref().is_some_and(|m| m.here && (m.limit.is_some() || m.signed_out))
                && self.available(&pool, std::slice::from_ref(id)).await?.is_some();
            match member {
                Some(member) if member.here && !spent => {
                    return Ok(Choice::Member(Box::new(Assignment { pool, member })))
                }
                Some(member) if !member.here && !any => {
                    let since = if let Waiting::ForOwn(since) = waiting { since } else { Utc::now() };
                    if !is_over(since, patience.grace) {
                        return Ok(Choice::WaitForOwn(Box::new(member.runner)));
                    }
                }
                _ => {}
            }
            if !any {
                tracing::info!(pool = pool_id, run_id, member = id, "run leaves its pool member");
                exclude.push(id.clone());
            }
        }
        if let Some(member) = self.next(&pool, &exclude).await? {
            let winner = self.claim(pool_id, run_id, &member.agent.id, current.as_deref()).await?;
            if winner == member.agent.id {
                return Ok(Choice::Member(Box::new(Assignment { pool, member })));
            }
            if let Some(member) = self.member(&winner).await?.filter(|m| m.here) {
                return Ok(Choice::Member(Box::new(Assignment { pool, member })));
            }
        }
        let elsewhere = self.is_elsewhere(&pool).await?;
        if let (Waiting::ForAny(since), Some(wait), false) = (waiting, patience.wait, elsewhere) {
            if is_over(since, wait) {
                return Err(Error::Unavailable(format!(
                    "no member of runtime pool '{}' came online within {}s ({} member(s))",
                    pool.title(),
                    wait.as_secs(),
                    pool.members.len()
                )));
            }
        }
        Ok(Choice::WaitForAny { pool: Box::new(pool), elsewhere })
    }

    /// Whether another replica has a member's machine.
    async fn is_elsewhere(&self, pool: &RuntimePool) -> Result<bool> {
        for member in &pool.members {
            if let Some(member) = self.member(&member.agent_id).await? {
                if self.hub.is_elsewhere(&member.runner.id).await? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The member a run was given earlier, as long as it is one.
    pub(crate) async fn given(&self, pool_id: &str, agent_id: &str) -> Result<Option<Assignment>> {
        let Some(pool) = self.pools.get(pool_id).await?.filter(|pool| pool.has(agent_id)) else { return Ok(None) };
        Ok(self.member(agent_id).await?.map(|member| Assignment { pool, member }))
    }
}
