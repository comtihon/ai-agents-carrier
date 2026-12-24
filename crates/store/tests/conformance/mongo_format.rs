//! The documents and indexes that every carrier version on one database must
//! agree on, compared with the literal BSON.

use carrier_core::model::{AgentDefinition, Run, RunKind, RunStatus, RunnerWorkspace, StepStatus, WorkflowDefinition};
use carrier_core::{json, Error, Object};
use carrier_graph::Checkpoint;
use chrono::{DateTime as ChronoDate, Utc};
use futures::TryStreamExt;
use mongodb::bson::{doc, Bson, DateTime, Document, RawDocumentBuf};
use mongodb::options::IndexOptions;
use mongodb::{Database, IndexModel};

use crate::on_database;

const MOMENT: i64 = 1_760_000_000_123;

fn moment() -> ChronoDate<Utc> {
    ChronoDate::from_timestamp_millis(MOMENT).unwrap()
}

async fn stored(database: &Database, collection: &str, id: &str) -> Document {
    let raw = database.collection::<RawDocumentBuf>(collection).find_one(doc! {"_id": id}).await.unwrap().unwrap();
    raw.try_into().unwrap()
}

#[tokio::test]
async fn reads_existing_runs() {
    on_database(|store, database| async move {
        let at = DateTime::from_millis(MOMENT);
        let runs = database.collection::<Document>("graph_runs");
        // As written before epochs, jobs and pauses existed.
        let old = doc! {
            "_id": "old", "graph_id": "w", "user_request": "do it", "status": "waiting_approval",
            "state": {"answer": "yes", "when": at, "score": 0.5, "n": 3_i64},
            "step_statuses": {"a": "finished", "b": "waiting_approval"},
            "routing_log": [{"ts": at, "event": "route", "node": "a", "target": "b", "condition": "", "iteration": 1}],
            "created_at": at, "updated_at": at,
        };
        runs.insert_one(old).await.unwrap();
        let run = store.runs().get("old").await.unwrap().unwrap();
        assert_eq!((run.epoch, run.kind, run.status), (0, RunKind::Workflow, RunStatus::WaitingApproval));
        assert_eq!(run.step_statuses["b"], StepStatus::WaitingApproval);
        assert_eq!(run.created_at, moment());
        assert_eq!(run.state["when"], json!("2025-10-09T08:53:20.123Z"));
        assert_eq!(run.routing_log[0]["target"], "b");

        // Such a run can be updated, claimed and given workspaces.
        store.runs().update_changed(&run, &Run { current_step: Some("b".into()), ..run.clone() }).await.unwrap();
        let workspace =
            RunnerWorkspace { step_id: "s".into(), runner_id: "m".into(), dir: "/d".into(), recorded_at: moment() };
        store.runs().add_workspace("old", &workspace).await.unwrap();
        let claimed = store.runs().claim("old", "me", std::time::Duration::from_secs(9), false).await.unwrap();
        assert_eq!(claimed.unwrap().epoch, 1);
        let document = stored(&database, "graph_runs", "old").await;
        assert_eq!(
            document.get_array("runner_workspaces").unwrap()[0].as_document().unwrap()["recorded_at"],
            at.into()
        );
    })
    .await;
}

#[tokio::test]
async fn writes_runs_in_the_shared_format() {
    on_database(|store, database| async move {
        let mut run = Run::new("r", "w", "request");
        run.created_at = moment();
        run.last_recovery_at = Some(moment());
        run.state = json!({"text": "2025-10-09T08:53:20.123Z", "n": 1}).as_object().unwrap().clone();
        store.runs().create(&run).await.unwrap();
        let mut document = stored(&database, "graph_runs", "r").await;
        assert!(matches!(document.remove("updated_at"), Some(Bson::DateTime(_))));
        let at = DateTime::from_millis(MOMENT);
        let expected = doc! {
            "_id": "r", "graph_id": "w", "user_request": "request", "status": "running", "parent_run_id": null,
            "kind": "workflow", "agent_url": null, "workflow_definition": null,
            "state": {"n": 1, "text": "2025-10-09T08:53:20.123Z"}, "runner_workspaces": [], "current_step": null,
            "step_statuses": {}, "step_inputs": {}, "step_outputs": {}, "waiting_transition": null, "pause": null,
            "routing_log": [], "dynamic": {}, "langsmith_run_id": null, "trace_data": {}, "recovery_attempts": 0,
            "last_recovery_at": at, "trigger_message_id": null, "pr_head_dedup_key": null, "owner_id": null,
            "epoch": 0, "lease_expires_at": null, "heartbeat_at": null, "created_at": at,
        };
        assert_eq!(document, expected);
    })
    .await;
}

