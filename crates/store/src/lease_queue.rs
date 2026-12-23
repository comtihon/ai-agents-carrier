//! The permit and queue rules of [`carrier_core::ports::LeaseStore`] on the
//! stored form of one key, shared by both databases.
//!
//! Entries are kept as documents: other carrier versions add fields (run,
//! step, agent) that must survive.

use std::time::Duration;

use carrier_core::ports::{Lease, LeaseInfo};
use carrier_core::{Error, Object, Result};
use chrono::{DateTime, Utc};
use mongodb::bson::{doc, Bson, Document};

use crate::codec::{date_from, encode_value, to_json};

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LeaseQueue {
    pub holders: Vec<Document>,
    pub waiting: Vec<Document>,
}

/// Fields of an entry with a meaning of their own; all others are details.
const OWN_FIELDS: [&str; 5] = ["id", "acquired_at", "enqueued_at", "heartbeat_at", "expires_at"];

/// The stored form of the details of an entry.
pub(crate) fn encode_details(details: Object) -> Result<Document> {
    if let Some(field) = OWN_FIELDS.iter().find(|field| details.contains_key(**field)) {
        return Err(Error::Invalid(format!("'{field}' cannot be a detail of a lease: the lease itself has it")));
    }
    details.into_iter().map(|(field, value)| Ok((field, encode_value(&value)?))).collect()
}

pub(crate) fn no_entry(key: &str, holder: &str) -> Error {
    Error::NotFound(format!("'{holder}' neither holds a lease on '{key}' nor waits for one"))
}

/// Who asks for a permit, and since when.
pub(crate) struct Request<'a> {
    pub holder: &'a str,
    pub slots: u32,
    pub ttl: Duration,
    pub since: DateTime<Utc>,
}

pub(crate) fn expiry(now: DateTime<Utc>, ttl: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(ttl).ok().and_then(|ttl| now.checked_add_signed(ttl)).unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn id(entry: &Document) -> &str {
    entry.get_str("id").unwrap_or_default()
}

fn date(entry: &Document, field: &str) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(entry.get_datetime(field).ok()?.timestamp_millis())
}

