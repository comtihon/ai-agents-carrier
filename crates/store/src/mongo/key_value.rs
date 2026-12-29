use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Result, Value};
use chrono::Utc;
use futures::TryStreamExt;
use mongodb::bson::{doc, Bson, Document};
use mongodb::Collection;

use super::error::{duplicate_key, fault};
use super::row::Row;
use super::MongoStore;
use crate::codec::{date_from, encode_value, to_json};
use crate::key_value::{entry_id, Space};
use crate::lease_queue::expiry;

/// Small values, one document each. The TTL index removes expired ones about
/// once a minute, so every read checks the expiry itself.
#[derive(Clone)]
pub struct MongoKeyValueStore {
    entries: Collection<Row>,
    space: Space,
}

impl MongoKeyValueStore {
    pub(super) fn new(store: &MongoStore, space: Space) -> Self {
        Self { entries: store.collection(space.collection()), space }
    }

    /// Matches the live entry. The namespace is compared as well as the id, so
    /// that `a::b` + `c` never reads `a` + `b::c`.
    fn live(&self, namespace: &str, key: &str) -> Document {
        doc! {
            "_id": entry_id(namespace, key),
            self.space.namespace_field(): namespace,
            "$or": [{"expires_at": null}, {"expires_at": {"$gt": date_from(Utc::now())}}],
        }
    }

    fn what(namespace: &str, key: &str) -> String {
        format!("storage entry '{key}' of '{namespace}'")
    }

    fn fields(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<Document> {
        let value = encode_value(&self.space.admit(namespace, key, value)?)
            .map_err(|e| Error::Invalid(format!("{}: {e}", Self::what(namespace, key))))?;
        let now = Utc::now();
        Ok(doc! {
            self.space.namespace_field(): namespace,
            "key": key,
            "value": value,
            "expires_at": ttl.map(|ttl| Bson::DateTime(date_from(expiry(now, ttl)))),
            "updated_at": date_from(now),
        })
    }
}

fn value_of(mut row: Row) -> Value {
    row.0.remove("value").map_or(Value::Null, to_json)
}

#[async_trait]
impl KeyValueStore for MongoKeyValueStore {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let found = self.entries.find_one(self.live(namespace, key)).await;
        Ok(found.map_err(fault(&Self::what(namespace, key)))?.map(value_of))
    }

    async fn set(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<()> {
        let what = Self::what(namespace, key);
        let id = doc! {"_id": entry_id(namespace, key), self.space.namespace_field(): namespace};
        let update = doc! {
            "$set": self.fields(namespace, key, value, ttl)?,
            "$setOnInsert": {"created_at": date_from(Utc::now())},
        };
        let write = || self.entries.update_one(id.clone(), update.clone()).upsert(true);
        let result = match write().await {
            // Two first writes raced on the insert; the entry exists now.
            Err(e) if duplicate_key(&e).is_some() => write().await,
            result => result,
        };
        match result {
            Ok(_) => Ok(()),
            Err(e) if duplicate_key(&e).is_some() => {
                Err(Error::Conflict(format!("{what}: another namespace uses the same id; rename the key")))
            }
            Err(e) => Err(fault(&what)(e)),
        }
    }

    async fn set_once(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<bool> {
        let what = Self::what(namespace, key);
        let mut document = self.fields(namespace, key, value, ttl)?;
        document.insert("_id", entry_id(namespace, key));
        document.insert("created_at", date_from(Utc::now()));
        let document = Row(document);
        match self.entries.insert_one(&document).await {
            Ok(_) => return Ok(true),
            Err(e) if duplicate_key(&e).is_some() => {}
            Err(e) => return Err(fault(&what)(e)),
        }
        // Taken, or expired and not removed yet: then exactly one caller
        // replaces it, since the replacement no longer matches.
        let expired = doc! {
            "_id": entry_id(namespace, key),
            self.space.namespace_field(): namespace,
            "expires_at": {"$lte": date_from(Utc::now())},
        };
        let result = self.entries.replace_one(expired, document).await.map_err(fault(&what))?;
        Ok(result.matched_count == 1)
    }

    async fn take(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let found = self.entries.find_one_and_delete(self.live(namespace, key)).await;
        Ok(found.map_err(fault(&Self::what(namespace, key)))?.map(value_of))
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool> {
        Ok(self.take(namespace, key).await?.is_some())
    }

    async fn keys(&self, namespace: &str) -> Result<Vec<String>> {
        let filter = doc! {
            self.space.namespace_field(): namespace,
            "$or": [{"expires_at": null}, {"expires_at": {"$gt": date_from(Utc::now())}}],
        };
        let what = format!("storage keys of '{namespace}'");
        let cursor = self.entries.find(filter).projection(doc! {"key": 1}).sort(doc! {"key": 1}).await;
        let rows: Vec<Row> = cursor.map_err(fault(&what))?.try_collect().await.map_err(fault(&what))?;
        Ok(rows.iter().filter_map(|row| row.0.get_str("key").ok()).map(str::to_owned).collect())
    }
}
