use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{BlobStore, ByteStream, SignedMethod};
use carrier_core::Result;
use chrono::{DateTime, Utc};
use futures::{stream, StreamExt, TryStreamExt};

use super::{lock, Shared};
use crate::blob::{check_delete_prefix, check_key, check_prefix, gone};

struct Object {
    content: Vec<u8>,
    written: DateTime<Utc>,
    pinned_until: Option<DateTime<Utc>>,
}

/// Objects of one process.
#[derive(Clone, Default)]
pub struct MemoryBlobStore {
    objects: Shared<BTreeMap<String, Object>>,
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)> {
        check_key(key)?;
        let content = content.try_concat().await?;
        let size = content.len() as u64;
        lock(&self.objects).insert(key.to_owned(), Object { content, written: Utc::now(), pinned_until: None });
        Ok((format!("memory:///{key}"), size))
    }

    async fn read(&self, key: &str) -> Result<ByteStream> {
        check_key(key)?;
        let content = lock(&self.objects).get(key).map(|object| object.content.clone()).ok_or_else(|| gone(key))?;
        Ok(stream::iter([Ok(content)]).boxed())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        check_prefix(prefix)?;
        let objects = lock(&self.objects);
        let found = objects.iter().filter(|(key, _)| key.starts_with(prefix));
        Ok(found.map(|(key, object)| (key.clone(), object.content.len() as u64)).collect())
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        check_delete_prefix(prefix)?;
        lock(&self.objects).retain(|key, _| !key.starts_with(prefix));
        Ok(())
    }

    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64> {
        check_prefix(prefix)?;
        let mut objects = lock(&self.objects);
        let count = objects.len();
        let now = Utc::now();
        objects.retain(|key, object| {
            let pinned = object.pinned_until.is_some_and(|until| until > now);
            !key.starts_with(prefix) || object.written >= before || pinned
        });
        Ok((count - objects.len()) as u64)
    }

    async fn pin(&self, key: &str, until: DateTime<Utc>) -> Result<()> {
        check_key(key)?;
        lock(&self.objects).get_mut(key).ok_or_else(|| gone(key))?.pinned_until = Some(until);
        Ok(())
    }

    async fn signed_url(&self, key: &str, _: SignedMethod, _: Duration, _: Option<&str>) -> Result<Option<String>> {
        check_key(key).map(|()| None)
    }
}
