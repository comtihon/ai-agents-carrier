use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// A bounded in-memory map whose entries expire. When it is full, the entry
/// closest to its expiry goes first.
#[derive(Debug)]
pub(crate) struct ExpiringMap<K, V> {
    capacity: usize,
    entries: Mutex<HashMap<K, (V, Instant)>>,
}

impl<K: Eq + Hash + Clone, V: Clone> ExpiringMap<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self { capacity, entries: Mutex::default() }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<K, (V, Instant)>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &K) -> Option<V> {
        self.lock().get(key).filter(|(_, until)| Instant::now() < *until).map(|(v, _)| v.clone())
    }

    pub fn insert(&self, key: K, value: V, ttl: Duration) {
        Self::add(&mut self.lock(), self.capacity, key, value, ttl);
    }

    /// Insert unless there is a live entry, which is returned instead.
    pub fn get_or_insert(&self, key: K, value: V, ttl: Duration) -> Option<V> {
        let mut entries = self.lock();
        if let Some((live, _)) = entries.get(&key).filter(|(_, until)| Instant::now() < *until) {
            return Some(live.clone());
        }
        Self::add(&mut entries, self.capacity, key, value, ttl);
        None
    }

    fn add(entries: &mut HashMap<K, (V, Instant)>, capacity: usize, key: K, value: V, ttl: Duration) {
        let now = Instant::now();
        if entries.len() >= capacity && !entries.contains_key(&key) {
            entries.retain(|_, (_, until)| now < *until);
            if entries.len() >= capacity {
                let first = entries.iter().min_by_key(|(_, (_, until))| *until).map(|(k, _)| k.clone());
                first.map(|k| entries.remove(&k));
            }
        }
        entries.insert(key, (value, now + ttl));
    }

    pub fn remove(&self, key: &K) {
        self.lock().remove(key);
    }

    pub fn clear(&self) {
        self.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn entries_expire_and_the_map_is_bounded() {
        let map = ExpiringMap::new(2);
        map.insert("a", 1, SECOND);
        assert_eq!(map.get_or_insert("a", 9, SECOND), Some(1));
        map.insert("b", 2, SECOND * 5);
        map.insert("c", 3, SECOND * 5);
        assert_eq!((map.get(&"a"), map.get(&"b"), map.get(&"c")), (None, Some(2), Some(3)));
        tokio::time::advance(SECOND * 5).await;
        assert_eq!(map.get(&"b"), None);
        assert_eq!(map.get_or_insert("b", 4, SECOND), None);
        assert_eq!(map.get(&"b"), Some(4));
    }
}
