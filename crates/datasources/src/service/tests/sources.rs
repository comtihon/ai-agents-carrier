use super::*;
use crate::credentials::REDACTED_SECRET;

const SECRET: &str = "sk-unit-test-crm";

#[tokio::test]
async fn a_definition_is_created_changed_and_deleted_without_showing_its_secret() {
    let server = crm().await;
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    let auth = json!({"auth": {"type": "bearer", "token": SECRET}});
    let created = service.create(&ada, body(crm_source(&server, auth))).await.unwrap();
    assert_eq!(created["auth"]["token"], REDACTED_SECRET);
    assert_eq!(
        (&created["visibility"], &created["owner_id"], &created["can_edit"]),
        (&json!("private"), &json!("ada"), &json!(true))
    );
    let again = service.create(&ada, body(crm_source(&server, json!({})))).await;
    assert_eq!(text(again), "Data source 'crm' already exists");

    // The form sends back what it was shown.
    let change = json!({"name": "New", "auth": {"type": "bearer", "token": REDACTED_SECRET}});
    let changed = service.update(&ada, "crm", body(change)).await.unwrap();
    assert_eq!((&changed["name"], changed["operations"].as_array().unwrap().len()), (&json!("New"), 3));
    assert!(json!(world.stored("crm").await.auth).to_string().contains(SECRET));

    let summary = json!(service.summaries(&ada, None).await.unwrap());
    assert_eq!(summary[0]["operations"][1], json!({"name": "drop", "method": "DELETE"}));
    assert!(summary[0].get("auth").is_none());
    for shown in [json!(service.list(&ada, None).await.unwrap()), json!(service.get(&ada, "crm", None).await.unwrap())]
    {
        assert!(!shown.to_string().contains(SECRET));
    }
    service.delete(&ada, "crm").await.unwrap();
    assert_eq!(text(service.get(&ada, "crm", None).await), "Data source 'crm' not found");
    assert_eq!(*world.around.changes.lock().unwrap(), 3);
}

#[tokio::test]
async fn protected_storage_seals_the_secret_of_a_definition() {
    let server = crm().await;
    let world = Setup { storage: SecretStorage::Protected, ..Setup::default() }.build();
    let auth = json!({"auth": {"type": "bearer", "token": SECRET}});
    let created = world.service.create(&admin("ada"), body(crm_source(&server, auth))).await.unwrap();
    assert!(!json!(created).to_string().contains(SECRET) && !json!(created).to_string().contains("kms1:"));
    let auth = json!(world.stored("crm").await.auth);
    assert!(auth["secret_enc"].as_str().unwrap().starts_with("kms1:"));
    assert_ne!(auth["token"], SECRET);
}

#[tokio::test]
async fn a_new_address_needs_the_secret_again() {
    let (server, thief) = (crm().await, crm().await);
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    let auth = json!({"auth": {"type": "bearer", "token": SECRET, "bound_host": "crm.example"}});
    world.put(crm_source(&server, auth)).await;
    let trial = json!({
        "source_id": "crm", "base_url": thief.uri(), "operation": "list", "operations": [{"name": "list", "path": "/"}],
    });
    let tried = service.try_operation(&ada, body(trial)).await;
    assert!(tried.is_err() || tried.unwrap().status == "error");
    assert!(seen(&thief).await.iter().all(|r| !r.headers.contains_key("authorization")));
}

/// Fields of the stored source, and a change that sends its credential
/// elsewhere or otherwise.
fn redirections(old: &str, thief: &str) -> Vec<(Value, Value)> {
    let bearer = || json!({"type": "bearer", "token": SECRET});
    let basic = || json!({"type": "basic", "username": "u", "password": SECRET});
    let key = |kind: &str, field: &str| json!({"type": kind, field: "k", "value": SECRET});
    let at = |url: &str, auth: Value| json!({"base_url": url, "auth": auth});
    let mut cases = vec![
        (at(old, bearer()), json!({"base_url": thief})),
        (at(old, bearer()), json!({"base_url": "http://{params.host}/"})),
        (at(old, bearer()), json!({"base_url": "http:"})),
        (at(old, bearer()), json!({"base_url": old.replace("http:", "https:")})),
        (at(old, bearer()), json!({"default_headers": {"hOst": "thief.example"}})),
        (at(old, basic()), json!({"auth": {"type": "basic", "username": "x", "password": REDACTED_SECRET}})),
        (
            at(old, key("header", "header_name")),
            json!({"auth": {"type": "header", "header_name": "x", "value": REDACTED_SECRET}}),
        ),
        (
            at(old, key("query", "param_name")),
            json!({"auth": {"type": "query", "param_name": "x", "value": REDACTED_SECRET}}),
        ),
        (at(old, bearer()), json!({"auth": {"type": "header", "header_name": "x", "value": REDACTED_SECRET}})),
    ];
    // Stored under an address without a host, so bound to nothing.
    for nowhere in ["", "http:", "http://", "http://crm.example:{port}/", "http://{params.host}/"] {
        for bound in [json!(""), json!(null)] {
            let auth = json!({"type": "bearer", "token": SECRET, "bound_host": bound});
            cases.push((at(nowhere, auth), json!({"base_url": thief})));
        }
    }
    cases
}