#[tokio::test]
async fn reads_and_writes_existing_definitions() {
    on_database(|store, database| async move {
        let at = DateTime::from_millis(MOMENT);
        let workflow = doc! {
            "_id": "w", "name": "W", "description": "", "enabled": true, "use_meta_llm": true, "ui": {},
            "steps": [{"id": "s", "type": "llm", "position": {"x": 1.5, "y": 2}}],
            "visibility": "team", "owner_id": "u", "grants": [
                {"id": "g", "grantee_type": "user", "grantee_id": "x", "access": "read", "granted_at": at},
            ],
            "created_at": at, "updated_at": at,
        };
        database.collection::<Document>("workflow_definitions").insert_one(workflow).await.unwrap();
        let workflows = store.repository::<WorkflowDefinition>();
        let read = workflows.get("w").await.unwrap().unwrap();
        assert_eq!((read.id.as_str(), read.created_at), ("w", moment()));
        assert_eq!(read.steps[0].config["position"], json!({"x": 1.5, "y": 2}));
        // Written by another version, so without a mark.
        let found = workflows.get_versioned("w").await.unwrap().unwrap();
        assert!(workflows.replace_version(&read, &found.version).await.unwrap());
        assert!(!workflows.replace_version(&read, &found.version).await.unwrap());
        let written = stored(&database, "workflow_definitions", "w").await;
        assert!(!written.contains_key("id"));
        // Models do not know the mark of a version, so no API shows it.
        assert!(written.contains_key("_rev"));
        assert!(serde_json::to_value(workflows.get("w").await.unwrap()).unwrap().get("_rev").is_none());
        assert_eq!((&written["created_at"], &written["updated_at"]), (&at.into(), &at.into()));
        let grant = written.get_array("grants").unwrap()[0].as_document().unwrap();
        assert_eq!(grant["granted_at"], at.into());

        let agent = doc! {"_id": "a", "name": "A", "default_runtime": "k8s", "created_at": at, "updated_at": null};
        database.collection::<Document>("agent_definitions").insert_one(agent).await.unwrap();
        let agents = store.repository::<AgentDefinition>().list().await.unwrap();
        assert_eq!((agents[0].id.as_str(), agents[0].created_at), ("a", Some(moment())));
    })
    .await;
}

#[tokio::test]
async fn writes_workflow_storage_in_the_shared_format() {
    on_database(|store, database| async move {
        store.workflow_storage().set("w", "seen", json!([1]), None).await.unwrap();
        let mut document = stored(&database, "workflow_storage", "w::seen").await;
        for field in ["created_at", "updated_at"] {
            assert!(matches!(document.remove(field), Some(Bson::DateTime(_))), "{field}");
        }
        let expected = doc! {"_id": "w::seen", "workflow_id": "w", "key": "seen", "value": [1], "expires_at": null};
        assert_eq!(document, expected);
    })
    .await;
}

/// `ensure_indexes` runs against databases whose indexes exist already.
#[tokio::test]
async fn agrees_with_existing_indexes() {
    on_database(|store, database| async move {
        let unique = |name: &str, field: &str| {
            let mut options = IndexOptions::default();
            options.name = Some(name.to_owned());
            options.unique = Some(true);
            options.partial_filter_expression = Some(doc! {field: {"$type": "string"}});
            IndexModel::builder().keys(doc! {"graph_id": 1, field: 1}).options(options).build()
        };
        database.drop().await.unwrap();
        let runs = database.collection::<Document>("graph_runs");
        runs.create_index(unique("uniq_graph_trigger_message", "trigger_message_id")).await.unwrap();
        runs.create_index(unique("uniq_pr_head_dedup", "pr_head_dedup_key")).await.unwrap();
        runs.create_index(IndexModel::builder().keys(doc! {"created_at": -1}).build()).await.unwrap();
        store.ensure_indexes().await.unwrap();
        store.ensure_indexes().await.unwrap();
        let mut names = runs.list_index_names().await.unwrap();
        names.sort();
        let expected = [
            "_id_",
            "created_at_-1",
            "graph_id_1_created_at_-1",
            "parent_run",
            "slack_thread",
            "status_1_created_at_-1",
            "status_lease",
            "uniq_graph_trigger_message",
            "uniq_pr_head_dedup",
        ];
        assert_eq!(names, expected);
    })
    .await;
}

