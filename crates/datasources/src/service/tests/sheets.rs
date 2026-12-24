use super::*;
use crate::sheets::google_sheets_operations;
use crate::testing::{binding_json, projects, spreadsheet};

const CODE: &str = "def transform(records, params):\n    return [{\"n\": len(records)}]";

fn counting() -> Scripts {
    Scripts(Box::new(|_, state| Ok(json!([{"n": state["records"].as_array().unwrap().len()}]))))
}

fn reply(code: &str) -> String {
    json!({"code": code, "rationale": "counts"}).to_string()
}

async fn world(server: &MockServer, setup: Setup) -> World {
    let world = setup.build();
    world.put(json!({"id": "sheets", "name": "Sheets", "base_url": server.uri(), "operations": google_sheets_operations()})).await;
    world
}

fn read() -> Value {
    binding_json(json!({"operation": "read", "read": {"columns": ["id", "status"]}}))
}

#[tokio::test]
async fn a_binding_is_an_operation_as_long_as_it_exists() {
    let server = spreadsheet(projects()).await;
    let world = world(&server, Setup::default()).await;
    let (ada, service) = (admin("ada"), &world.service);
    let created = service.create_binding(&ada, "sheets", &read()).await.unwrap();
    assert!(created.schema.fingerprint.starts_with("sha256:"));
    assert!(!world.around.scripts.lock().unwrap().is_empty());
    assert_eq!(text(service.create_binding(&ada, "sheets", &read()).await), "Binding 'b' already exists on 'sheets'");
    let mut taken = read();
    taken["name"] = json!("get_values");
    assert!(matches!(service.create_binding(&ada, "sheets", &taken).await, Err(Error::Conflict(_))));
    let mut broken = read();
    broken["read"]["limit"] = json!("many");
    assert!(text(service.create_binding(&ada, "sheets", &broken).await).starts_with("binding.read"));

    let listed = json!(service.bindings(&ada, "sheets").await.unwrap());
    assert_eq!(
        (&listed[0]["compiled_operation"], &listed[0]["compute_status"]["generated"]),
        (&json!("b"), &json!(false))
    );
    let shown = service.preview_binding(&ada, "sheets", "b", PreviewInput::default()).await.unwrap();
    assert_eq!((&json!(shown)["status"], &json!(shown)["rows"]), (&json!("ok"), &json!(3)));

    let mut renamed = read();
    renamed["name"] = json!("c");
    service.update_binding(&ada, "sheets", "b", &renamed).await.unwrap();
    let source = world.stored("sheets").await;
    assert!(source.operation("b").is_none() && source.operation("c").is_some());
    // Replacing the raw operations does not lose the compiled one.
    service.update(&ada, "sheets", body(json!({"operations": google_sheets_operations()}))).await.unwrap();
    assert!(world.stored("sheets").await.operation("c").is_some());
    service.delete_binding(&ada, "sheets", "c").await.unwrap();
    assert!(world.stored("sheets").await.operation("c").is_none());
    assert_eq!(text(service.delete_binding(&ada, "sheets", "c").await), "Binding 'c' not found on 'sheets'");
}

#[tokio::test]
async fn a_write_preview_shows_the_cells_and_writes_nothing() {
    let server = spreadsheet(projects()).await;
    let world = world(&server, Setup::default()).await;
    let write = json!({"operation": "write", "write": {
        "key_column": "id", "key_value": {"from": "state.item.id"}, "columns": {"status": {"from": "state.item.status"}},
    }});
    world.service.create_binding(&admin("ada"), "sheets", &binding_json(write)).await.unwrap();
    let state = json!({"state": {"item": {"id": 2, "status": "open"}}});
    let shown = json!(world.service.preview_binding(&admin("ada"), "sheets", "b", body(state)).await.unwrap());
    assert_eq!(
        (&shown["status"], &shown["row_number"], &shown["range"]),
        (&json!("ready"), &json!(3), &json!("Projects!B3"))
    );
    assert_eq!(shown["changes"].as_array().unwrap().len(), 1);
    assert!(seen(&server).await.iter().all(|r| r.method == "GET"));
}

