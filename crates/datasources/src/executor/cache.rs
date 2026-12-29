use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

use carrier_core::model::DataRef;
use carrier_core::{json, Object, Value};
use carrier_expr::python_str;

use crate::compute::canonical;
use crate::source::Call;
use crate::template::references;

/// Entries above which expired ones are swept.
const SWEEP_ABOVE: usize = 500;

/// References of recent results, in this process.
#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<String, (Instant, DataRef)>>);

/// Identity of a call: the source's own template, or everything its templates
/// resolve to, so results of different inputs never stand in for each other.
pub(super) fn key(call: &Call) -> String {
    let (source, op) = (&call.source, &call.op);
    let inputs = match source.cache.key_template.as_deref().filter(|t| !t.is_empty()) {
        Some(template) => Value::String(python_str(&call.scope.render_text(template))),
        None => {
            let params: Object =
                op.params.iter().filter_map(|p| Some((p.name.clone(), call.scope.param(&p.name)?.clone()))).collect();
            let bound: Object =
                references(op).iter().map(|r| (format!("{}.{}", r.head, r.path), call.scope.resolve(r))).collect();
            json!([params, bound])
        }
    };
    canonical(&json!([source.id, source.updated_at, op.name, inputs, call.limit]))
}

impl Cache {
    pub fn get(&self, key: &str) -> Option<DataRef> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match entries.get(key) {
            Some((expires, _)) if *expires <= Instant::now() => {
                entries.remove(key);
                None
            }
            Some((_, reference)) => Some(reference.clone()),
            None => None,
        }
    }

    pub fn forget(&self, key: &str) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    }

    pub fn put(&self, key: String, reference: DataRef, ttl: Duration) {
        let now = Instant::now();
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(key, (now + ttl, reference));
        if entries.len() > SWEEP_ABOVE {
            entries.retain(|_, (expires, _)| *expires > now);
        }
    }
}