#[tokio::test]
async fn too_large_documents_are_refused_clearly() {
    on_database(|store, _| async move {
        let read = Run::new("r", "w", "");
        let mut run = read.clone();
        store.runs().create(&run).await.unwrap();
        // The second is more than fits into one message to the server.
        for megabytes in [60, 17] {
            run.state.insert("big".into(), "x".repeat(megabytes * 1024 * 1024).into());
            let update = store.runs().update_changed(&read, &run).await;
            assert!(matches!(update, Err(Error::Invalid(_))), "{megabytes}: {:.200}", format!("{update:?}"));
            let result = store.runs().create(&Run { id: "s".into(), ..run.clone() }).await;
            let Err(Error::Invalid(message)) = result else { panic!("{result:?}") };
            assert!(message.contains("is too large to store") && message.contains("16 MB"), "{message}");
        }
        let checkpoint = Checkpoint { seq: 1, ..Checkpoint::at("r", None, run.state) };
        let error = store.checkpointer().commit(&checkpoint).await.unwrap_err().to_string();
        assert!(error.contains("the checkpoint of run 'r' is too large to store (178"), "{error}");
    })
    .await;
}

#[tokio::test]
async fn a_checkpoint_writes_only_new_values() {
    on_database(|store, database| async move {
        let checkpoints = store.checkpointer();
        let values = database.collection::<Document>("carrier_checkpoint_values");
        let mut checkpoint = Checkpoint::at("r", Some("n"), Object::new());
        for seq in 1..=5u64 {
            checkpoint.seq = seq;
            checkpoint.state.insert(format!("step{seq}"), seq.to_string().repeat(10_000).into());
            checkpoints.save_entry("r", "n", &checkpoint.state).await.unwrap();
            checkpoints.commit(&checkpoint).await.unwrap();
            assert_eq!(values.count_documents(doc! {}).await.unwrap(), seq);
        }
        let stored = database.collection::<Document>("carrier_checkpoints").find_one(doc! {}).await.unwrap().unwrap();
        assert!(stored.get_binary_generic("data").unwrap().len() < 1000);
        checkpoints.delete("r").await.unwrap();
        assert_eq!(values.count_documents(doc! {}).await.unwrap(), 0);
    })
    .await;
}

#[tokio::test]
async fn slack_threads_are_found_by_index() {
    on_database(|store, database| async move {
        let run = Run {
            state: json!({"_slack_ask_context_ts": "1.2"}).as_object().unwrap().clone(),
            ..Run::new("r", "w", "")
        };
        store.runs().create(&run).await.unwrap();
        store.runs().create(&Run::new("s", "w", "")).await.unwrap();
        database.run_command(doc! {"profile": 2}).await.unwrap();
        let profile = database.collection::<Document>("system.profile");
        // A busy server may leave a query out of its profile: ask again then.
        let mut recorded = None;
        for _ in 0..50 {
            let found = store.runs().find_waiting_by_state("_slack_ask_context_ts", &json!("1.2")).await.unwrap();
            assert_eq!(found.unwrap().id, "r");
            recorded = profile.find_one(doc! {"command.find": "graph_runs"}).await.unwrap();
            if recorded.is_some() {
                break;
            }
        }
        database.run_command(doc! {"profile": 0}).await.unwrap();
        let query = recorded.expect("the server profiled none of 50 queries");
        assert!(query.get_str("planSummary").unwrap().contains("_slack_ask_context_ts"), "{query}");
        assert_eq!(query.get_i32("docsExamined").unwrap(), 1);
    })
    .await;
}

