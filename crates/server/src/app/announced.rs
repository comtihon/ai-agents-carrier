use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::Document;
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Object, Result, Value};
use tokio::sync::broadcast;

/// Changes a slow listener may be behind before it has to look at everything
/// again.
const BACKLOG: usize = 1024;

/// A repository that tells the id of whatever is written or deleted through
/// it. Many paths store a workflow (the API, tools, repositories, default
/// workflows), and none of them has to think of who follows workflows.
pub struct Announced<T: Document> {
    stored: Arc<dyn Repository<T>>,
    changes: broadcast::Sender<String>,
}

impl<T: Document> Announced<T> {
    pub fn new(stored: Arc<dyn Repository<T>>) -> (Self, broadcast::Sender<String>) {
        let changes = broadcast::Sender::new(BACKLOG);
        (Self { stored, changes: changes.clone() }, changes)
    }

    fn tell(&self, id: &str) {
        // Nobody listening is fine.
        let _ = self.changes.send(id.to_owned());
    }
}

#[async_trait]
impl<T: Document> Repository<T> for Announced<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        self.stored.get(id).await
    }

    async fn list(&self) -> Result<Vec<T>> {
        self.stored.list().await
    }

    async fn list_all(&self) -> Result<Vec<T>> {
        self.stored.list_all().await
    }

    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        self.stored.find(filter).await
    }

    async fn insert(&self, item: &T) -> Result<()> {
        self.stored.insert(item).await?;
        self.tell(item.id());
        Ok(())
    }

    async fn put(&self, item: &T) -> Result<()> {
        self.stored.put(item).await?;
        self.tell(item.id());
        Ok(())
    }

    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        let replaced = self.stored.replace_if(item, field, expected).await?;
        if replaced {
            self.tell(item.id());
        }
        Ok(replaced)
    }

    async fn delete(&self, id: &str) -> Result<bool> {
        let existed = self.stored.delete(id).await?;
        if existed {
            self.tell(id);
        }
        Ok(existed)
    }

    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        self.stored.get_versioned(id).await
    }

    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        let replaced = self.stored.replace_version(item, version).await?;
        if replaced {
            self.tell(item.id());
        }
        Ok(replaced)
    }

    async fn place(&self) -> Result<Option<String>> {
        self.stored.place().await
    }
}