#[tokio::test]
async fn generated_code_runs_only_after_a_person_activates_it() {
    let server = spreadsheet(projects()).await;
    let setup = Setup { scripts: counting(), replies: vec![reply(CODE)], ..Setup::default() };
    let world = world(&server, setup).await;
    let (ada, service) = (admin("ada"), &world.service);
    // A client cannot bring its own code.
    let mut sent = read();
    sent["compute"] = json!({"code": "evil", "activated": true, "script_id": "x", "content_hash": "x"});
    assert!(service.create_binding(&ada, "sheets", &sent).await.unwrap().compute.is_none());

    let writer = user("bo", &[Permission::Read, Permission::Write]);
    let request = || CompileRequest { instruction: Some("count the rows".into()), ..CompileRequest::default() };
    assert!(matches!(service.compile(&writer, "sheets", "b", request()).await, Err(Error::Forbidden(_))));
    let done = json!(service.compile(&ada, "sheets", "b", request()).await.unwrap());
    assert_eq!(
        (&done["status"], &done["attempts"], &done["compute"]["activated"]),
        (&json!("ok"), &json!(1), &json!(false))
    );
    let run = || async {
        let source = Arc::new(world.stored("sheets").await);
        service.parts.executor.execute_value(&source, "b", Object::new(), None, None).await
    };
    assert!(text(run().await).contains("has not been activated"));

    // The same request does not ask the model again.
    let cached = json!(service.compile(&ada, "sheets", "b", CompileRequest::default()).await.unwrap());
    assert_eq!(cached["status"], "cached");
    assert_eq!(world.llm.asked.lock().unwrap().len(), 1);

    assert_eq!(json!(service.activate(&ada, "sheets", "b").await.unwrap())["compute"]["activated"], true);
    assert_eq!(run().await.unwrap(), json!([{"n": 3}]));
    // Saving the form keeps the code, and who wrote it.
    service.update_binding(&ada, "sheets", "b", &read()).await.unwrap();
    assert_eq!(run().await.unwrap(), json!([{"n": 3}]));
    let stopped = json!(service.mark_stale(&ada, "sheets", "b", "").await.unwrap());
    assert_eq!(stopped["compute"]["stale_reason"], "marked stale manually");
    assert!(run().await.is_err());

    let edited = json!(service.edit_code(&ada, "sheets", "b", CODE, &Object::new()).await.unwrap());
    assert_eq!((&edited["compute"]["edited_by_human"], &edited["compute"]["activated"]), (&json!(true), &json!(false)));
    let again = CompileRequest { force: true, ..request() };
    assert!(text(service.compile(&ada, "sheets", "b", again).await).contains("has been edited by hand"));
    assert_eq!(service.code(&ada, "sheets", "b").await.unwrap().code, CODE);
}

#[tokio::test]
async fn questions_and_useless_replies_store_nothing() {
    let server = spreadsheet(projects()).await;
    let question = json!({"needs": [{"question": "Which column?", "options": ["id", "status"]}]}).to_string();
    let replies = vec![question, "no".into(), reply("import os"), reply("def other(): pass")];
    let world = world(&server, Setup { scripts: counting(), replies, ..Setup::default() }).await;
    let (ada, service) = (admin("ada"), &world.service);
    service.create_binding(&ada, "sheets", &read()).await.unwrap();
    let request = || CompileRequest { instruction: Some("count".into()), ..CompileRequest::default() };
    let needs = json!(service.compile(&ada, "sheets", "b", request()).await.unwrap());
    assert_eq!((&needs["status"], &needs["needs"][0]["options"][1]), (&json!("needs"), &json!("status")));
    let failed = json!(service.compile(&ada, "sheets", "b", request()).await.unwrap());
    assert_eq!((&failed["status"], &failed["attempts"]), (&json!("error"), &json!(3)));
    assert!(world.stored("sheets").await.bindings[0].compute.is_none());
}

