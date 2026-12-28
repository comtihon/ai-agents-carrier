//! What a fork gets comes from the repository somebody chose.

use super::*;

fn chosen(settings: Value) -> Value {
    json!({"settings": {"acme/api": with(json!({"target": "staging"}), settings)}})
}

#[tokio::test]
async fn another_upstream_needs_a_person_before_anything_is_taken() {
    let hub = Hub::forked().await;
    hub.compared("abc123", "tip", 0);
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "up_to_date"]]));
    // Its old name went to somebody else: only the number tells.
    hub.api.on(&format!("GET {REPO}"), 200, forked_from(9, "upstream/api"));
    hub.compared("abc123", "tip", 3);
    let asked = hub.api.calls("GET /repos/upstream/api").await.len();
    let fork = done(look(&hub, json!({}), None).await)["forks"]["result"]["forks"][0].clone();
    assert_eq!(fork["state"], "needs_person");
    let why = fork["reason"].as_str().unwrap();
    assert!(why.contains("another repository") && why.contains("upstream_id: 9"), "{why}");
    assert_eq!(hub.api.calls("GET /repos/upstream/api").await.len(), asked);
    assert!(hub.started().is_empty() && hub.writes().await.is_empty());

    // Somebody agrees; from then on this is the upstream.
    hub.compared("abc123", "tip", 0);
    assert_eq!(pass(&hub, chosen(json!({"upstream_id": "9"}))).await, json!([["acme/api", "up_to_date"]]));
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "up_to_date"]]));
    hub.api.on(&format!("GET {REPO}"), 200, forked_from(2, "upstream/api"));
    for settings in [json!({}), json!({"upstream_id": 9})] {
        assert_eq!(pass(&hub, chosen(settings)).await, json!([["acme/api", "needs_person"]]));
    }
}

#[tokio::test]
async fn a_new_name_is_no_new_upstream_and_a_missing_number_is_none() {
    let hub = Hub::forked().await;
    hub.compared("abc123", "tip", 0);
    pass(&hub, json!({})).await;
    hub.api.on(&format!("GET {REPO}"), 200, forked_from(2, "renamed/api"));
    hub.api.on("GET /repos/renamed/api/git/ref/heads/main", 200, json!({"object": {"sha": "abc123"}}));
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "up_to_date"]]));
    let unnamed = with(forked_from(2, "upstream/api"), json!({"parent": {"full_name": "upstream/api"}}));
    hub.api.on(&format!("GET {REPO}"), 200, unnamed);
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "skipped"]]));
}

#[tokio::test]
async fn a_branch_with_the_right_name_is_not_enough() {
    let hub = Hub::forked().await;
    hub.update(with(fork_update(), json!({"user": {"login": "ada"}})));
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.api.calls(OPEN).await.len(), 1, "somebody else's pull request was taken for carrier's");
}

#[tokio::test]
async fn the_default_branch_is_never_moved_whatever_it_is_called() {
    let hub = Hub::forked().await;
    hub.without_changes();
    let trunk = with(forked_from(2, "upstream/api"), json!({"default_branch": "staging"}));
    hub.api.on(&format!("GET {REPO}"), 200, trunk).on(&format!("POST {REPO}/issues/7/labels"), 200, json!([]));
    hub.api.on(&format!("POST {REPO}/issues/7/comments"), 201, json!({}));
    let listed = json!({"mode": "only", "repositories": ["acme/api"]});
    assert_eq!(pass(&hub, listed).await, json!([["acme/api", "ready"]]));
    assert!(hub.api.calls(TARGET).await.is_empty());
}
