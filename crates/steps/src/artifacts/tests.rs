use std::sync::Arc;

use carrier_core::model::Run;
use carrier_core::ports::{RunListener, StreamRetention};
use carrier_core::{json, Error, Value};
use carrier_store::MemoryStore;
use futures::TryStreamExt;

use super::*;
use crate::data::Data;
use crate::testing::{done, FakeStreams};

struct Fixture {
    streams: Arc<FakeStreams>,
    artifacts: Arc<DataArtifacts>,
    step: Data,
}

fn fixture(streams: FakeStreams) -> Fixture {
    let streams = Arc::new(streams);
    let repository = Arc::new(MemoryStore::new().repository());
    let artifacts = Arc::new(DataArtifacts::new(repository, Arc::clone(&streams) as _, StreamRetention::default()));
    Fixture { streams, step: Data::new(Some(Arc::clone(&artifacts))), artifacts }
}

fn run(state: Value) -> Run {
    serde_json::from_value(json!({"id": "run-1", "graph_id": "wf", "status": "completed", "state": state})).unwrap()
}

impl Fixture {
    /// Export `records` in `format` and download the file.
    async fn download(&self, records: Value, format: &str) -> Result<(Download, String), Error> {
        let value = if records.is_array() { self.streams.put(records).await.to_state() } else { records };
        let selection = json!({"selections": [{"name": "rows", "from": "state.rows", "format": format}]});
        assert_eq!(done(&self.step, selection, json!({"rows": value})).await, json!({}));
        let artifact = self.artifacts.list(&run(json!({})), false).await.unwrap().remove(0);
        let Delivery::Stream(mut file) = self.artifacts.deliver(&artifact).await? else { panic!("redirected") };
        let body = std::mem::replace(&mut file.body, Box::pin(futures::stream::empty()));
        let blocks: Vec<Vec<u8>> = body.try_collect().await?;
        Ok((file, String::from_utf8(blocks.concat()).unwrap()))
    }
}

#[tokio::test]
async fn files_come_in_the_format_that_was_asked_for() {
    let rows = json!([{"id": 1, "amount": 10}, {"id": 2, "region": "eu, west"}, {"id": 3, "amount": null}]);
    let lines = "{\"amount\":10,\"id\":1}\n{\"id\":2,\"region\":\"eu, west\"}\n{\"amount\":null,\"id\":3}\n";
    let (file, body) = fixture(FakeStreams::default()).download(rows.clone(), "jsonl").await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(body.lines().next().unwrap()).unwrap(), rows[0]);
    assert_eq!(body.len(), lines.len());
    assert_eq!((file.content_length, file.filename.as_str()), (Some(lines.len() as u64), "rows.jsonl"));

    let (file, body) = fixture(FakeStreams::default()).download(rows.clone(), "json").await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), rows);
    assert_eq!((file.content_length, file.content_type), (None, "application/json"));

    let (_, body) = fixture(FakeStreams::default()).download(rows, "csv").await.unwrap();
    let mut lines = body.lines();
    let mut header: Vec<_> = lines.next().unwrap().split(',').collect();
    header.sort_unstable();
    assert_eq!(header, ["amount", "id", "region"]);
    assert!(body.contains("\"eu, west\"") && body.ends_with("\r\n"));
    assert_eq!(lines.count(), 3);

    let (_, body) = fixture(FakeStreams::default()).download(json!([]), "json").await.unwrap();
    assert_eq!(body, "[]");
    let (file, body) = fixture(FakeStreams::default()).download(json!({"total": 3}), "json").await.unwrap();
    assert_eq!((body.trim(), file.content_length), ("{\"total\":3}", Some(12)));
}

#[tokio::test]
async fn csv_refuses_what_is_not_flat_before_the_first_byte() {
    for (records, part) in [
        (json!([{"id": 1, "owner": {"name": "x"}}]), "nested object under 'owner'"),
        (json!([1, 2]), "flat records, but record 1 is a single value"),
        (json!([{}]), "at least one column"),
    ] {
        let error = fixture(FakeStreams::default()).download(records, "csv").await.err().unwrap();
        assert!(matches!(&error, Error::Conflict(why) if why.contains(part)), "{error}");
    }
}

