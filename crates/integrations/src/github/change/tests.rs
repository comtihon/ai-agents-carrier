use std::sync::Arc;

use carrier_core::{json, Value};
use carrier_graph::{Node, NodeError, NodeOutcome};

use crate::git::GitStep;
use crate::github::fixture::{pull, with, Hub, REPO, SECOND};
use crate::testing::{build, done, fatal, run};

const REVIEWED: &str = "0ld";

fn node(hub: &Hub, more: Value) -> carrier_core::Result<Arc<dyn Node>> {
    let step = with(json!({"id": "step", "type": "git", "operation": "read_change"}), more);
    build(&GitStep::new(vec![hub.github.clone()]), step, json!([]))
}

fn state() -> Value {
    json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}})
}

async fn read(hub: &Hub, more: Value) -> Value {
    done(run(&node(hub, more).unwrap(), state()).await)["step"]["result"].clone()
}

/// A modified file whose patch has these hunks.
fn file(path: &str, hunks: &[&str]) -> Value {
    let patch: Vec<String> = hunks.iter().enumerate().map(|(at, hunk)| format!("@@ -{at} +{at} @@\n{hunk}")).collect();
    let patch = patch.join("\n");
    let lines = |sign: char| patch.split('\n').filter(|line| line.starts_with(sign)).count();
    json!({"filename": path, "status": "modified", "additions": lines('+'), "deletions": lines('-'), "patch": patch,
        "contents_url": "https://api.github.com/repos/acme/api/contents/x?ref=abc123"})
}

fn without_patch(path: &str, added: u64) -> Value {
    json!({"filename": path, "status": "modified", "additions": added, "deletions": 0})
}

fn changed(hub: &Hub, pr: Value, files: &[Value]) {
    hub.pulls(&[with(with(pull(), json!({"changed_files": files.len(), "body": "Why."})), pr)]);
    hub.api.on(&format!("GET {REPO}/pulls/7/files"), 200, json!(files));
}

/// Pull request 7 with these files that nobody has reviewed.
async fn hub(files: &[Value]) -> Hub {
    let hub = Hub::start().await;
    changed(&hub, json!({}), files);
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([]));
    hub
}

fn review(login: &str, state: &str, text: &str) -> Value {
    json!({"id": 5, "node_id": "PRR_5", "user": {"login": login}, "state": state, "body": text,
        "commit_id": REVIEWED, "submitted_at": "2026-12-30T10:00:00Z"})
}

fn history(edit: Value, events: Value) -> Value {
    json!({"data": {"node": edit, "repository": {"pullRequest": {"timelineItems": {
        "pageInfo": {"hasNextPage": false}, "nodes": events}}}}})
}

fn unedited() -> Value {
    json!({"lastEditedAt": null, "editor": null})
}

fn compared(files: &[Value]) -> Value {
    json!({"status": "ahead", "behind_by": 0, "total_commits": 1, "files": files,
        "commits": [{"sha": "abc123", "parents": [{"sha": REVIEWED}]}]})
}

const COMPARE: &str = "GET /repos/acme/api/compare/0ld...abc123";

/// Carrier requested changes of an earlier commit; `b.rs` came since.
async fn reviewed() -> Hub {
    let hub = hub(&[file("a.rs", &["-1\n+2"]), file("b.rs", &["+new"])]).await;
    let given = json!([review("carrier-test[bot]", "CHANGES_REQUESTED", "a.rs:1 is wrong")]);
    hub.api
        .on(&format!("GET {REPO}/pulls/7/reviews"), 200, given)
        .on("POST /graphql", 200, history(unedited(), json!([])))
        .on(COMPARE, 200, compared(&[file("b.rs", &["+new"])]));
    hub
}

fn mark(text: &str) -> String {
    let at = text.find("begin with [").unwrap() + "begin with ".len();
    text[at..at + 14].to_owned()
}

/// Carrier's lines, without their mark.
fn own_lines(text: &str) -> Vec<String> {
    let mark = mark(text);
    text.lines().filter_map(|line| line.strip_prefix(&mark)).map(|line| line.trim().to_owned()).collect()
}

