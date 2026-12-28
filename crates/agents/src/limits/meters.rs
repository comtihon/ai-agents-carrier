//! How much of its quota an agent's account has used, as far as its adapter
//! says so on its own during a turn. Carrier never asks for it.
//!
//! ACP has `quota/status_update` for this: a full snapshot of the account's
//! pools, each with meters. Older versions of claude-agent-acp only pass on
//! Claude Code's `rate_limit_event`, as `usage_update._meta["_claude/rateLimit"]`.
//! Of either only percentages, windows and times are kept: no balances and
//! nothing that names the account.

use std::collections::BTreeMap;

use carrier_core::Value;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::text::clip;

const MAX_METERS: usize = 12;
/// How long a meter that does not say when it resets is shown.
const WITHOUT_RESET: TimeDelta = TimeDelta::hours(24);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterStatus {
    Ok,
    Warning,
    Exceeded,
}

/// One window of an account's quota when it was last heard of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaMeter {
    pub id: String,
    pub label: String,
    /// 0-100, or more when the provider allows it. `None`: only the reset is known.
    #[serde(default)]
    pub used_percent: Option<f64>,
    /// ISO 8601, such as `PT5H`.
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub status: Option<MeterStatus>,
    pub seen_at: DateTime<Utc>,
}

impl QuotaMeter {
    /// Once its window was reset it says nothing about the new one.
    pub fn is_current(&self, now: DateTime<Utc>) -> bool {
        self.resets_at.unwrap_or(self.seen_at + WITHOUT_RESET) > now
    }
}

/// What the agent of a session said so far.
#[derive(Debug, Default)]
pub struct Meters {
    known: BTreeMap<String, QuotaMeter>,
    order: Vec<String>,
    /// Snapshots have everything the older form has.
    has_snapshots: bool,
}

fn percent(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then(|| (value * 10.0).round() / 10.0)
}

fn named(value: &Value) -> Option<&str> {
    // An address could only be that of an account.
    value.as_str().map(str::trim).filter(|s| !s.is_empty() && !s.contains('@')).map(|s| clip(s, 60))
}

fn unix(value: &Value) -> Option<DateTime<Utc>> {
    value.as_f64().filter(|v| *v > 0.0).and_then(|v| DateTime::from_timestamp(v as i64, 0))
}

impl Meters {
    pub fn list(&self) -> Vec<QuotaMeter> {
        self.order.iter().filter_map(|id| self.known.get(id)).cloned().collect()
    }

    fn put(&mut self, meter: QuotaMeter) {
        if !self.known.contains_key(&meter.id) {
            if self.order.len() >= MAX_METERS {
                return;
            }
            self.order.push(meter.id.clone());
        }
        self.known.insert(meter.id.clone(), meter);
    }

    /// ACP's `quota/status_update`; replaces what was known.
    pub fn snapshot(&mut self, params: &Value, now: DateTime<Utc>) {
        let Some(pools) = params["pools"].as_array() else { return };
        *self = Self { has_snapshots: true, ..Self::default() };
        for pool in pools {
            let Some(pool_id) = named(&pool["poolId"]) else { continue };
            for meter in pool["meters"].as_array().into_iter().flatten() {
                let Some(meter_id) = named(&meter["meterId"]) else { continue };
                // Money and credits are the business of the account's owner.
                if !meter["unit"].is_null() {
                    continue;
                }
                let resets_at = meter["resetsAt"].as_str().and_then(|at| DateTime::parse_from_rfc3339(at).ok());
                let used_percent = meter["usedPercent"].as_f64().and_then(percent);
                if used_percent.is_none() && resets_at.is_none() {
                    continue;
                }
                let label = named(&meter["label"]).unwrap_or(meter_id);
                let label = match named(&pool["label"]).filter(|_| !matches!(pool_id, "plan" | "codex")) {
                    Some(pool) => format!("{pool}: {label}"),
                    None => label.to_owned(),
                };
                self.put(QuotaMeter {
                    id: format!("{pool_id}/{meter_id}"),
                    label,
                    used_percent,
                    window: named(&meter["window"]).map(|w| clip(w, 16).to_owned()),
                    resets_at: resets_at.map(|at| at.with_timezone(&Utc)),
                    status: match meter["status"].as_str() {
                        Some("ok") => Some(MeterStatus::Ok),
                        Some("warning") => Some(MeterStatus::Warning),
                        Some("exceeded") => Some(MeterStatus::Exceeded),
                        _ => None,
                    },
                    seen_at: now,
                });
            }
        }
    }

    /// Claude Code's `rate_limit_event`. It names the window that limits the
    /// account now, mostly without its usage; since 2.1.341 `unifiedWindows`
    /// has the usage of every window.
    pub fn claude_event(&mut self, info: &Value, now: DateTime<Utc>) {
        if self.has_snapshots {
            return;
        }
        for (window, said) in info["unifiedWindows"].as_object().into_iter().flatten() {
            self.claude_window(window, said, now);
        }
        if let Some(window) = info["rateLimitType"].as_str() {
            self.claude_window(window, info, now);
        }
    }

