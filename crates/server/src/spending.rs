//! What people spend on language models outside of runs, for the usage ledger.

use carrier_core::model::Caller;
use carrier_core::ports::{Usage, UsageCount, UsageKey, UsageKind, UsageRecord};

/// Of `caller` and their team. It belongs to no workflow.
pub(crate) fn key(caller: &Caller, kind: UsageKind) -> UsageKey {
    let subject = caller.subject();
    UsageKey {
        kind,
        user_id: subject.map(|s| s.id.clone()).filter(|id| !id.is_empty()),
        team_id: subject.and_then(|s| Some(s.team.as_ref()?.0.clone())),
        ..UsageKey::default()
    }
}

/// One answer of a model.
pub(crate) fn answered(caller: &Caller, kind: UsageKind, used: &Usage) -> UsageRecord {
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let tokens = UsageCount {
        input_tokens: count(used.input_tokens + used.cache_read_tokens + used.cache_write_tokens),
        cached_input_tokens: count(used.cache_read_tokens),
        output_tokens: count(used.output_tokens),
        ..UsageCount::once()
    };
    UsageRecord::now(key(caller, kind), tokens)
}