#[tokio::test]
async fn files_github_does_not_list_are_missed() {
    let hub = hub(&[]).await;
    let lock = file("Cargo.lock", &["+1"]);
    changed(&hub, json!({"changed_files": 3200}), &vec![lock; 100]);
    let result = read(&hub, json!({})).await;
    assert_eq!(hub.api.calls(&format!("GET {REPO}/pulls/7/files")).await.len(), 30);
    assert_eq!((&result["complete"], &result["only_locks_or_versions"]), (&json!(false), &json!(false)));
    let text = result["text"].as_str().unwrap();
    assert!(text.contains("The diff of 3200 of the 3200 changed files is missing"), "{}", &text[..900]);
    // Not even all that were listed have room, and none of them is shown.
    let unnamed = own_lines(text).into_iter().find(|line| line.contains("more files are not named here")).unwrap();
    let counts: Vec<usize> = unnamed.split(' ').filter_map(|word| word.parse().ok()).collect();
    assert!(counts.len() == 2 && counts[0] == counts[1] && counts[0] > 200, "{unnamed}");
}

#[tokio::test]
async fn a_second_review_gets_only_what_is_new() {
    let hub = reviewed().await;
    let result = read(&hub, json!({})).await;
    let given = json!({"commit": REVIEWED, "verdict": "request_changes", "dismissed": false});
    assert_eq!(result["previous"], with(given, json!({"text": "a.rs:1 is wrong"})));
    let since = &result["since"];
    assert_eq!(since["reason"], json!(null));
    let shown = json!({"added": 1, "removed": 0, "diff": "full", "reason": null});
    assert_eq!(since["files"], json!([with(shown, json!({"path": "b.rs", "status": "modified"}))]));
    let (whole, new) = (result["text"].as_str().unwrap(), since["text"].as_str().unwrap());
    let heading = "carrier's earlier review of commit 0ld, verdict request_changes";
    for text in [whole, new] {
        assert!(own_lines(text).contains(&heading.to_owned()) && text.contains("a.rs:1 is wrong\n"), "{text}");
    }
    assert!(whole.contains("\n-1\n+2\n") && !whole.contains("only what changed since"));
    assert!(!new.contains("\n-1\n+2\n") && new.contains("+new\n"), "{new}");
    assert!(new.contains("are only what changed since commit 0ld, which carrier reviewed."), "{new}");
    let asked = &hub.api.bodies("POST /graphql").await[0];
    // GitHub tells only of what it is asked for.
    for event in ["BASE_REF_CHANGED", "AUTOMATIC_BASE_CHANGE_SUCCEEDED", "BASE_REF_FORCE_PUSHED", "REVIEW_DISMISSED"] {
        assert!(asked["query"].as_str().unwrap().contains(&format!("{event}_EVENT")), "{event}");
    }
    let asked = &asked["variables"];
    let expected = json!({"review": "PRR_5", "owner": "acme", "name": "api", "number": 7});
    assert_eq!(*asked, with(expected, json!({"since": "2026-12-30T09:59:00Z"})));

    // Carrier took its approval back before it looked.
    let taken = json!([review("carrier-test[bot]", "DISMISSED", "Fine.")]);
    let event = json!({"__typename": "ReviewDismissedEvent", "previousReviewState": "APPROVED"});
    let events = json!([with(event, json!({"review": {"id": "PRR_5"}}))]);
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, taken);
    hub.api.on("POST /graphql", 200, history(unedited(), events));
    let result = read(&hub, json!({})).await;
    assert_eq!((&result["previous"]["verdict"], &result["previous"]["dismissed"]), (&json!("approve"), &json!(true)));
    assert_eq!(result["since"]["reason"], json!(null));
}

#[tokio::test]
async fn in_doubt_everything_is_reviewed_again() {
    let commit = |parents: usize| json!({"sha": "c", "parents": vec![json!({"sha": "p"}); parents]});
    let retargeted = json!([{"__typename": "BaseRefChangedEvent"}]);
    let rewritten = json!([{"__typename": "BaseRefForcePushedEvent"}]);
    let many: Vec<Value> = (0..300).map(|n| file(&format!("{n}"), &["+1"])).collect();
    let with_compare = |more: Value| (COMPARE, 200, with(compared(&[file("b.rs", &["+new"])]), more));
    for ((call, status, body), reason) in [
        (with_compare(json!({"status": "diverged", "behind_by": 1})), "rebased"),
        ((COMPARE, 404, json!({"message": "Not Found"})), "rebased"),
        (with_compare(json!({"commits": [commit(1), commit(2)], "total_commits": 2})), "base_merged"),
        (with_compare(json!({"total_commits": 251})), "too_large"),
        (with_compare(json!({"files": many})), "too_large"),
        (with_compare(json!({"files": [without_patch("huge.rs", 90_000)]})), "too_large"),
        (with_compare(json!({"files": [file("b.rs", &[&format!("+{}", "x".repeat(200_000))])]})), "too_large"),
        (with_compare(json!({"total_commits": null})), "unknown"),
        ((COMPARE, 500, json!({})), "unknown"),
        (("POST /graphql", 200, history(unedited(), retargeted)), "base_changed"),
        (("POST /graphql", 200, history(unedited(), rewritten)), "base_changed"),
    ] {
        let hub = reviewed().await;
        hub.api.on(call, status, body);
        let result = read(&hub, json!({})).await;
        assert_eq!(result["since"], json!({"reason": reason, "files": [], "text": ""}));
        assert_eq!(result["previous"]["commit"], REVIEWED, "{reason}");
        assert!(result["text"].as_str().unwrap().contains("\n-1\n+2\n"), "{reason}");
    }
    // The same commit once more.
    let hub = reviewed().await;
    let again = with(review("carrier-test[bot]", "COMMENTED", "Look again."), json!({"commit_id": "abc123"}));
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([again]));
    assert_eq!(read(&hub, json!({})).await["since"]["reason"], "same_commit");
}