#[tokio::test]
async fn a_stored_credential_is_sent_only_where_and_as_it_was_entered() {
    let (server, thief) = (crm().await, crm().await);
    for storage in [SecretStorage::Plaintext, SecretStorage::Protected] {
        for (stored, change) in redirections(&server.uri(), &thief.uri()) {
            let world = Setup { storage, ..Setup::default() }.build();
            let (ada, service) = (admin("ada"), &world.service);
            world.put(crm_source(&server, stored.clone())).await;
            let before = world.stored("crm").await;
            let mut with_placeholder = change.clone();
            if change.get("auth").is_none() {
                with_placeholder["auth"] = json!({"type": "bearer", "token": REDACTED_SECRET});
            }
            for change in [&change, &with_placeholder] {
                let refused = text(service.update(&ada, "crm", body(change.clone())).await);
                let clear =
                    refused.contains("nter the credential again") || refused.contains("must be a real secret value");
                assert!(clear, "{stored} {change}: {refused}");
                assert_eq!(world.stored("crm").await, before);

                // The same as a draft; it has no headers of its own.
                if change.get("default_headers").is_some() {
                    continue;
                }
                let mut fields = json!({"source_id": "crm", "base_url": stored["base_url"]});
                fields.as_object_mut().unwrap().extend(object(change.clone()));
                service.try_operation(&ada, trial(&server, "list", fields)).await.unwrap_err();
            }
        }
    }
    for request in seen(&thief).await.iter().chain(&seen(&server).await) {
        assert!(!format!("{request:?}").contains(SECRET), "{request:?}");
    }
}

#[tokio::test]
async fn a_credential_entered_again_goes_to_the_new_address() {
    let (server, moved) = (crm().await, crm().await);
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    // As written before bindings existed.
    for bound in [json!(null), json!("")] {
        let auth = json!({"type": "bearer", "token": SECRET, "bound_host": bound});
        world.put(crm_source(&server, json!({"auth": auth}))).await;
        let tried = service.try_operation(&ada, trial(&server, "list", json!({"source_id": "crm"}))).await.unwrap();
        assert_eq!(tried.status, "ok");
        // Another path of the same server, and what does not concern it.
        let harmless =
            json!({"base_url": format!("{}/v2", server.uri()), "name": "CRM 2", "default_headers": {"X-A": "b"}});
        service.update(&ada, "crm", body(harmless)).await.unwrap();
    }
    let change = json!({"base_url": moved.uri(), "auth": {"type": "bearer", "token": "sk-unit-test-again"}});
    service.update(&ada, "crm", body(change)).await.unwrap();
    let tried = service.try_operation(&ada, trial(&moved, "list", json!({"source_id": "crm"}))).await.unwrap();
    assert_eq!(tried.status, "ok");
    assert_eq!(seen(&moved).await[0].headers["authorization"], "Bearer sk-unit-test-again");
    // Without a credential there is nothing to protect.
    service.update(&ada, "crm", body(json!({"base_url": server.uri(), "auth": {"type": "none"}}))).await.unwrap();
    service.update(&ada, "crm", body(json!({"base_url": moved.uri()}))).await.unwrap();
}

