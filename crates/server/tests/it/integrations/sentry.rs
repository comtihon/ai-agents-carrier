use carrier_core::{json, Value};

use super::{api, deliver, gated, hex_hmac, runs, save, waiting_runs};
use crate::support::{Api, Reply};

const WEBHOOK: &str = "/api/v1/sentry/webhook";
const SECRET: &str = "sk-unit-test-sentry";
const SENTRY: [(&str, &str); 3] =
    [("SENTRY_ORG", "acme"), ("SENTRY_AUTH_TOKEN", "sk-unit-test-token"), ("SENTRY_CLIENT_SECRET", SECRET)];

async fn send(api: &Api, resource: &str, body: &str) -> Reply {
    let signature = hex_hmac(SECRET, body.as_bytes());
    let headers =
        [("sentry-hook-signature", signature.as_str()), ("sentry-hook-resource", resource), ("request-id", "r-1")];
    deliver(api, WEBHOOK, &headers, body.to_owned()).await
}

fn issue(id: &str) -> Value {
    json!({ "action": "created", "data": { "issue": {
        "id": id, "shortId": "BACKEND-1A", "title": "ZeroDivisionError", "level": "error",
        "project": { "id": "9", "slug": "backend" },
    }}})
}

fn counts(runs: u32, duplicates: u32, unmatched: u32) -> Value {
    json!({ "runs": runs, "duplicates": duplicates, "unmatched": unmatched })
}

#[tokio::test]
async fn an_issue_starts_one_run() {
    let api = api(&SENTRY).await;
    save(&api, gated("fix", Some(json!({ "id": "t", "type": "sentry_trigger" })))).await;
    let body = issue("4711").to_string();
    assert_eq!(send(&api, "issue", &body).await.expect(202), counts(1, 0, 0));
    let started = waiting_runs(&api, "fix").await;
    assert_eq!(started[0]["state"]["trigger_payload"]["short_id"], "BACKEND-1A", "{started:?}");
    assert_eq!(send(&api, "issue", &body).await.expect(202), counts(0, 1, 0));
    assert_eq!(send(&api, "installation", &body).await.expect(202), counts(0, 0, 0));
    assert_eq!(runs(&api, "fix").await.len(), 1);
}

#[tokio::test]
async fn a_delivery_must_be_signed_and_json() {
    let signed = api(&SENTRY).await;
    let refused = json!({ "detail": "Invalid or missing Sentry-Hook-Signature" });
    assert_eq!(deliver(&signed, WEBHOOK, &[], "not json").await.expect(401), refused);
    assert_eq!(deliver(&signed, WEBHOOK, &[("sentry-hook-signature", "00")], "{}").await.expect(401), refused);
    assert_eq!(send(&signed, "issue", "not json").await.expect(400), json!({ "detail": "body is not JSON" }));
    let closed = api(&[]).await;
    let empty = hex_hmac("", b"{}");
    deliver(&closed, WEBHOOK, &[("sentry-hook-signature", &empty)], "{}").await.expect(401);
}

#[tokio::test]
async fn settings_name_the_webhook_and_no_secret() {
    let api = api(&SENTRY).await;
    let shown = api.get("/api/v1/integrations/sentry").await.expect(200).to_string();
    assert!(shown.contains(WEBHOOK), "{shown}");
    assert!(!shown.contains("sk-unit-test"), "{shown}");
}