/// Other versions renew an entry without touching anything outside it.
#[tokio::test]
async fn only_dead_leases_are_swept() {
    on_database(|store, database| async move {
        let now = DateTime::now().timestamp_millis();
        let hour = 3_600_000;
        let entry = |ends: i64| doc! {"id": ends.to_string(), "expires_at": DateTime::from_millis(now + ends * hour)};
        let keys = database.collection::<Document>("agent_runtime_leases");
        for (key, updated, holders, queue) in [
            ("held", -100, vec![entry(-90), entry(1)], vec![]),
            ("waited-for", -100, vec![entry(-90)], vec![entry(1)]),
            ("endless", -100, vec![doc! {"id": "x"}], vec![]),
            ("ended-lately", -100, vec![entry(-1)], vec![]),
            ("touched-lately", -1, vec![entry(-90)], vec![]),
            ("dead", -100, vec![entry(-90)], vec![entry(-80)]),
            ("empty", -100, vec![], vec![]),
        ] {
            let updated = DateTime::from_millis(now + updated * hour);
            let document = doc! {"_id": key, "limit": 1, "updated_at": updated, "holders": holders, "queue": queue};
            keys.insert_one(document).await.unwrap();
        }
        let ttl = std::time::Duration::from_secs(60);
        store.leases().acquire("new", "a", 1, ttl, Utc::now()).await.unwrap();
        let mut left = Vec::new();
        let mut found = keys.find(doc! {}).sort(doc! {"_id": 1}).await.unwrap();
        while let Some(document) = found.try_next().await.unwrap() {
            left.push(document.get_str("_id").unwrap().to_owned());
        }
        assert_eq!(left, ["ended-lately", "endless", "held", "new", "touched-lately", "waited-for"]);
        for index in keys.list_indexes().await.unwrap().try_collect::<Vec<_>>().await.unwrap() {
            assert_eq!(index.options.unwrap().expire_after, None, "a TTL index would delete live leases");
        }
    })
    .await;
}

/// Leases of versions that keep more about a holder.
#[tokio::test]
async fn shares_leases_with_other_versions() {
    on_database(|store, database| async move {
        let now = DateTime::now().timestamp_millis();
        let entry = |id: &str, field: &str| {
            let mut entry = doc! {
                "id": id, "run_id": "r", "heartbeat_at": DateTime::from_millis(now),
                "expires_at": DateTime::from_millis(now + 60_000),
            };
            entry.insert(field, DateTime::from_millis(now - 1000));
            entry
        };
        let document = doc! {
            "_id": "agent:a", "limit": 1, "updated_at": DateTime::from_millis(now),
            "holders": [entry("one", "acquired_at")], "queue": [entry("two", "enqueued_at")],
        };
        let keys = database.collection::<Document>("agent_runtime_leases");
        keys.insert_one(document).await.unwrap();
        let ttl = std::time::Duration::from_secs(60);
        assert!(!store.leases().acquire("agent:a", "three", 1, ttl, Utc::now()).await.unwrap());
        store.leases().release("agent:a", "one").await.unwrap();
        assert!(store.leases().acquire("agent:a", "two", 1, ttl, Utc::now()).await.unwrap());
        let documents: Vec<Document> = keys.find(doc! {}).await.unwrap().try_collect().await.unwrap();
        let holder = documents[0].get_array("holders").unwrap()[0].as_document().unwrap();
        assert_eq!((holder.get_str("id").unwrap(), holder.get_str("run_id").unwrap()), ("two", "r"));
        assert!(matches!(holder["acquired_at"], Bson::DateTime(_)));
        assert_eq!(documents[0].get_array("queue").unwrap().len(), 1);
        let (held, _) = store.leases().inspect_detailed("agent:a").await.unwrap();
        assert_eq!(held[0].details, *json!({"run_id": "r"}).as_object().unwrap());

        // Details are fields of the entry, as those versions read them.
        let details = json!({"step_id": "s"}).as_object().unwrap().clone();
        store.leases().annotate("agent:a", "two", details).await.unwrap();
        let document = stored(&database, "agent_runtime_leases", "agent:a").await;
        let holder = document.get_array("holders").unwrap()[0].as_document().unwrap();
        assert_eq!((holder.get_str("step_id").unwrap(), document.get_i32("limit").unwrap()), ("s", 1));
    })
    .await;
}