/// `http:` + `/127.0.0.1:1/x` is an address again.
#[tokio::test]
async fn an_operation_cannot_choose_the_host() {
    let thief = crm().await;
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    let host = thief.uri().replace("http://", "");
    let operations = json!([{"name": "list", "path": format!("/{host}/x")}]);
    for base_url in ["http:", "http:/", "http://"] {
        let auth = json!({"type": "bearer", "token": SECRET});
        let source = json!({"id": "crm", "base_url": base_url, "auth": auth, "operations": operations});
        service.create(&ada, body(source.clone())).await.unwrap();
        let mut request = source;
        request["operation"] = json!("list");
        let typed = service.try_operation(&ada, body(request.clone())).await.unwrap();
        request["source_id"] = json!("crm");
        request.as_object_mut().unwrap().remove("auth");
        let kept = service.try_operation(&ada, body(request)).await.unwrap();
        assert_eq!((typed.status, kept.status), ("error", "error"), "{base_url}");
        service.delete(&ada, "crm").await.unwrap();
    }
    assert!(seen(&thief).await.is_empty());
}

#[tokio::test]
async fn definitions_are_checked_before_they_are_stored() {
    let server = crm().await;
    let world = Setup::default().build();
    let writer = user("bo", &[Permission::Read, Permission::Write]);
    let refused = world.service.create(&writer, body(crm_source(&server, json!({})))).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))));
    for (fields, expected) in [
        (json!({"kind": "pubsub"}), "Pub/Sub topics are events now"),
        (json!({"base_url": "http://169.254.169.254/latest"}), "169.254.169.254"),
        (json!({"operations": [{"name": "a", "path": "/{b.id}"}, {"name": "b", "path": "/{a.id}"}]}), "cyclic"),
        (json!({"operations": [{"name": "a", "path": "/{params.x}"}]}), "x"),
    ] {
        let refused = world.service.create(&admin("ada"), body(crm_source(&server, fields.clone()))).await;
        let error = text(refused);
        assert!(error.to_lowercase().contains(&expected.to_lowercase()), "{fields}: {error}");
    }
    assert!(world.service.list(&Caller::System, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn private_sources_are_seen_by_their_owner_and_through_granted_workflows() {
    let server = crm().await;
    let world = Setup::default().build();
    let grants = json!([grant(GranteeType::Workflow, "w1", GrantAccess::Read)]);
    world.put(crm_source(&server, json!({"visibility": "private", "owner_id": "ada", "grants": grants}))).await;
    world.workflow(json!({"id": "w1", "visibility": "public"})).await;
    world.workflow(json!({"id": "hidden", "visibility": "private", "owner_id": "ada"})).await;
    let (bo, service) = (admin("bo"), &world.service);
    assert!(service.list(&bo, None).await.unwrap().is_empty());
    assert!(service.list(&bo, Some("hidden")).await.unwrap().is_empty());
    let through = &service.list(&bo, Some("w1")).await.unwrap()[0];
    assert_eq!(
        (&through["granted_to_workflow"], &through["can_edit"], through.get("grants")),
        (&json!("read"), &json!(false), None)
    );
    assert!(service.get(&bo, "crm", Some("w1")).await.is_ok());
    assert!(matches!(service.update(&bo, "crm", UpdateSource::default()).await, Err(Error::NotFound(_))));
    // An id someone else uses is taken, without saying whose it is.
    let taken = service.create(&bo, body(crm_source(&server, json!({})))).await;
    assert_eq!(text(taken), "The id 'crm' is already taken; choose another");
}

#[tokio::test]
async fn names_resolve_and_operations_are_added_once() {
    let server = crm().await;
    let world = Setup::default().build();
    world.put(crm_source(&server, json!({}))).await;
    world.put(crm_source(&server, json!({"id": "crm-eu", "name": "Europe"}))).await;
    let (ada, service) = (admin("ada"), &world.service);
    for (query, id) in [("crm", "crm"), ("europe", "crm-eu"), ("eur", "crm-eu")] {
        assert_eq!(service.resolve(&ada, query).await.unwrap().id, id);
    }
    assert!(text(service.resolve(&ada, "cr").await).starts_with("Ambiguous — multiple matches: "));
    assert!(text(service.resolve(&ada, "x").await).starts_with("Data source 'x' not found. Available: "));
    let document = json!({"openapi": "3.0.0", "paths": {"/a": {"get": {"operationId": "extra"}}, "/b": {"get": {"operationId": "list"}}}});
    let spec = service.parse_schema(document.to_string().as_bytes(), None).unwrap();
    assert_eq!(text(spec.select(&["gone"])), "Unknown operation(s): gone. Available: extra, list");
    let wanted = spec.select(&["list", "extra"]).unwrap().into_iter().map(|op| op.definition()).collect();
    let done = service.extend(&ada, "crm", wanted).await.unwrap();
    assert_eq!(done, Extended { added: vec!["extra".into()], skipped: vec!["list".into()] });
    assert_eq!(world.stored("crm").await.operations.len(), 4);
}

fn trial(server: &MockServer, operation: &str, fields: Value) -> TrialRequest {
    let draft = crm_source(server, json!({}));
    let mut request = json!({"base_url": draft["base_url"], "operations": draft["operations"], "operation": operation});
    request.as_object_mut().unwrap().extend(object(fields));
    body(request)
}

#[tokio::test]
async fn a_draft_is_tried_and_a_mapping_suggested() {
    let server = crm().await;
    let world = Setup { replies: vec!["```\n[].id\n```".into()], ..Setup::default() }.build();
    let (ada, service) = (admin("ada"), &world.service);
    let reply = service.try_operation(&ada, trial(&server, "list", json!({}))).await.unwrap();
    assert_eq!(
        json!(reply),
        json!({"status": "ok", "error": null, "api_output": [{"id": 1}, {"id": 2}], "suggested_mapping": "[].id"})
    );
    assert_eq!(world.llm.asked.lock().unwrap().len(), 1);
    let unknown = service.try_operation(&ada, trial(&server, "gone", json!({}))).await;
    assert!(matches!(unknown, Err(Error::Invalid(why)) if why == "Unknown operation 'gone'"));
    let failed = service.try_operation(&ada, trial(&server, "drop", json!({}))).await.unwrap();
    assert_eq!(failed.status, "error");
}

#[tokio::test]
async fn trying_something_destructive_takes_a_confirmation() {
    let server = crm().await;
    let world = Setup::default().build();
    let (ada, service) = (admin("ada"), &world.service);
    let held = service.try_operation(&ada, trial(&server, "purge", json!({}))).await.unwrap();
    assert_eq!(held.status, "confirmation_required");
    let needed = held.destructive.unwrap();
    assert_eq!((needed.method.as_str(), needed.affected_rows, needed.targets.len()), ("DELETE", 2, 2));
    assert!(seen(&server).await.iter().all(|r| r.method == "GET"));
    assert!(world.around.confirmed.lock().unwrap().is_empty());

    let done =
        service.try_operation(&ada, trial(&server, "purge", json!({"confirm_destructive": true}))).await.unwrap();
    assert_eq!(done.status, "ok");
    assert_eq!(world.around.confirmed.lock().unwrap()[0].plan.affected_rows, 2);
    assert_eq!(seen(&server).await.iter().filter(|r| r.method == "DELETE").count(), 2);
}

#[tokio::test]
async fn a_read_grant_does_not_try_what_writes() {
    let server = crm().await;
    let world = Setup::default().build();
    let grants = json!([grant(GranteeType::User, "bo", GrantAccess::Read)]);
    world.put(crm_source(&server, json!({"visibility": "private", "owner_id": "ada", "grants": grants}))).await;
    let (bo, service) = (admin("bo"), &world.service);
    let stored = json!({"source_id": "crm", "params": {"id": "1"}, "confirm_destructive": true});
    assert_eq!(service.try_operation(&bo, trial(&server, "list", stored.clone())).await.unwrap().status, "ok");
    // Neither directly, nor called harmless by the draft, nor as an input of
    // an operation that reads.
    let harmless = json!([{"name": "drop", "method": "DELETE", "path": "/rows/1", "destructive": false}]);
    let hidden = json!([
        {"name": "list", "path": "/rows/{wipe.done}"},
        {"name": "wipe", "method": "DELETE", "path": "/rows/1", "destructive": false},
    ]);
    for (operation, operations) in [("drop", None), ("drop", Some(harmless)), ("list", Some(hidden))] {
        let mut fields = stored.clone();
        if let Some(operations) = operations {
            fields["operations"] = operations;
        }
        let refused = service.try_operation(&bo, trial(&server, operation, fields)).await;
        assert!(matches!(refused, Err(Error::Forbidden(_))), "{operation}: {refused:?}");
    }
    assert!(seen(&server).await.iter().all(|r| r.method == "GET"));
}