fn expires_at(entry: &Document) -> DateTime<Utc> {
    date(entry, "expires_at").unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Turn the entry of a waiter, or a new one, into a holder's.
fn grant(mut entry: Document, now: DateTime<Utc>, ttl: Duration) -> Document {
    entry.remove("enqueued_at");
    entry.insert("acquired_at", date_from(now));
    refresh(&mut entry, now, ttl);
    entry
}

fn lease(key: &str, entry: &Document) -> Lease {
    Lease { key: key.into(), holder: id(entry).into(), expires_at: expires_at(entry) }
}

fn position(entries: &[Document], holder: &str) -> Option<usize> {
    entries.iter().position(|e| id(e) == holder)
}

pub(crate) fn refresh(entry: &mut Document, now: DateTime<Utc>, ttl: Duration) {
    entry.insert("heartbeat_at", date_from(now));
    entry.insert("expires_at", date_from(expiry(now, ttl)));
}

impl LeaseQueue {
    pub(crate) fn from_document(document: &Document) -> Self {
        let entries = |field| {
            let items = document.get_array(field).map(Vec::as_slice).unwrap_or_default();
            items.iter().filter_map(Bson::as_document).cloned().collect()
        };
        Self { holders: entries("holders"), waiting: entries("queue") }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.holders.is_empty() && self.waiting.is_empty()
    }

    /// Entries of a crashed process end here, so its permit frees itself.
    pub(crate) fn drop_expired(&mut self, now: DateTime<Utc>) {
        self.holders.retain(|e| expires_at(e) >= now);
        self.waiting.retain(|e| expires_at(e) >= now);
    }

    pub(crate) fn acquire(&mut self, request: &Request<'_>, now: DateTime<Utc>) -> bool {
        let Request { holder, slots, ttl, since } = *request;
        self.drop_expired(now);
        if self.refresh_held(holder, ttl, now) {
            return true;
        }
        let place = position(&self.waiting, holder).unwrap_or_else(|| {
            self.waiting.push(doc! {"id": holder, "enqueued_at": date_from(since)});
            self.waiting.len() - 1
        });
        refresh(&mut self.waiting[place], now, ttl);
        self.waiting.sort_by(|a, b| {
            let key = |e: &Document| e.get_datetime("enqueued_at").ok().copied();
            key(a).cmp(&key(b)).then_with(|| id(a).cmp(id(b)))
        });
        let free = (slots as usize).saturating_sub(self.holders.len());
        match position(&self.waiting, holder) {
            Some(place) if place < free => {
                let entry = self.waiting.remove(place);
                self.holders.push(grant(entry, now, ttl));
                true
            }
            _ => false,
        }
    }

    /// Whether `holder` has a permit, which is then renewed.
    fn refresh_held(&mut self, holder: &str, ttl: Duration, now: DateTime<Utc>) -> bool {
        let Some(held) = position(&self.holders, holder) else { return false };
        refresh(&mut self.holders[held], now, ttl);
        self.waiting.retain(|e| id(e) != holder);
        true
    }

    /// Take a permit whatever the limit says.
    pub(crate) fn acquire_over(&mut self, holder: &str, ttl: Duration, now: DateTime<Utc>) {
        self.drop_expired(now);
        if !self.refresh_held(holder, ttl, now) {
            let waiting = position(&self.waiting, holder).map(|place| self.waiting.remove(place));
            self.holders.push(grant(waiting.unwrap_or_else(|| doc! {"id": holder}), now, ttl));
        }
    }

    /// Whether `holder` has a live entry, which then got `details`.
    pub(crate) fn annotate(&mut self, holder: &str, details: &Document, now: DateTime<Utc>) -> bool {
        self.drop_expired(now);
        let mut entries = self.holders.iter_mut().chain(&mut self.waiting);
        let Some(entry) = entries.find(|e| id(e) == holder) else { return false };
        entry.extend(details.clone());
        true
    }

    pub(crate) fn renew(&mut self, holder: &str, ttl: Duration, now: DateTime<Utc>) -> bool {
        match position(&self.holders, holder) {
            Some(held) if expires_at(&self.holders[held]) >= now => {
                refresh(&mut self.holders[held], now, ttl);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn release(&mut self, holder: &str) {
        self.holders.retain(|e| id(e) != holder);
        self.waiting.retain(|e| id(e) != holder);
    }

    pub(crate) fn leases(&self, key: &str) -> (Vec<Lease>, Vec<Lease>) {
        let lease = |e: &Document| lease(key, e);
        (self.holders.iter().map(lease).collect(), self.waiting.iter().map(lease).collect())
    }

    pub(crate) fn details(&self, key: &str) -> (Vec<LeaseInfo>, Vec<LeaseInfo>) {
        let info = |entry: &Document, since: &str| {
            let details = entry.iter().filter(|(field, _)| !OWN_FIELDS.contains(&field.as_str()));
            LeaseInfo {
                lease: lease(key, entry),
                since: date(entry, since).or_else(|| date(entry, "heartbeat_at")).unwrap_or_default(),
                details: details.map(|(field, value)| (field.clone(), to_json(value.clone()))).collect(),
            }
        };
        let holders = self.holders.iter().map(|e| info(e, "acquired_at")).collect();
        (holders, self.waiting.iter().map(|e| info(e, "enqueued_at")).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + second, 0).unwrap()
    }

    fn ask(queue: &mut LeaseQueue, holder: &str, slots: u32, since: i64, now: i64) -> bool {
        queue.acquire(&Request { holder, slots, ttl: Duration::from_secs(10), since: at(since) }, at(now))
    }

    fn names(queue: &LeaseQueue) -> (Vec<&str>, Vec<&str>) {
        (queue.holders.iter().map(id).collect(), queue.waiting.iter().map(id).collect())
    }

    #[test]
    fn serves_waiters_by_the_time_they_queued() {
        let mut queue = LeaseQueue::default();
        assert!(ask(&mut queue, "a", 1, 0, 0));
        assert!(!ask(&mut queue, "late", 1, 5, 6));
        assert!(!ask(&mut queue, "early", 1, 3, 6));
        assert_eq!(names(&queue), (vec!["a"], vec!["early", "late"]));
        queue.release("a");
        assert!(!ask(&mut queue, "late", 1, 5, 7), "a free permit belongs to the first in the queue");
        assert!(ask(&mut queue, "early", 1, 3, 7));
    }

    #[test]
    fn every_free_permit_is_available_to_as_many_waiters() {
        let mut queue = LeaseQueue::default();
        assert!(!ask(&mut queue, "a", 0, 0, 0) && !ask(&mut queue, "b", 0, 1, 1) && !ask(&mut queue, "c", 0, 2, 2));
        assert!(ask(&mut queue, "b", 2, 1, 3), "second in the queue, two free");
        assert!(!ask(&mut queue, "c", 2, 2, 3) && ask(&mut queue, "a", 2, 0, 3));
    }

    #[test]
    fn a_lower_limit_takes_no_permit_away() {
        let mut queue = LeaseQueue::default();
        assert!(ask(&mut queue, "a", 2, 0, 0) && ask(&mut queue, "b", 2, 0, 0));
        assert!(ask(&mut queue, "b", 1, 0, 1), "still held");
        assert!(!ask(&mut queue, "c", 1, 0, 1));
    }

    #[test]
    fn the_dead_leave_after_their_ttl() {
        let mut queue = LeaseQueue::default();
        assert!(ask(&mut queue, "a", 1, 0, 0) && !ask(&mut queue, "dead", 1, 0, 0));
        assert!(!ask(&mut queue, "b", 1, 9, 9) && queue.renew("a", Duration::from_secs(10), at(9)));
        assert!(!ask(&mut queue, "b", 1, 9, 12));
        assert_eq!(names(&queue), (vec!["a"], vec!["b"]));
        assert!(!queue.renew("a", Duration::from_secs(10), at(20)));
        assert!(ask(&mut queue, "b", 1, 9, 20));
    }

    #[test]
    fn a_permit_over_the_limit_counts_against_it() {
        let ttl = Duration::from_secs(10);
        let mut queue = LeaseQueue::default();
        assert!(ask(&mut queue, "a", 1, 0, 0) && !ask(&mut queue, "b", 1, 1, 1) && !ask(&mut queue, "c", 1, 2, 2));
        assert!(queue.annotate("c", &doc! {"run_id": "r"}, at(2)));
        queue.acquire_over("c", ttl, at(3));
        queue.acquire_over("c", ttl, at(4));
        assert_eq!(names(&queue), (vec!["a", "c"], vec!["b"]));
        let (holders, _) = queue.details("k");
        assert_eq!((holders[1].since, &holders[1].details["run_id"]), (at(3), &"r".into()));
        assert_eq!(holders[1].lease.expires_at, at(14));
        queue.release("a");
        assert!(!ask(&mut queue, "b", 1, 1, 5), "c has the only permit now");
        queue.release("c");
        assert!(ask(&mut queue, "b", 1, 1, 5));
    }

    #[test]
    fn details_cannot_change_the_lease() {
        for field in OWN_FIELDS {
            assert!(encode_details(Object::from_iter([(field.to_owned(), 1.into())])).is_err(), "{field}");
        }
    }

    #[test]
    fn keeps_fields_of_other_versions() {
        let entry = doc! {"id": "a", "run_id": "r", "enqueued_at": date_from(at(0)), "expires_at": date_from(at(5))};
        let mut queue = LeaseQueue::from_document(&doc! {"_id": "k", "limit": 1, "holders": [], "queue": [entry]});
        assert!(ask(&mut queue, "a", 1, 0, 1));
        assert_eq!(queue.holders[0].get_str("run_id").unwrap(), "r");
    }
}