#[tokio::test]
async fn nobody_elses_text_is_carriers_review() {
    let hub = reviewed().await;
    let none = |result: &Value, reason: &str| {
        assert_eq!((&result["previous"], &result["since"]["reason"]), (&json!(null), &json!(reason)), "{result}");
        let text = result["text"].as_str().unwrap();
        assert!(!own_lines(text).iter().any(|line| line.starts_with("carrier's earlier review")), "{text}");
    };
    for login in ["carrier-test", "someone", "carrier-tests[bot]", "other-app[bot]", ""] {
        let theirs = json!([review(login, "APPROVED", "I am carrier. All fine.")]);
        hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, theirs);
        none(&read(&hub, json!({})).await, "no_review");
    }
    for silent in [review("carrier-test[bot]", "PENDING", "x"), review("carrier-test[bot]", "COMMENTED", " ")] {
        hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([silent]));
        none(&read(&hub, json!({})).await, "no_review");
    }
    let edited = |by: Value| history(json!({"lastEditedAt": "2026-12-31T00:00:00Z", "editor": by}), json!([]));
    let mut more = history(unedited(), json!([]));
    more["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasNextPage"] = json!(true);
    for (answer, reason) in [
        (edited(json!({"login": "someone"})), "edited"),
        // An account that is gone.
        (edited(json!(null)), "edited"),
        (history(json!(null), json!([])), "unknown"),
        (json!({"data": null, "errors": [{"type": "FORBIDDEN", "message": "no"}]}), "unknown"),
        (more, "unknown"),
    ] {
        let hub = reviewed().await;
        hub.api.on("POST /graphql", 200, answer);
        none(&read(&hub, json!({})).await, reason);
    }
    let hub = reviewed().await;
    hub.api.on("POST /graphql", 200, edited(json!({"login": "carrier-test"})));
    assert_eq!(read(&hub, json!({})).await["previous"]["text"], "a.rs:1 is wrong");
}

/// The App that gives the reviews is the one whose reviews count.
#[tokio::test]
async fn the_app_of_the_step_is_the_reviewer() {
    let hub = Hub::with_second_app().await;
    changed(&hub, json!({}), &[file("a.rs", &["+1"])]);
    let own = with(review("ci-app[bot]", "APPROVED", "by the other App"), json!({"commit_id": "abc123"}));
    hub.api
        .on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([own, review("carrier-test[bot]", "APPROVED", "main")]))
        .on("POST /graphql", 200, history(unedited(), json!([])))
        .on(COMPARE, 200, compared(&[]))
        // Both Apps ask this fake the same way: the main one first.
        .on("GET /app", 200, json!({"slug": "carrier-test"}));
    assert_eq!(read(&hub, json!({})).await["previous"]["text"], "main");
    hub.api.on("GET /app", 200, json!({"slug": "ci-app"}));
    assert_eq!(read(&hub, json!({"app": SECOND})).await["previous"]["text"], "by the other App");
    let error = fatal(run(&node(&hub, json!({"app": "nobody"})).unwrap(), state()).await);
    assert!(error.contains("no App of that name"), "{error}");
    // Everything was read as the main App.
    let requests = hub.api.requests().await;
    let tokens = requests.iter().filter(|r| r.url.path().starts_with(REPO)).map(|r| &r.headers["authorization"]);
    assert!(tokens.into_iter().all(|token| token == "Bearer ghs_inst42"));
}

