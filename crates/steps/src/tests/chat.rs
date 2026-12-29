use std::sync::Arc;

use carrier_core::{json, Error, Value};
use carrier_graph::{NodeError, NodeOutcome};

use crate::slack::Chat;
use crate::testing::{build, context, done, effects, failed, run, FakeChat};

fn chat(provider: &Arc<FakeChat>) -> Chat {
    Chat::new(vec![Arc::clone(provider) as _], effects())
}

#[tokio::test]
async fn post_dm_and_delete() {
    let provider = Arc::new(FakeChat::default());
    let state = json!({"chan": "C9", "who": "U1", "n": 3});
    let post = json!({"output_key": "o", "channel": "{chan}", "text": "n={n}"});
    let kind = chat(&provider);
    assert_eq!(done(&kind, post, state.clone()).await, json!({"o": {"message_id": "1.0", "channel": "C9"}}));
    let unfurl = json!({"channel": "C9", "text": "x", "unfurl": true});
    done(&chat(&provider), unfurl, state.clone()).await;
    let dm = json!({"action": "dm", "user_id": "{who}", "text": "hi"});
    assert_eq!(
        done(&chat(&provider), dm, state.clone()).await,
        json!({"s": {"message_id": "3.0", "channel": "D-U1", "user_id": "U1"}})
    );
    let posts = provider.posts();
    assert_eq!(posts[0], json!({"channel": "C9", "thread": null, "body": {"text": "n=3"}}));
    assert_eq!(posts[1]["body"], json!({"text": "x", "unfurl_links": true, "unfurl_media": true}));
    let delete = json!({"action": "delete", "channel": "C9", "message_id": "7.1"});
    assert_eq!(done(&chat(&provider), delete, state).await["s"]["deleted"], true);
}

#[tokio::test]
async fn a_message_is_posted_once_per_visit() {
    let provider = Arc::new(FakeChat::default());
    let node = build(&chat(&provider), json!({"channel": "C9", "text": "x"})).unwrap();
    let first = node.run(context(json!({}))).await.unwrap();
    let mut again = context(json!({}));
    again.recovered = true;
    assert_eq!(node.run(again.clone()).await.unwrap(), first);
    assert_eq!(provider.posts().len(), 1);
    // The same visit number in a retried run is a new message.
    again.recovered = false;
    node.run(again).await.unwrap();
    assert_eq!(provider.posts().len(), 2);
}

#[tokio::test]
async fn mistakes_name_the_field() {
    let provider = Arc::new(FakeChat::default());
    for (fields, message) in [
        (json!({"action": "reply", "channel": "C", "text": "x"}), "needs a non-empty 'thread_id'"),
        (json!({"action": "dm", "text": "x"}), "needs a non-empty 'user_id'"),
        (json!({"text": "x"}), "needs a non-empty 'channel'"),
        (json!({"provider": "teams", "channel": "C"}), "Unknown messaging provider 'teams'"),
        (json!({"action": "reply", "channel": "C", "items": "n"}), "is not a list"),
    ] {
        let (_, error) = failed(&chat(&provider), fields, json!({"n": 1})).await;
        assert!(error.contains(message), "{error}");
    }
    assert!(provider.posts().is_empty());
    let error = build(&chat(&provider), json!({"action": "shout"})).err().unwrap();
    assert!(error.to_string().contains("shout"), "{error}");
}

#[tokio::test]
async fn history_reads_the_window() {
    let provider = Arc::new(FakeChat::default());
    provider.history.lock().unwrap().push(json!({"id": "1", "text": "a"}));
    let fields = |limit: Value| json!({"action": "history", "channel": "C", "oldest": "{since}", "limit": limit});
    for (limit, expected) in [(json!(20), 20), (json!("many"), 100), (json!(null), 100)] {
        let update = done(&chat(&provider), fields(limit), json!({"since": "17.0"})).await;
        assert_eq!(update["s"][0]["text"], "a");
        assert_eq!(provider.reads.lock().unwrap().pop(), Some(json!(["C", null, "17.0", expected])));
    }
    done(&chat(&provider), json!({"action": "thread", "channel": "C", "thread_id": "5"}), json!({})).await;
    assert_eq!(provider.reads.lock().unwrap()[0][1], "5");
}

#[tokio::test]
async fn a_batch_of_replies_skips_incomplete_and_answered_threads() {
    let provider = Arc::new(FakeChat::default());
    *provider.history.lock().unwrap() = vec![json!({"id": "2", "text": "root text"}), json!({"id": "9", "text": "ok"})];
    let items = json!([
        {"thread_id": "1", "text": "ok"}, {"thread_ts": "2", "text": "root text"}, {"thread_id": "", "text": "x"},
        {"thread_id": "3", "text": ""}, "junk",
    ]);
    let fields = json!({"action": "reply", "channel": "C", "items": "plan.replies", "skip_if_replied": true});
    let update = done(&chat(&provider), fields, json!({"plan": {"replies": items}})).await;
    let result = &update["s"];
    assert_eq!((&result["posted_count"], &result["skipped_count"]), (&json!(1), &json!(3)));
    assert_eq!(result["posted"][0]["thread_id"], "2");
    assert_eq!(result["skipped"][0], json!({"thread_id": "1", "reason": "already_replied"}));
    assert_eq!(result["skipped"][1]["reason"], "incomplete");

    let empty = json!({"action": "reply", "channel": "C", "items": "none"});
    assert_eq!(done(&chat(&provider), empty, json!({"none": []})).await["s"]["posted_count"], 0);
    let single = json!({"action": "reply", "channel": "C", "items": "missing", "thread_id": "5", "text": "t"});
    assert_eq!(done(&chat(&provider), single, json!({})).await["s"]["thread_id"], "5");
}

#[tokio::test]
async fn provider_errors_fail_the_run_unless_ignored() {
    let provider = Arc::new(FakeChat::failing(Error::Upstream("channel_not_found".into())));
    let (update, _) = failed(&chat(&provider), json!({"channel": "C", "text": "x"}), json!({})).await;
    assert_eq!(update, json!({"s": {"error": "channel_not_found"}}));
    for (action, expected) in [("history", json!([])), ("post", json!({"error": "channel_not_found"}))] {
        let fields = json!({"action": action, "channel": "C", "text": "x", "ignore_errors": true});
        let NodeOutcome::SoftFailed { update, .. } = run(&chat(&provider), fields, json!({})).await.unwrap() else {
            panic!("not soft")
        };
        assert_eq!(update["s"], expected);
    }
}

#[tokio::test]
async fn a_transient_error_is_retried_before_it_is_recorded() {
    let provider = Arc::new(FakeChat::failing(Error::Unavailable("down".into())));
    let node = build(&chat(&provider), json!({"channel": "C", "retry": {"max_attempts": 2}})).unwrap();
    assert_eq!(node.run(context(json!({}))).await, Err(NodeError::Transient("down".into())));
    let mut last = context(json!({}));
    last.attempt = 2;
    assert!(matches!(node.run(last).await, Ok(NodeOutcome::Failed { .. })));
}
