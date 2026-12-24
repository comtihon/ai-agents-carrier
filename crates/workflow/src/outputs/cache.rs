use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct Inner {
    files: HashMap<String, (Arc<str>, u64)>,
    bytes: usize,
    /// Goes up with every use; the smallest is the least recently used.
    clock: u64,
}

/// Recently used output files, bounded by size: the steps of a long run read
/// the same outputs over and over.
pub(super) struct FileCache {
    inner: Mutex<Inner>,
    limit: usize,
}

impl FileCache {
    pub(super) fn new(limit: usize) -> Self {
        Self { inner: Mutex::default(), limit }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn get(&self, key: &str) -> Option<Arc<str>> {
        let mut inner = self.lock();
        inner.clock += 1;
        let now = inner.clock;
        let (file, used) = inner.files.get_mut(key)?;
        *used = now;
        Some(Arc::clone(file))
    }

    pub(super) fn put(&self, key: &str, file: Arc<str>) {
        let mut inner = self.lock();
        if let Some((old, _)) = inner.files.remove(key) {
            inner.bytes -= old.len();
        }
        if file.len() > self.limit {
            return;
        }
        inner.clock += 1;
        inner.bytes += file.len();
        let entry = (file, inner.clock);
        inner.files.insert(key.to_owned(), entry);
        while inner.bytes > self.limit {
            let oldest = inner.files.iter().min_by_key(|(_, (_, used))| *used).map(|(key, _)| key.clone());
            let Some((file, _)) = oldest.and_then(|key| inner.files.remove(&key)) else { break };
            inner.bytes -= file.len();
        }
    }
}