#[tokio::test]
async fn naming_a_result_pins_it_without_a_copy() {
    let f = fixture(FakeStreams::default());
    let reference = f.streams.put(json!([{"a": 1}])).await;
    let state = json!({"rows": reference.to_state(), "totals": {"n": 1}});
    let selections = json!({"selections": [
        {"name": "rows", "from": "rows"}, {"name": "gone", "from": "nope"},
        {"name": "sum", "from": "totals", "format": "csv"}, {"name": "../e\"vil", "from": "totals"},
    ]});
    assert_eq!(done(&f.step, selections, state.clone()).await, json!({}));
    let listed = f.artifacts.list(&run(state.clone()), false).await.unwrap();
    let mut names: Vec<_> = listed.iter().map(|artifact| artifact.name.as_str()).collect();
    names.sort_unstable();
    // A document is not a table, and a missing path is not an artifact.
    assert_eq!(names, ["../e\"vil", "rows"]);
    let rows = listed.iter().find(|artifact| artifact.name == "rows").unwrap();
    assert_eq!((rows.stream_id.as_str(), rows.items), (reference.id.as_str(), 1));
    let evil = listed.iter().find(|artifact| artifact.name != "rows").unwrap();
    assert_eq!(evil.filename(), "e_vil.jsonl");
    assert!(f.streams.pinned().contains(&reference.id));
    // The export wins over the raw result it names.
    assert_eq!(f.artifacts.list(&run(state.clone()), true).await.unwrap().len(), 2);

    f.artifacts.deleted(&run(state.clone())).await.unwrap();
    assert!(f.streams.pinned().is_empty());
    assert!(f.artifacts.list(&run(state), false).await.unwrap().is_empty());
}

#[tokio::test]
async fn results_are_reached_through_their_run_only() {
    let f = fixture(FakeStreams::default());
    let mut reference = f.streams.put(json!([{"a": 1}])).await;
    reference.truncated = true;
    let owner = run(json!({"projects": reference.to_state()}));
    assert!(f.artifacts.list(&owner, false).await.unwrap().is_empty());
    let manifest = f.artifacts.manifest(&owner, true).await.unwrap();
    let entry = &manifest["artifacts"][0];
    let id = format!("dsr_{}", reference.id);
    assert_eq!(entry["download_url"], format!("/runs/run-1/data/{id}"));
    assert_eq!((&entry["origin"], &entry["step_id"]), (&json!("datasource"), &json!("projects")));
    assert_eq!((&entry["filename"], &entry["truncated"]), (&json!("crm.list.jsonl"), &json!(true)));
    assert!(entry["created_at"].as_str().unwrap().ends_with('Z'));
    let found = f.artifacts.find(&owner, &id).await.unwrap().unwrap();
    assert_eq!((found.expires_at - found.created_at).num_seconds(), 21600);
    assert!(f.artifacts.find(&run(json!({})), &id).await.unwrap().is_none());

    f.streams.sweep();
    assert!(matches!(f.artifacts.deliver(&found).await, Err(Error::NotFound(_))));
    // An expired file is still listed.
    assert_eq!(f.artifacts.list(&owner, true).await.unwrap().len(), 1);
}

#[tokio::test]
async fn object_storage_serves_the_stored_form_itself() {
    let f = fixture(FakeStreams { signed: true, ..FakeStreams::default() });
    let owner = run(json!({"p": f.streams.put(json!([1])).await.to_state()}));
    let artifact = f.artifacts.list(&owner, true).await.unwrap().remove(0);
    let Delivery::Redirect(url) = f.artifacts.deliver(&artifact).await.unwrap() else { panic!("streamed") };
    assert_eq!(url, "https://storage.example/crm.list.jsonl?sig=1");
}

#[tokio::test]
async fn carrier_serves_what_the_storage_cannot_sign() {
    let refused = Error::Forbidden("no iam.serviceAccounts.signBlob".into());
    let f = fixture(FakeStreams { signed: true, sign_error: Some(refused), ..FakeStreams::default() });
    let owner = run(json!({"p": f.streams.put(json!([1])).await.to_state()}));
    let artifact = f.artifacts.list(&owner, true).await.unwrap().remove(0);
    let entry = &f.artifacts.manifest(&owner, true).await.unwrap()["artifacts"][0];
    assert_eq!(entry["download_url"], format!("/runs/run-1/data/{}", artifact.id));
    let Delivery::Stream(file) = f.artifacts.deliver(&artifact).await.unwrap() else { panic!("redirected") };
    assert_eq!(file.body.try_concat().await.unwrap(), b"1\n");
    f.streams.sweep();
    assert!(matches!(f.artifacts.deliver(&artifact).await, Err(Error::NotFound(_))));
}