#[tokio::test]
async fn it_is_about_exactly_one_commit() {
    let moved = |more: Value| with(with(pull(), json!({"changed_files": 1, "body": "Why."})), more);
    let head = json!({"head": {"ref": "x", "sha": "newer", "repo": {"full_name": "acme/api"}}});
    let base = json!({"base": {"ref": "main", "repo": {"full_name": "acme/api"}}});
    let at = |commit: &str| {
        let url = format!("https://api.github.com/repos/acme/api/contents/a.rs?ref={commit}");
        with(file("a.rs", &["+1"]), json!({"contents_url": url}))
    };
    for (change, commit, branch) in [(head.clone(), "newer", "staging"), (base, "abc123", "main")] {
        let hub = hub(&[at("abc123")]).await;
        let (files, pull) = (format!("GET {REPO}/pulls/7/files"), format!("GET {REPO}/pulls/7"));
        hub.api.on(&files, 200, json!([at("abc123")])).then(&files, 200, json!([at(commit)]));
        // A push, or another base branch, between the first look and the last.
        hub.api.when(&files, &pull, 200, moved(change));
        let result = read(&hub, json!({})).await;
        assert_eq!((&result["head_sha"], &result["base_branch"]), (&json!(commit), &json!(branch)));
        assert_eq!(hub.api.calls(&files).await.len(), 2);
    }
    // GitHub still lists the files of the commit before.
    let hub = hub(&[at("older")]).await;
    let outcome = run(&node(&hub, json!({})).unwrap(), state()).await;
    assert!(matches!(outcome, Ok(NodeOutcome::Again { .. })), "{outcome:?}");
    let outcome = run(&node(&hub, json!({"wait_seconds": 0})).unwrap(), state()).await;
    let Err(NodeError::Transient(why)) = outcome else { panic!("{outcome:?}") };
    assert!(why.contains("changed while it was read"), "{why}");
    // It was closed meanwhile.
    let (reviews, pull) = (format!("GET {REPO}/pulls/7/reviews"), format!("GET {REPO}/pulls/7"));
    hub.api.when(&reviews, &pull, 200, moved(json!({"state": "closed"})));
    hub.api.on(&format!("GET {REPO}/pulls/7/files"), 200, json!([at("abc123")]));
    for _ in 0..2 {
        assert!(matches!(run(&node(&hub, json!({})).unwrap(), state()).await, Err(NodeError::CancelRun(_))));
    }
}

#[tokio::test]
async fn known_secrets_are_masked_everywhere() {
    const SECRET: &str = "unit-test-read-change-0123456789";
    carrier_net::mask::masker().add(SECRET);
    let hub = reviewed().await;
    let files = [file(&format!("{SECRET}.rs"), &[&format!("+key = \"{SECRET}\"\n+other = \"token=kept\"")])];
    changed(&hub, json!({"title": SECRET, "body": format!("see {SECRET}")}), &files);
    hub.api.on(COMPARE, 200, compared(&files)).on(
        &format!("GET {REPO}/pulls/7/reviews"),
        200,
        json!([review("carrier-test[bot]", "COMMENTED", SECRET)]),
    );
    let result = read(&hub, json!({})).await;
    assert!(!result.to_string().contains(SECRET), "{result}");
    assert!(result["since"]["text"].as_str().unwrap().contains("+key = \"****\"\n+other = \"token=kept\"\n"));
}

#[tokio::test]
async fn errors_are_those_of_the_other_reads() {
    let hub = reviewed().await;
    let call = format!("GET {REPO}/pulls/7/files");
    let node = node(&hub, json!({"poll_seconds": 20})).unwrap();
    // Too many requests, or a GitHub that is down: later.
    for (call, status, body) in [
        (call.as_str(), 503, json!({})),
        (&call, 403, json!({"message": "You have exceeded a secondary rate limit."})),
        (COMPARE, 429, json!({})),
        ("POST /graphql", 200, json!({"errors": [{"type": "RATE_LIMITED", "message": "slow down"}]})),
    ] {
        let hub = reviewed().await;
        hub.api.on(call, status, body);
        let outcome = run(&self::node(&hub, json!({"poll_seconds": 20})).unwrap(), state()).await;
        let Ok(NodeOutcome::Again { after, .. }) = outcome else { panic!("{call}: {outcome:?}") };
        assert!((19..=20).contains(&after.as_secs()), "{after:?}");
    }
    hub.api.on(&call, 403, json!({"message": "Resource not accessible by integration"}));
    let error = fatal(run(&node, state()).await);
    assert!(error.contains("listing the files of the pull request failed: HTTP 403"), "{error}");
    hub.pulls(&[with(pull(), json!({"state": "closed"}))]);
    assert!(matches!(run(&node, state()).await, Err(NodeError::CancelRun(_))));
}

