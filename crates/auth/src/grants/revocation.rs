use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::Document;
use carrier_core::ports::Repository;
use carrier_core::Result;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::AgentGrant;
use crate::cache::ExpiringMap;

/// A revoked grant (`<jti>`), step attempt (`scope:<key>`) or run
/// (`run:<id>`). The database drops it once every grant it covers has expired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantRevocation {
    pub id: String,
    pub expires_at: DateTime<Utc>,
}

impl Document for GrantRevocation {
    const COLLECTION: &'static str = "agent_grant_revocations";
    const KIND: &'static str = "grant revocation";

    fn id(&self) -> &str {
        &self.id
    }
}

/// How long another replica's revocation may go unnoticed.
const LOOKUP_TTL: Duration = Duration::from_secs(5);

pub(super) struct Revocations {
    stored: Arc<dyn Repository<GrantRevocation>>,
    keep: Duration,
    /// Revoked here: in force even if storing it failed.
    own: ExpiringMap<String, ()>,
    looked_up: ExpiringMap<String, bool>,
}

impl Revocations {
    pub fn new(stored: Arc<dyn Repository<GrantRevocation>>, keep: Duration) -> Self {
        Self { stored, keep, own: ExpiringMap::new(100_000), looked_up: ExpiringMap::new(50_000) }
    }

    pub async fn revoke(&self, kind: &str, id: &str) -> Result<()> {
        if id.is_empty() {
            return Ok(());
        }
        let id = format!("{kind}:{id}");
        self.own.insert(id.clone(), (), self.keep);
        let keep = TimeDelta::from_std(self.keep).unwrap_or(TimeDelta::days(1));
        self.stored.put(&GrantRevocation { id, expires_at: Utc::now() + keep }).await
    }

    /// True as well when the store cannot be asked.
    pub async fn any_revoked(&self, grant: &AgentGrant) -> bool {
        let mut keys = vec![grant.jti.clone()];
        keys.extend((!grant.scope.is_empty()).then(|| format!("scope:{}", grant.scope)));
        keys.extend((!grant.run_id.is_empty()).then(|| format!("run:{}", grant.run_id)));
        for key in keys {
            if self.own.get(&key).is_some() {
                return true;
            }
            let revoked = match self.looked_up.get(&key) {
                Some(known) => known,
                None => match self.stored.get(&key).await {
                    Ok(found) => {
                        self.looked_up.insert(key, found.is_some(), LOOKUP_TTL);
                        found.is_some()
                    }
                    Err(error) => {
                        tracing::error!(%error, "grant revocation lookup failed; refusing the grant");
                        true
                    }
                },
            };
            if revoked {
                return true;
            }
        }
        false
    }
}
