//! Files of agents with an S3 addon, from a bucket of a fake Cloud Storage.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::Run;
use carrier_core::{json, Result, Value};
use carrier_net::gcp::{AccessTokens, AdcConfig, GcpClient};
use carrier_net::test_keys;
use carrier_net::test_server::TestServer;
use carrier_server::app::{Foundation, Google};
use carrier_server::plugins::agents::AgentsPlugin;
use carrier_server::plugins::Links;

use crate::support::Api;

struct Token;

#[async_trait]
impl AccessTokens for Token {
    async fn token(&self, _: &[&str]) -> Result<String> {
        Ok("ya29.unit-test".into())
    }
}

/// One page per file. The bucket `closed` is somebody else's.
fn storage(request: &str) -> (u16, Value) {
    let line = request.lines().next().unwrap();
    if line.contains("/b/closed/") {
        return (403, json!({ "error": { "message": "sa@p.iam does not have storage.objects.list access" } }));
    }
    let object = |name: &str| json!({ "name": name, "size": "12", "updated": "2026-01-02T03:04:05Z" });
    if line.contains("pageToken=2") {
        (200, json!({ "items": [object("work/r1/p/b c.txt")] }))
    } else {
        (200, json!({ "items": [object("work/r1/p/a.txt")], "nextPageToken": "2" }))
    }
}

async fn api(server: &TestServer, directory: &tempfile::TempDir) -> Api {
    let key = directory.path().join("key.json");
    let account = json!({
        "type": "service_account", "client_email": "sa@p.iam", "private_key": test_keys::rsa().pem,
        "private_key_id": "k", "token_uri": "http://127.0.0.1:1/",
    });
    std::fs::write(&key, account.to_string()).unwrap();
    let mut foundation = Foundation::memory(&[]).unwrap();
    let tokens: Arc<dyn AccessTokens> = Arc::new(Token);
    let client = GcpClient::new(foundation.trusted.clone(), Arc::clone(&tokens));
    let adc = AdcConfig::from_lookup(|name| {
        (name == "GOOGLE_APPLICATION_CREDENTIALS").then(|| key.to_str().unwrap().to_owned())
    });
    foundation.google = Some(Google { tokens, client, adc });
    let plugin = AgentsPlugin::new(Arc::new(Links::default())).with_storage(&server.url());
    let api = Api::from(foundation, vec![Box::new(plugin)]).await;
    for (id, bucket, path) in
        [("files", "bucket", "work/{workflow_id}/{project_id}/"), ("denied", "closed", "x/"), ("all", "bucket", "")]
    {
        let addon = json!({ "type": "s3", "bucket": bucket, "path": path });
        api.post("/api/v1/agents", json!({ "id": id, "name": id, "addons": [addon] })).await.expect(201);
    }
    let mut run = Run::new("r1", "w", "do it");
    run.state.insert("project_id".into(), json!("p"));
    api.app.services.run_store.create(&run).await.unwrap();
    api
}

#[tokio::test]
async fn files_of_a_run_are_listed_and_downloaded() {
    let (server, directory) = (TestServer::with(storage).await, tempfile::tempdir().unwrap());
    let api = api(&server, &directory).await;
    let listed = api.get("/api/v1/agents/files/s3/files?run_id=r1").await.expect(200);
    assert_eq!((&listed["bucket"], &listed["path"]), (&json!("bucket"), &json!("work/r1/p/")));
    let first = json!({ "name": "a.txt", "path": "work/r1/p/a.txt", "size": 12, "updated": "2026-01-02T03:04:05Z" });
    assert_eq!(listed["files"][0], first);
    assert_eq!(listed["files"][1]["name"], "b c.txt", "the second page is missing");
    let asked = server.requests();
    assert!(asked[0].starts_with("GET /storage/v1/b/bucket/o?prefix=work%2Fr1%2Fp%2F&"), "{}", asked[0]);
    assert!(asked[0].contains("Bearer ya29.unit-test"));

    let path = "/api/v1/agents/files/s3/download?run_id=r1&file_path=";
    let url = api.get(&format!("{path}work/r1/p/b%20c.txt")).await.expect(200);
    assert_eq!(url["expires_in"], 900);
    let url = url["url"].as_str().unwrap();
    assert!(url.starts_with(&format!("{}/bucket/work/r1/p/b%20c.txt?", server.url())), "{url}");
    assert!(url.contains("X-Goog-Signature=") && url.contains("X-Goog-Expires=900"), "{url}");

    api.get(&format!("{path}work/r1/p/none.txt")).await.expect(404);
    let before = server.requests().len();
    api.get(&format!("{path}work/r2/p/a.txt")).await.expect(400);
    api.get("/api/v1/agents/all/s3/download?run_id=r1&file_path=x").await.expect(400);
    let whole = api.get("/api/v1/agents/all/s3/files?run_id=r1").await.expect(200);
    assert_eq!(whole["files"], json!([]), "a whole bucket is shown");
    assert_eq!(server.requests().len(), before);

    let refused = api.get("/api/v1/agents/denied/s3/files?run_id=r1").await.expect(502);
    assert!(refused["detail"].as_str().unwrap().contains("HTTP 403"), "{refused}");
    api.get("/api/v1/agents/files/s3/files?run_id=none").await.expect(404);
}
