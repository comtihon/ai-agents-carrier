//! What a sync is to do with each item.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::Result;

use super::super::model::HeldDeletions;
use super::super::record::TroubleKind;
use super::Exchange;

/// More deletions than this at once wait for an administrator.
const MAX_DELETIONS: usize = 10;

/// The file of an item in git.
#[derive(Debug, Clone)]
pub(super) struct Remote {
    pub path: String,
    pub blob: String,
    /// `None` when it was not read, or cannot be used.
    pub digest: Option<String>,
}

/// What is to happen to one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Plan {
    /// Both sides have what they had.
    Keep,
    /// Both have the same, which the record does not say yet.
    Agree {
        path: String,
        blob: String,
    },
    /// Carrier → git.
    Write {
        path: String,
        blob: String,
    },
    Remove {
        path: String,
    },
    /// Git → carrier.
    Import,
    Delete,
    /// Neither has it any more.
    Forget,
    /// A person has to look.
    Trouble(TroubleKind, String),
}

impl Exchange<'_> {
    /// The file of an item, whatever is in it.
    fn file_of(&self, key: &str) -> Option<Remote> {
        if let Some(remote) = self.remote.get(key) {
            return Some(remote.clone());
        }
        let recorded = self.side.records.get(key).map(|record| &record.path);
        let path = recorded.or_else(|| self.side.items.get(key).map(|item| &item.path))?;
        let blob = self.tree.get(path)?;
        let others = self.remote.values().any(|remote| remote.path == *path);
        (!others).then(|| Remote { path: path.clone(), blob: blob.clone(), digest: None })
    }

    async fn plan(&self, key: &str) -> Result<Plan> {
        let remote = self.file_of(key);
        let record = self.side.records.get(key);
        if self.side.withdrawn.contains_key(key) {
            return Ok(match (record, remote) {
                (Some(_), Some(remote)) => Plan::Remove { path: remote.path },
                (Some(_), None) => Plan::Forget,
                (None, _) => Plan::Keep,
            });
        }
        let local = self.side.items.get(key);
        let agreed_digest = record.and_then(|r| r.digest.as_ref());
        let agreed_blob = record.and_then(|r| r.blob.as_ref());
        let here = local.map(|l| &l.digest) != agreed_digest;
        let there = remote.as_ref().map(|r| &r.blob) != agreed_blob;
        // A backup is wrong whenever it differs, however that came about.
        let conflict = self.two_way() && here && there;
        if !here && !there {
            return Ok(Plan::Keep);
        }
        let Some(local) = local else {
            return Ok(match remote {
                None => Plan::Forget,
                Some(_) if conflict && record.is_some() => {
                    Plan::Trouble(TroubleKind::Conflict, "deleted in carrier, changed in git".into())
                }
                Some(remote) if here => Plan::Remove { path: remote.path },
                // A backup never brings anything back by itself.
                Some(_) if !self.two_way() => Plan::Keep,
                Some(_) => Plan::Import,
            });
        };
        if self.two_way() && !here {
            return Ok(if remote.is_some() { Plan::Import } else { Plan::Delete });
        }
        if let Some(why) = &local.blocked {
            return Ok(Plan::Trouble(TroubleKind::Blocked, why.clone()));
        }
        let path = remote.as_ref().map_or(&local.path, |remote| &remote.path);
        if remote.is_none() && self.tree.contains_key(path) {
            return Ok(Plan::Trouble(TroubleKind::Blocked, format!("{path} holds another item")));
        }
        if *path != local.path {
            // Moved in git; written there once the record says so.
            let moved = remote.filter(|_| !there);
            return Ok(moved.map_or_else(
                || Plan::Trouble(TroubleKind::Conflict, "changed in carrier, moved and changed in git".into()),
                |_| Plan::Keep,
            ));
        }
        let blob = self.session.hash(&local.content).await?;
        if let Some(remote) = &remote {
            if remote.blob == blob || remote.digest.as_ref() == Some(&local.digest) {
                return Ok(Plan::Agree { path: path.clone(), blob: remote.blob.clone() });
            }
        }
        if conflict {
            return Ok(Plan::Trouble(
                TroubleKind::Conflict,
                match (record, &remote) {
                    (_, None) => "changed in carrier, deleted in git".into(),
                    (Some(r), _) if r.digest.is_some() || r.blob.is_some() => "changed in carrier and in git".into(),
                    _ => "different items with this id in carrier and in git".into(),
                },
            ));
        }
        Ok(Plan::Write { path: path.clone(), blob })
    }

    pub(super) async fn plans(&self) -> Result<BTreeMap<String, Plan>> {
        let known = self.side.items.keys().chain(self.side.records.keys()).chain(self.remote.keys());
        let keys: BTreeSet<&String> = known.collect();
        let mut plans = BTreeMap::new();
        for key in keys {
            let mut plan = self.plan(key).await?;
            if matches!(plan, Plan::Remove { .. }) && !self.side.withdrawn.contains_key(key) {
                // A list leaves out what it cannot read. That is no deletion.
                match self.service.stored_digest(key, self.repo.mode).await {
                    Ok(None) => {}
                    Ok(Some(_)) => plan = Plan::Keep,
                    Err(error) => {
                        tracing::error!(repository = self.repo.id, item = key, %error, "item unreadable; its file stays");
                        plan = Plan::Keep;
                    }
                }
            }
            plans.insert(key.clone(), plan);
        }
        Ok(plans)
    }

    /// Take out the deletions that need an administrator's word.
    pub(super) fn hold(&self, plans: &mut BTreeMap<String, Plan>) -> HeldDeletions {
        let confirmed = |key: &String| self.repo.confirmed_deletions.contains(key);
        let open = |deletes: fn(&Plan) -> bool| -> Vec<String> {
            let found = plans.iter().filter(|(key, plan)| deletes(plan) && !confirmed(key));
            found.map(|(key, _)| key.clone()).collect()
        };
        let held = HeldDeletions {
            in_git: open(|plan| matches!(plan, Plan::Remove { .. })),
            in_carrier: open(|plan| *plan == Plan::Delete),
        };
        if held.in_git.len() + held.in_carrier.len() <= MAX_DELETIONS {
            return HeldDeletions::default();
        }
        plans.retain(|key, _| !(held.in_git.contains(key) || held.in_carrier.contains(key)));
        held
    }
}