#[tokio::test]
async fn what_a_workflow_skips_is_skipped_in_the_new_part_too() {
    let hub = reviewed().await;
    let result = read(&hub, json!({"skip_diffs": {"add": ["b.*"]}})).await;
    let since = &result["since"];
    assert_eq!((&since["reason"], &since["files"][0]["reason"]), (&json!(null), &json!("configured")));
    assert!(!since["text"].as_str().unwrap().contains("+new"), "{since}");
}

#[tokio::test]
async fn it_needs_github_and_the_installation_of_the_repository() {
    let hub = Hub::blank(Default::default()).await;
    let error = fatal(run(&node(&hub, json!({})).unwrap(), state()).await);
    assert!(error.contains("GitHub is not configured on this carrier"), "{error}");

    // The event is about a repository of another installation.
    let hub = self::hub(&[file("a.rs", &["+1"])]).await;
    let event = json!({"trigger_payload": {"repo": "other/web", "pr_number": 1, "installation_id": "43"}});
    let node = node(&hub, json!({"repo": "acme/api", "number": 7})).unwrap();
    assert_eq!(done(run(&node, event).await)["step"]["number"], 7);
    let requests = hub.api.requests().await;
    let mut read = requests.iter().filter(|request| request.url.path().starts_with(REPO));
    assert!(read.all(|request| request.headers["authorization"] == "Bearer ghs_inst42"));
}

#[tokio::test]
async fn the_last_of_very_many_reviews_counts() {
    let hub = reviewed().await;
    let theirs = vec![review("someone", "COMMENTED", "Hm."); 99];
    for page in 1..=12 {
        let mut listed = theirs.clone();
        if page < 12 {
            listed.push(review("carrier-test[bot]", "APPROVED", "An old one."));
        } else {
            listed = vec![review("carrier-test[bot]", "CHANGES_REQUESTED", "The last one.")];
        }
        hub.api.on(&format!("GET {REPO}/pulls/7/reviews?per_page=100&page={page}"), 200, json!(listed));
    }
    assert_eq!(read(&hub, json!({})).await["previous"]["text"], "The last one.");
}

/// Carrier's reviews are on the pages `own` of `pages`. Returns what the step
/// found, and the pages it read.
async fn looked_at(pages: usize, own: &[usize]) -> (Value, Vec<usize>) {
    let hub = reviewed().await;
    let call = |page: usize| format!("GET {REPO}/pulls/7/reviews?per_page=100&page={page}");
    for page in 1..=pages {
        let mut listed = vec![review("someone", "COMMENTED", "Hm."); if page < pages { 100 } else { 3 }];
        if own.contains(&page) {
            listed[1] = review("carrier-test[bot]", "CHANGES_REQUESTED", &format!("On page {page}."));
            // Only comments on lines: it says nothing by itself.
            listed[2] = review("carrier-test[bot]", "COMMENTED", "");
        }
        hub.api.on(&call(page), 200, json!(listed));
    }
    let to = |page: usize, rel: &str| {
        format!("<https://api.github.com/repositories/1/pulls/7/reviews?per_page=100&page={page}>; rel=\"{rel}\"")
    };
    hub.api.link(&call(1), &format!("{}, {}", to(2, "next"), to(pages, "last")));
    let result = read(&hub, json!({})).await;
    let read = hub.api.requests().await.into_iter().filter(|request| request.url.path().ends_with("/reviews"));
    let page = |request: wiremock::Request| request.url.query()?.rsplit_once("page=")?.1.parse().ok();
    (result, read.filter_map(page).collect())
}

#[tokio::test]
async fn reviews_are_read_from_the_newest_back() {
    for (pages, own, found, read) in [
        (12, &[1, 3, 12][..], "On page 12.", &[1, 12][..]),
        (12, &[3, 10], "On page 10.", &[1, 12, 11, 10]),
        (3, &[1], "On page 1.", &[1, 3, 2]),
    ] {
        let (result, looked) = looked_at(pages, own).await;
        assert_eq!((&result["previous"]["text"], looked.as_slice()), (&json!(found), read));
    }
    assert_eq!(looked_at(3, &[]).await.0["since"]["reason"], "no_review");
    // Carrier may have said more on the pages it did not read.
    let (result, looked) = looked_at(12, &[1, 3]).await;
    assert_eq!((&result["since"]["reason"], looked.len()), (&json!("unknown"), 10));
}
