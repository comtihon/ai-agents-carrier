use carrier_core::interrupt::APPROVAL_HISTORY;
use carrier_core::{json, Object, Value};
use carrier_graph::{Reducer, State};

/// How a step's update enters the state: token counts add up, conversation
/// ids of parallel branches are merged, marker keys are not erased by a
/// `null`, approvals are appended, everything else is overwritten.
pub struct StateReducer;

enum Merge {
    Overwrite,
    KeepLast,
    Fields,
    SumFields,
    Append,
}

fn merge_of(key: &str) -> Merge {
    const SUMMED: [&str; 2] = ["_agent_token_usage_", "_meta_token_usage_"];
    const KEPT: [&str; 2] = ["_slack_", "_meta_llm_"];
    if key == "_judge_token_usage" || SUMMED.iter().any(|p| key.starts_with(p)) {
        Merge::SumFields
    } else if key == "_conv_map" {
        Merge::Fields
    } else if matches!(key, "_approval_case_id" | "error") || KEPT.iter().any(|p| key.starts_with(p)) {
        Merge::KeepLast
    } else if key == APPROVAL_HISTORY {
        Merge::Append
    } else {
        Merge::Overwrite
    }
}

impl Reducer for StateReducer {
    fn merge(&self, state: &mut State, update: State) {
        for (key, new) in update {
            match (merge_of(&key), state.get_mut(&key)) {
                (Merge::KeepLast, Some(_)) if new.is_null() => {}
                (Merge::Fields | Merge::SumFields, Some(_)) if new.is_null() => {}
                (Merge::Fields, Some(Value::Object(old))) if new.is_object() => {
                    if let Value::Object(new) = new {
                        old.extend(new);
                    }
                }
                (Merge::SumFields, Some(Value::Object(old))) if new.is_object() => {
                    if let Value::Object(new) = new {
                        add_fields(old, new);
                    }
                }
                (Merge::Append, Some(Value::Array(old))) if new.is_array() => {
                    if let Value::Array(new) = new {
                        old.extend(new);
                    }
                }
                _ => {
                    state.insert(key, new);
                }
            }
        }
    }
}

fn add_fields(totals: &mut Object, more: Object) {
    for (field, value) in more {
        let sum = match (totals.get(&field), &value) {
            (Some(Value::Number(a)), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
                (Some(a), Some(b)) => json!(a.saturating_add(b)),
                _ => json!(a.as_f64().unwrap_or_default() + b.as_f64().unwrap_or_default()),
            },
            (Some(old), _) if !value.is_number() => old.clone(),
            _ => value,
        };
        totals.insert(field, sum);
    }
}
