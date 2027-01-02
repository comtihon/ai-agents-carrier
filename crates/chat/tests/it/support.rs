use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_chat::{
    AgentChoice, Author, Chat, ChatStores, Delivery, EntryKind, Frame, NewItem, NewSession, OpId, PermissionOption,
    Person, PlanOp, ToolCall, ToolKind, ToolStatus,
};
use carrier_core::model::{Document, Visibility};
use carrier_core::ports::{BlobStore, ByteStream, Repository, Versioned};
use carrier_core::{Error, Object, Result, Value};
use carrier_store::memory::MemoryBlobStore;
use carrier_store::Store;
use chrono::{DateTime, Utc};
use futures::{stream, StreamExt, TryStreamExt};

/// What happens to the documents of a world.
pub struct Traffic {
    reads: Mutex<BTreeMap<&'static str, usize>>,
    /// Writes until the process "dies": from then on every one fails.
    writes_left: AtomicUsize,
    /// The write it dies at is done, but its answer is lost.
    last_one_lands: AtomicBool,
    blob_bytes: AtomicU64,
}

impl Traffic {
    /// Reads of `T` since the last call.
    pub fn reads<T: Document>(&self) -> usize {
        self.reads.lock().unwrap().remove(T::COLLECTION).unwrap_or_default()
    }

    /// Written to and read from blobs so far.
    pub fn blob_bytes(&self) -> u64 {
        self.blob_bytes.load(Ordering::SeqCst)
    }

    pub fn die_after(&self, writes: usize, last_one_lands: bool) {
        self.writes_left.store(writes, Ordering::SeqCst);
        self.last_one_lands.store(last_one_lands, Ordering::SeqCst);
    }

    pub fn revive(&self) {
        self.die_after(usize::MAX, false);
    }

    fn read<T: Document>(&self) {
        *self.reads.lock().unwrap().entry(T::COLLECTION).or_default() += 1;
    }

    async fn write<R>(&self, write: impl std::future::Future<Output = Result<R>>) -> Result<R> {
        let died = || Error::Unavailable("the process died".into());
        match self.writes_left.load(Ordering::SeqCst) {
            0 => {
                if self.last_one_lands.swap(false, Ordering::SeqCst) {
                    write.await?;
                }
                Err(died())
            }
            left => {
                self.writes_left.store(left - 1, Ordering::SeqCst);
                write.await
            }
        }
    }
}

struct Watched<T> {
    inner: Arc<dyn Repository<T>>,
    traffic: Arc<Traffic>,
}

#[async_trait]
impl<T: Document> Repository<T> for Watched<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        self.traffic.read::<T>();
        self.inner.get(id).await
    }
    async fn list(&self) -> Result<Vec<T>> {
        self.inner.list().await
    }
    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        self.inner.find(filter).await
    }
    async fn insert(&self, item: &T) -> Result<()> {
        self.traffic.write(self.inner.insert(item)).await
    }
    async fn put(&self, item: &T) -> Result<()> {
        self.traffic.write(self.inner.put(item)).await
    }
    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        self.traffic.write(self.inner.replace_if(item, field, expected)).await
    }
    async fn delete(&self, id: &str) -> Result<bool> {
        self.traffic.write(self.inner.delete(id)).await
    }
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        self.traffic.read::<T>();
        let found = self.inner.get_versioned(id).await;
        // Let the others go on between reading and writing.
        tokio::task::yield_now().await;
        found
    }
    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        self.traffic.write(self.inner.replace_version(item, version)).await
    }
}

struct WatchedBlobs {
    inner: MemoryBlobStore,
    traffic: Arc<Traffic>,
}

#[async_trait]
impl BlobStore for WatchedBlobs {
    async fn write(&self, key: &str, content: ByteStream) -> Result<(String, u64)> {
        let written = self.inner.write(key, content).await?;
        self.traffic.blob_bytes.fetch_add(written.1, Ordering::SeqCst);
        Ok(written)
    }
    async fn read(&self, key: &str) -> Result<ByteStream> {
        let content = self.inner.read(key).await?.try_concat().await?;
        self.traffic.blob_bytes.fetch_add(content.len() as u64, Ordering::SeqCst);
        Ok(stream::iter([Ok(content)]).boxed())
    }
    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.inner.list(prefix).await
    }
    async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        self.inner.delete_prefix(prefix).await
    }
    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64> {
        self.inner.delete_older(prefix, before).await
    }
}

pub struct World {
    pub store: Store,
    pub blobs: MemoryBlobStore,
    pub stores: ChatStores,
    pub traffic: Arc<Traffic>,
}

pub fn world() -> World {
    let store = Store::memory();
    let blobs = MemoryBlobStore::default();
    let traffic = Arc::new(Traffic {
        reads: Mutex::default(),
        writes_left: AtomicUsize::new(usize::MAX),
        last_one_lands: AtomicBool::new(false),
        blob_bytes: AtomicU64::new(0),
    });
    fn watched<T: Document>(store: &Store, traffic: &Arc<Traffic>) -> Arc<dyn Repository<T>> {
        Arc::new(Watched { inner: store.repository(), traffic: Arc::clone(traffic) })
    }
    let stores = ChatStores {
        sessions: watched(&store, &traffic),
        plans: watched(&store, &traffic),
        pages: watched(&store, &traffic),
        blobs: Arc::new(WatchedBlobs { inner: blobs.clone(), traffic: Arc::clone(&traffic) }),
    };
    World { store, blobs, stores, traffic }
}

impl World {
    pub async fn chat(&self) -> Chat {
        let agent = AgentChoice { id: "claude".into(), model: None, effort: None };
        let (title, goal) = ("Start-up".into(), "Start faster".into());
        let new = NewSession {
            owner: "user:anna".into(),
            owner_name: None,
            visibility: Visibility::Private,
            team_id: None,
            title,
            goal,
            project: None,
            agent: Some(agent),
        };
        Chat::create(self.stores.clone(), new).await.unwrap()
    }

    /// The same session in another process.
    pub async fn reopen(&self, chat: &Chat) -> Chat {
        Chat::open(self.stores.clone(), chat.id()).await.unwrap()
    }
}

pub fn anna() -> Author {
    Author::User("anna".into())
}

pub fn person(id: &str) -> Person {
    Person { id: id.into(), name: id.into() }
}

pub fn op(id: impl std::fmt::Display) -> OpId {
    OpId::parse(&id.to_string()).unwrap()
}

pub fn says(text: impl Into<String>) -> EntryKind {
    EntryKind::User { text: text.into(), attachments: Vec::new(), delivery: Delivery::Queued, author: None }
}

pub fn writes(text: &str) -> EntryKind {
    EntryKind::Agent { text: text.into(), is_open: true }
}

pub fn runs(title: &str) -> EntryKind {
    EntryKind::Tool(ToolCall {
        title: title.into(),
        tool_kind: ToolKind::Execute,
        status: ToolStatus::Pending,
        input: title.into(),
        output: String::new(),
        diff_files: Vec::new(),
    })
}

pub fn asks(title: &str) -> EntryKind {
    let option = |id: &str| PermissionOption { id: id.into(), name: id.into(), kind: format!("{id}_once") };
    let options = vec![option("allow"), option("reject")];
    EntryKind::Permission { title: title.into(), options, answer: None, answered_by: None }
}

pub fn inserts(number: u64, inserts: Vec<EntryKind>) -> Frame {
    Frame { number, inserts, ..Frame::default() }
}

pub fn begin(title: &str) -> PlanOp {
    PlanOp::Add(NewItem { title: title.into(), status: carrier_chat::ItemStatus::InProgress, ..NewItem::default() })
}