    fn claude_window(&mut self, name: &str, said: &Value, now: DateTime<Utc>) {
        let (label, window) = match name {
            "five_hour" => ("5-hour limit", "PT5H"),
            "seven_day" => ("Weekly limit", "P7D"),
            "seven_day_opus" => ("Opus weekly limit", "P7D"),
            "seven_day_sonnet" => ("Sonnet weekly limit", "P7D"),
            _ => return,
        };
        let id = format!("plan/{name}");
        let resets_at = unix(&said["resetsAt"]);
        // The usage is a fraction here. An event without it does not take back
        // what an earlier one said about the same window.
        let used = said["utilization"].as_f64().and_then(|part| percent(part * 100.0));
        let earlier = self.known.get(&id).filter(|m| m.resets_at == resets_at).and_then(|m| m.used_percent);
        let used_percent = used.or(earlier);
        if used_percent.is_none() && resets_at.is_none() {
            return;
        }
        self.put(QuotaMeter {
            id,
            label: label.into(),
            used_percent,
            window: Some(window.into()),
            resets_at,
            status: match said["status"].as_str() {
                Some("allowed") => Some(MeterStatus::Ok),
                Some("allowed_warning") => Some(MeterStatus::Warning),
                Some("rejected") => Some(MeterStatus::Exceeded),
                _ => None,
            },
            seen_at: now,
        });
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn brief(meters: &Meters) -> Vec<(String, Option<f64>, Option<MeterStatus>)> {
        meters.list().into_iter().map(|m| (m.label, m.used_percent, m.status)).collect()
    }

    #[test]
    fn a_snapshot_replaces_what_was_known() {
        let now = at("2026-12-28T15:00:00Z");
        let mut meters = Meters::default();
        meters.claude_event(&json!({"rateLimitType": "seven_day", "utilization": 0.5, "status": "allowed"}), now);
        let snapshot = json!({"pools": [
            {"poolId": "plan", "label": "Plan usage", "url": "https://x", "meters": [
                {"meterId": "five_hour", "label": "5-hour limit", "usedPercent": 62.04, "window": "PT5H",
                 "resetsAt": "2026-12-28T18:00:00Z", "status": "ok"},
                {"meterId": "nothing", "label": "Nothing known"},
            ]},
            {"poolId": "seven_day_opus", "label": "Opus weekly", "description": "of ann@example.com", "meters": [
                {"meterId": "seven_day", "label": "ann@example.com", "usedPercent": 100, "status": "exceeded"},
            ]},
            {"poolId": "credits", "label": "Credits", "meters": [
                {"meterId": "balance", "unit": "credits", "remaining": 12},
                {"meterId": "spend_cap", "unit": "USD", "used": 3, "resetsAt": "2027-01-01T00:00:00Z"},
            ]},
        ]});
        meters.snapshot(&snapshot, now);
        let expected = [
            ("5-hour limit".to_owned(), Some(62.0), Some(MeterStatus::Ok)),
            ("Opus weekly: seven_day".to_owned(), Some(100.0), Some(MeterStatus::Exceeded)),
        ];
        assert_eq!(brief(&meters), expected);
        let first = &meters.list()[0];
        assert_eq!((first.id.as_str(), first.window.as_deref()), ("plan/five_hour", Some("PT5H")));
        assert!(first.is_current(now) && !first.is_current(at("2026-12-28T18:00:00Z")));
        assert!(!meters.list()[1].is_current(now + TimeDelta::hours(25)));
        // The same adapter also sends the older form, which knows less.
        meters.claude_event(&json!({"rateLimitType": "five_hour", "status": "allowed", "resetsAt": 1}), now);
        assert_eq!(brief(&meters), expected);
        meters.snapshot(&json!({"pools": []}), now);
        assert!(meters.list().is_empty());
    }

    #[test]
    fn claude_events_add_up() {
        let now = at("2026-12-28T15:00:00Z");
        let mut meters = Meters::default();
        let reset = at("2026-12-28T18:00:00Z").timestamp();
        // Mostly there is no more than this.
        let allowed =
            json!({"status": "allowed", "resetsAt": reset, "rateLimitType": "five_hour", "overageStatus": "rejected"});
        meters.claude_event(&allowed, now);
        assert_eq!(brief(&meters), [("5-hour limit".to_owned(), None, Some(MeterStatus::Ok))]);
        let warning =
            json!({"status": "allowed_warning", "resetsAt": reset, "rateLimitType": "five_hour", "utilization": 0.9});
        meters.claude_event(&warning, now);
        meters.claude_event(&allowed, now);
        assert_eq!(brief(&meters), [("5-hour limit".to_owned(), Some(90.0), Some(MeterStatus::Ok))]);
        let windows = json!({"status": "allowed", "resetsAt": reset, "rateLimitType": "five_hour", "unifiedWindows": {
            "five_hour": {"utilization": 0.93, "resetsAt": reset, "status": "allowed"},
            "seven_day": {"utilization": 0.17},
            "of_the_future": {"utilization": 0.1},
        }});
        meters.claude_event(&windows, now);
        let ok = Some(MeterStatus::Ok);
        assert_eq!(
            brief(&meters),
            [("5-hour limit".to_owned(), Some(93.0), ok), ("Weekly limit".to_owned(), Some(17.0), None)]
        );
        // The next window starts at an unknown usage.
        meters
            .claude_event(&json!({"status": "allowed", "resetsAt": reset + 18000, "rateLimitType": "five_hour"}), now);
        assert_eq!(brief(&meters)[0].1, None);
    }
}
