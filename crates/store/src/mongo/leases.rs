use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{Lease, LeaseInfo, LeaseStore};
use carrier_core::{Error, Object, Result};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use mongodb::bson::{doc, Document};
use mongodb::Collection;

use super::error::{duplicate_key, fault};
use super::row::Row;
use super::MongoStore;
use crate::codec::date_from;
use crate::indexes::collections;
use crate::lease_queue::{self, encode_details, expiry, LeaseQueue, Request};

/// Every failed attempt means another caller succeeded, so this many in a row
/// takes far more contention than there are replicas.
const MAX_ATTEMPTS: u32 = 200;

/// How long a key nobody comes back to is kept after its last lease ended.
/// Generous, as it is compared across the clocks of several machines.
const KEEP_DEAD: chrono::Duration = chrono::Duration::hours(24);

/// Leases, one document per key:
/// `{_id, limit, updated_at, holders: [...], queue: [...]}`.
#[derive(Clone)]
pub struct MongoLeaseStore {
    keys: Collection<Row>,
}

fn what(key: &str) -> String {
    format!("leases of '{key}'")
}

/// Matches documents with an entry in `list` that ends at `now` or later. An
/// entry without an end never ends.
fn alive(list: &str, now: DateTime<Utc>) -> Document {
    let end = doc! {"$or": [{"expires_at": null}, {"expires_at": {"$gte": date_from(now)}}]};
    doc! {list: {"$elemMatch": end}}
}

impl MongoLeaseStore {
    pub(super) fn new(store: &MongoStore) -> Self {
        Self { keys: store.collection(collections::LEASES) }
    }

    async fn load(&self, key: &str) -> Result<Option<Document>> {
        Ok(self.keys.find_one(doc! {"_id": key}).await.map_err(fault(&what(key)))?.map(Document::from))
    }

    /// The live entries of `key`.
    async fn live(&self, key: &str) -> Result<LeaseQueue> {
        let mut queue = self.load(key).await?.as_ref().map(LeaseQueue::from_document).unwrap_or_default();
        queue.drop_expired(Utc::now());
        Ok(queue)
    }

    /// Delete keys whose every lease ended long ago: their holders crashed and
    /// nobody asked again.
    ///
    /// Not a TTL index: that looks at one date per document, and other carrier
    /// versions renew an entry without touching any date outside it. Here the
    /// entries themselves decide, in the same atomic step.
    async fn sweep(&self) -> Result<()> {
        let end = Utc::now() - KEEP_DEAD;
        let dead = doc! {
            "updated_at": {"$lt": date_from(end)},
            "$nor": [alive("holders", end), alive("queue", end)],
        };
        self.keys.delete_many(dead).await.map_err(fault("old leases"))?;
        Ok(())
    }

    /// Replace the entries if they still are what was read; the comparison is
    /// what makes read-decide-write atomic across replicas.
    async fn swap(&self, key: &str, read: Option<&Document>, new: &LeaseQueue, limit: Option<u32>) -> Result<bool> {
        let mut fields = doc! {
            "holders": new.holders.clone(),
            "queue": new.waiting.clone(),
            "updated_at": date_from(Utc::now()),
        };
        if let Some(limit) = limit {
            fields.insert("limit", limit);
        }
        let Some(read) = read else {
            let mut document = doc! {"_id": key, "limit": null};
            document.extend(fields);
            return match self.keys.insert_one(Row(document)).await {
                Ok(_) => {
                    // The collection grows only here, so this is often enough.
                    if let Err(error) = self.sweep().await {
                        tracing::warn!(%error, "could not delete leases that ended long ago");
                    }
                    Ok(true)
                }
                Err(e) if duplicate_key(&e).is_some() => Ok(false),
                Err(e) => Err(fault(&what(key))(e)),
            };
        };
        let unchanged = doc! {
            "_id": key,
            "holders": read.get("holders").cloned(),
            "queue": read.get("queue").cloned(),
        };
        let result = self.keys.update_one(unchanged, doc! {"$set": fields}).await.map_err(fault(&what(key)))?;
        Ok(result.matched_count == 1)
    }