#[tokio::test]
async fn a_retest_switches_off_code_whose_result_changed() {
    let server = spreadsheet(projects()).await;
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = broken.clone();
    let scripts = Scripts(Box::new(move |_, state| {
        let extra = usize::from(flag.load(std::sync::atomic::Ordering::SeqCst));
        Ok(json!([{"n": state["records"].as_array().unwrap().len() + extra}]))
    }));
    let world = world(&server, Setup { scripts, replies: vec![reply(CODE)], ..Setup::default() }).await;
    let (ada, service) = (admin("ada"), &world.service);
    service.create_binding(&ada, "sheets", &read()).await.unwrap();
    let request = CompileRequest { instruction: Some("count".into()), ..CompileRequest::default() };
    service.compile(&ada, "sheets", "b", request).await.unwrap();
    service.activate(&ada, "sheets", "b").await.unwrap();
    assert_eq!(json!(service.retest(&ada, "sheets", "b").await.unwrap())["status"], "ok");
    broken.store(true, std::sync::atomic::Ordering::SeqCst);
    let stale = json!(service.retest(&ada, "sheets", "b").await.unwrap());
    assert_eq!((&stale["status"], &stale["compute"]["activated"]), (&json!("stale"), &json!(false)));
    assert!(stale["error"].as_str().unwrap().contains("golden fixture no longer reproduces"));
}

#[tokio::test]
async fn generated_writes_are_opt_in() {
    let server = spreadsheet(projects()).await;
    let world = world(&server, Setup::default()).await;
    let write = json!({"operation": "write", "write": {
        "key_column": "id", "key_value": {"from": "state.id"}, "columns": {"status": {"from": "state.s"}},
    }});
    world.service.create_binding(&admin("ada"), "sheets", &binding_json(write)).await.unwrap();
    let request = CompileRequest { instruction: Some("x".into()), ..CompileRequest::default() };
    let refused = text(world.service.compile(&admin("ada"), "sheets", "b", request).await);
    assert!(refused.contains("SHEETS_COMPUTE_WRITES_ENABLED"), "{refused}");
}

#[tokio::test]
async fn probing_a_spreadsheet_that_cannot_be_read_is_an_answer() {
    let server = spreadsheet(projects()).await;
    let world = world(&server, Setup::default()).await;
    let probe = |file: &str, source: &str| body::<SheetProbeRequest>(json!({"file_id": file, "source_id": source}));
    let found = json!(world.service.probe_sheet(&admin("ada"), &probe("f1", "sheets")).await.unwrap());
    assert_eq!((&found["status"], &found["error"], &found["sheet"]), (&json!("ok"), &json!(null), &json!("Projects")));
    let bad = body::<SheetProbeRequest>(json!({"file_id": "f1", "source_id": "sheets", "sheet": "Gone"}));
    assert_eq!(json!(world.service.probe_sheet(&admin("ada"), &bad).await.unwrap())["status"], "error");
    assert!(matches!(world.service.probe_sheet(&admin("ada"), &probe("f1", "none")).await, Err(Error::NotFound(_))));
}

/// Compiling takes a while; what others do meanwhile is not undone.
#[tokio::test]
async fn code_is_stored_only_on_the_binding_it_was_made_for() {
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    let base = json!({"id": "crm", "base_url": "https://sheets.googleapis.com"});
    world.put(base).await;
    service
        .create_binding(&ada, "crm", &binding_json(json!({"operation": "read", "read": {"columns": ["id"]}})))
        .await
        .unwrap();
    let read = world.stored("crm").await;
    let mut made = read.bindings[0].clone();
    made.resolution.instruction = Some("made".into());

    service.update(&ada, "crm", body(json!({"name": "Renamed"}))).await.unwrap();
    service
        .create_binding(
            &ada,
            "crm",
            &binding_json(json!({"name": "other", "operation": "read", "read": {"columns": ["id"]}})),
        )
        .await
        .unwrap();
    service.store_binding(&ada, &read, made.clone()).await.unwrap();
    let stored = world.stored("crm").await;
    assert_eq!((stored.name.as_str(), stored.bindings.len()), ("Renamed", 2));
    assert_eq!(stored.bindings[0].resolution.instruction.as_deref(), Some("made"));

    // By now somebody else's.
    let late = service.store_binding(&ada, &read, made).await;
    assert!(matches!(&late, Err(Error::Conflict(why)) if why.contains("changed by someone else")), "{late:?}");
}
