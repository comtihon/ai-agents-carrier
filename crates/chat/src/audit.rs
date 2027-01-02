//! One log line for everything a person does in a session that others see or
//! that makes an agent act: who did what where. What they wrote never appears.

use carrier_core::model::Caller;
use carrier_core::{json, Value};

pub(crate) fn audit(caller: &Caller, session: &str, action: &str, details: Value) {
    tracing::info!("chat_audit {}", record(caller, session, action, details));
}

fn record(caller: &Caller, session: &str, action: &str, details: Value) -> Value {
    let mut record = json!({ "action": action, "session": session });
    match caller {
        Caller::User { subject, .. } => {
            record["caller"] = "user".into();
            record["user_id"] = json!(subject.id);
            record["email"] = json!(subject.email);
            record["team_id"] = json!(subject.team.as_ref().map(|(id, _)| id));
        }
        Caller::ApiKey { .. } => record["caller"] = "static_key".into(),
        Caller::System => record["caller"] = "unauthenticated".into(),
    }
    if let (Value::Object(record), Value::Object(details)) = (&mut record, details) {
        record.extend(details);
        record.sort_keys();
    }
    record
}
