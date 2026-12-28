use std::sync::LazyLock;

use carrier_core::json;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::text::pattern;

/// A persistent volume the pods of a run share (`pvc_*` of the step).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub mount_point: String,
    /// The claim; `None` or an invalid name = one named after the run.
    #[serde(default)]
    pub name: Option<String>,
    /// How long it is kept: `30m`, `1h`, `7d`.
    #[serde(default)]
    pub ttl: Option<String>,
}

static CLAIM_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z0-9]([a-z0-9-]{0,251}[a-z0-9])?$"));

impl Volume {
    pub(super) fn claim(&self, run_id: &str) -> String {
        match self.name.as_deref() {
            Some(name) if CLAIM_NAME.is_match(name) => name.to_owned(),
            _ => format!("pvc-{}", crate::text::clip(run_id, 12)),
        }
    }

    /// One hour unless a valid time says otherwise.
    pub(super) fn lifetime(&self) -> chrono::Duration {
        let text = self.ttl.as_deref().unwrap_or_default().trim().to_lowercase();
        let parsed = text.char_indices().next_back().and_then(|(at, unit)| {
            let count: i64 = text[..at].parse().ok()?;
            match unit {
                'd' => chrono::Duration::try_days(count),
                'h' => chrono::Duration::try_hours(count),
                'm' => chrono::Duration::try_minutes(count),
                _ => None,
            }
        });
        parsed.unwrap_or(chrono::Duration::hours(1))
    }

    /// Helm arguments that mount it.
    pub(super) fn values(&self, claim: &str) -> [String; 2] {
        let volumes = json!([{ "name": "pvc-vol", "persistentVolumeClaim": { "claimName": claim } }]);
        let mounts = json!([{ "name": "pvc-vol", "mountPath": self.mount_point }]);
        [format!("volumes={volumes}"), format!("volumeMounts={mounts}")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_lifetimes() {
        let volume = |name: &str, ttl: &str| Volume {
            mount_point: "/data".into(),
            name: Some(name.into()),
            ttl: Some(ttl.into()),
        };
        for (name, claim) in [("cache", "cache"), ("Bad_Name", "pvc-0123456789ab"), ("-x", "pvc-0123456789ab")] {
            assert_eq!(volume(name, "").claim("0123456789abcdef"), claim);
        }
        for (ttl, minutes) in [("30m", 30), ("2h", 120), ("7D", 10080), ("", 60), ("soon", 60), ("5", 60), ("é", 60)] {
            assert_eq!(volume("a", ttl).lifetime().num_minutes(), minutes, "{ttl}");
        }
    }
}