    /// Apply `change` in one atomic step. Nothing is written when it returns
    /// `None`. `limit` is stored for display.
    async fn change<T: Send>(
        &self,
        key: &str,
        limit: Option<u32>,
        change: impl Fn(&mut LeaseQueue, DateTime<Utc>) -> Option<T> + Send + Sync,
    ) -> Result<Option<T>> {
        for attempt in 0..MAX_ATTEMPTS {
            let read = self.load(key).await?;
            let mut queue = read.as_ref().map(LeaseQueue::from_document).unwrap_or_default();
            let Some(done) = change(&mut queue, Utc::now()) else { return Ok(None) };
            if self.swap(key, read.as_ref(), &queue, limit).await? {
                return Ok(Some(done));
            }
            // Spread the callers that collided.
            let jitter = u64::from(uuid::Uuid::new_v4().as_bytes()[0] % 8);
            tokio::time::sleep(Duration::from_millis(jitter * u64::from(attempt.min(5)))).await;
        }
        Err(Error::Unavailable(format!("{}: too many callers at once, try again", what(key))))
    }
}

#[async_trait]
impl LeaseStore for MongoLeaseStore {
    async fn acquire(&self, key: &str, holder: &str, slots: u32, ttl: Duration, since: DateTime<Utc>) -> Result<bool> {
        let request = Request { holder, slots, ttl, since };
        let acquired = self.change(key, Some(slots), |queue, now| Some(queue.acquire(&request, now))).await?;
        Ok(acquired.unwrap_or_default())
    }

    async fn renew(&self, key: &str, holder: &str, ttl: Duration) -> Result<bool> {
        let now = Utc::now();
        let held = doc! {
            "_id": key,
            "holders": {"$elemMatch": {"id": holder, "expires_at": {"$gte": date_from(now)}}},
        };
        let update = doc! {"$set": {
            "holders.$.expires_at": date_from(expiry(now, ttl)),
            "holders.$.heartbeat_at": date_from(now),
            "updated_at": date_from(now),
        }};
        let result = self.keys.update_one(held, update).await.map_err(fault(&what(key)))?;
        Ok(result.matched_count == 1)
    }

    async fn release(&self, key: &str, holder: &str) -> Result<()> {
        let entry = doc! {"id": holder};
        let update = doc! {"$pull": {"holders": entry.clone(), "queue": entry}};
        self.keys.update_one(doc! {"_id": key}, update).await.map_err(fault(&what(key)))?;
        let idle = doc! {"_id": key, "holders": {"$size": 0}, "queue": {"$size": 0}};
        self.keys.delete_one(idle).await.map_err(fault(&what(key)))?;
        Ok(())
    }

    async fn inspect(&self, key: &str) -> Result<(Vec<Lease>, Vec<Lease>)> {
        Ok(self.live(key).await?.leases(key))
    }

    async fn acquire_over(&self, key: &str, holder: &str, ttl: Duration) -> Result<()> {
        let take = |queue: &mut LeaseQueue, now| {
            queue.acquire_over(holder, ttl, now);
            Some(())
        };
        self.change(key, None, take).await.map(drop)
    }

    async fn annotate(&self, key: &str, holder: &str, details: Object) -> Result<()> {
        let details = encode_details(details)?;
        let annotated =
            self.change(key, None, |queue, now| queue.annotate(holder, &details, now).then_some(())).await?;
        annotated.ok_or_else(|| lease_queue::no_entry(key, holder))
    }

    async fn inspect_detailed(&self, key: &str) -> Result<(Vec<LeaseInfo>, Vec<LeaseInfo>)> {
        Ok(self.live(key).await?.details(key))
    }

    async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let now = Utc::now();
        let live = doc! {
            "_id": {"$regex": format!("^{}", regex::escape(prefix))},
            "$or": [alive("holders", now), alive("queue", now)],
        };
        let found = self.keys.find(live).projection(doc! {"_id": 1}).sort(doc! {"_id": 1}).await;
        let found: Vec<Row> = found.map_err(fault("leases"))?.try_collect().await.map_err(fault("leases"))?;
        Ok(found.iter().filter_map(|row| row.0.get_str("_id").ok()).map(str::to_owned).collect())
    }
}
