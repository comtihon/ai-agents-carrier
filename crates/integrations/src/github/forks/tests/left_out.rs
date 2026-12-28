//! What becomes of files that an update left out, also in the updates after it.

use super::gate::{BUMPED, CI, EVIL, OLD};
use super::*;

const RELEASE: &str = ".github/workflows/release.yml";
const NEW: &str = ".github/workflows/new.yml";

/// Nobody is asked: no issue, label or comment.
async fn asks_nobody(fork: &Forked) {
    let calls = fork.hub.writes().await;
    assert!(!calls.iter().any(|call| call.contains("/issues")), "{calls:?}");
}

#[tokio::test]
async fn a_refused_file_stays_out_of_this_update_and_the_next_ones() {
    let fork = Forked::gated(EVIL).await;
    assert_eq!(fork.waits().await, ["fix"]);
    // The branch begins at a commit that has the fork's version already.
    assert_eq!(fork.has(&fork.branch(), CI).as_deref(), Some(OLD));
    assert_eq!(fork.has(&fork.branch(), "a").as_deref(), Some("upstream"));
    fork.merge().await;
    assert_eq!(fork.has("staging", "b").as_deref(), Some("fork"));

    // The merge base has upstream's version now. Neither that one nor a later
    // one comes, nobody is asked, and there is no conflict.
    let later = [format!("{EVIL}# more\n"), BUMPED.to_owned(), OLD.replace("v4", "v9")];
    for (count, content) in later.iter().enumerate() {
        let night = format!("night {count}");
        fork.upstream(&[(CI, Some(content)), ("a", Some(&night))]);
        assert_eq!(fork.waits().await.len(), count + 2);
        assert!(fork.body().contains(CI), "{}", fork.body());
        fork.merge().await;
        assert_eq!(fork.has("staging", CI).as_deref(), Some(OLD));
        assert_eq!(fork.has("staging", "a").as_deref(), Some(night.as_str()));
        assert!(!fork.git().ever_had(CI, content));
    }
    // An update without news about it does not mention it.
    fork.upstream(&[("a", Some("last"))]);
    fork.waits().await;
    assert!(!fork.body().contains(CI) && !fork.brief().contains(CI));
    assert!(!fork.git().ever_had(CI, EVIL) && !fork.hub.started().contains(&"check".to_owned()));
    asks_nobody(&fork).await;
}

#[tokio::test]
async fn a_reviewer_is_asked_once_about_a_file() {
    let fork = Forked::with(&[(CI, OLD), (RELEASE, OLD)]).await;
    fork.upstream(&[(CI, Some(BUMPED))]);
    fork.waits().await;
    fork.check_said(false);
    assert_eq!(fork.waits().await, ["check", "fix"]);
    assert!(fork.body().contains("v5 does not exist"), "{}", fork.body());
    fork.hub.ended(RunStatus::Completed);

    // The pull request is still open, and another file changes: that one only.
    fork.upstream(&[(RELEASE, Some(BUMPED))]);
    assert_eq!(fork.waits().await, ["check", "fix", "check"]);
    let files = fork.hub.starter.requests()[2].state["trigger_payload"]["change"]["files"].clone();
    assert_eq!(files, json!([RELEASE]));
    fork.check_said(true);
    assert_eq!(fork.waits().await.len(), 4);
    let branch = fork.branch();
    assert_eq!(fork.has(&branch, CI).as_deref(), Some(OLD));
    assert_eq!(fork.has(&branch, RELEASE).as_deref(), Some(BUMPED));
    assert!(fork.body().contains("v5 does not exist") && !fork.body().contains(RELEASE), "{}", fork.body());
    // It is one pull request all the time.
    assert_eq!(fork.git().pulls.len(), 1);
    fork.merge().await;
    assert_eq!(fork.has("staging", CI).as_deref(), Some(OLD));
    asks_nobody(&fork).await;
}

#[tokio::test]
async fn new_and_deleted_files_are_left_out_like_changed_ones() {
    let fork = Forked::with(&[(CI, OLD), (RELEASE, OLD)]).await;
    fork.upstream(&[(NEW, Some(EVIL)), (RELEASE, None)]);
    fork.waits().await;
    let branch = fork.branch();
    // It may be `release.yml` under another name.
    assert_eq!((fork.has(&branch, NEW), fork.has(&branch, RELEASE).as_deref()), (None, Some(OLD)));
    assert!(fork.body().contains(&format!("- `{RELEASE}`: `upstream deleted it")), "{}", fork.body());
    fork.merge().await;
    fork.upstream(&[(NEW, Some(BUMPED)), ("a", Some("2"))]);
    fork.waits().await;
    fork.merge().await;
    assert_eq!((fork.has("staging", NEW), fork.has("staging", RELEASE).as_deref()), (None, Some(OLD)));
    assert!(!fork.git().ever_had(NEW, EVIL) && !fork.git().ever_had(NEW, BUMPED));

    // Alone, a file that goes runs nothing.
    let fork = Forked::with(&[(CI, OLD), (RELEASE, OLD)]).await;
    fork.upstream(&[(RELEASE, None)]);
    fork.waits().await;
    assert_eq!((fork.has(&fork.branch(), RELEASE), fork.body().contains(RELEASE)), (None, false));
}

#[tokio::test]
async fn a_file_somebody_took_over_follows_upstream_again() {
    let fork = Forked::gated(EVIL).await;
    fork.waits().await;
    fork.merge().await;
    fork.push("staging", &[(CI, Some(EVIL))]);
    let next = format!("{EVIL}      - uses: actions/checkout@v4\n");
    fork.upstream(&[(CI, Some(&next))]);
    fork.waits().await;
    // Its next change has to pass like that of any other file.
    assert!(fork.body().contains(CI) && !fork.git().ever_had(CI, &next));
    fork.merge().await;
    fork.push("staging", &[(CI, Some(&next))]);
    fork.upstream(&[(CI, Some(&next.replace("v4", "v5")))]);
    assert_eq!(fork.waits().await.last().unwrap(), "check");
}

/// Changed or deleted in the fork: that decision stands, in every update.
#[tokio::test]
async fn the_forks_own_files_stay() {
    let action = ".github/actions/setup/action.yml";
    let own = format!("{OLD}      - run: make\n");
    let fork = Forked::with(&[(CI, OLD), (RELEASE, OLD), (action, "1")]).await;
    fork.push("staging", &[(CI, Some(&own)), (RELEASE, None), (action, Some("own"))]);
    for content in [EVIL, BUMPED] {
        fork.upstream(&[(CI, Some(content)), (RELEASE, Some(content)), (action, Some(content))]);
        fork.waits().await;
        assert!(fork.body().contains(": this fork changed or deleted it"), "{}", fork.body());
        fork.merge().await;
        let now = [CI, RELEASE, action].map(|path| fork.has("staging", path));
        assert_eq!(now, [Some(own.clone()), None, Some("own".into())]);
    }
    assert!(!fork.hub.started().contains(&"check".to_owned()));
}

#[tokio::test]
async fn people_and_agents_read_what_was_left_out() {
    let fork = Forked::with(&[(CI, OLD)]).await;
    let strange = ".github/workflows/x`@team`.yml";
    let tip = fork.upstream(&[(CI, Some(EVIL)), (strange, Some(EVIL))]);
    fork.waits().await;
    let body = fork.body();
    assert!(body.contains(&format!("- [`{CI}`](")), "{body}");
    assert!(body.contains(&format!("/upstream/api/blob/{tip}/%2Egithub/workflows/ci%2Eyml): `")), "{body}");
    assert!(body.contains("keys or items changed`"), "{body}");
    // A name cannot leave its code.
    assert!(body.contains("`.github/workflows/x'@team'.yml`"), "{body}");
    let brief = fork.brief();
    assert!(brief.starts_with("acme/api gets upstream/api main\n"), "{brief}");
    assert!(brief.contains("Left out of this update on purpose") && brief.contains(&format!("`{CI}`")), "{brief}");
    assert!(brief.contains("proposed_change") && !brief.contains("curl"), "{brief}");
}

/// GitHub follows files that were moved, and could put anything anywhere.
#[tokio::test]
async fn a_merge_of_github_counts_only_with_the_right_files() {
    let fork = Forked::gated(EVIL).await;
    fork.waits().await;
    let mut mixed = fork.git().files_of("staging").clone();
    mixed.insert("moved".into(), ("100644".into(), "followed".into()));
    let mut wrong = mixed.clone();
    wrong.insert(CI.into(), ("100644".into(), EVIL.into()));
    fork.git().tested = Some(wrong);
    assert_eq!(fork.sync().await["status"], "merged");
    assert_eq!(fork.has(&fork.branch(), CI).as_deref(), Some(OLD));
    assert_eq!(fork.has(&fork.branch(), "moved"), None);
    fork.push("staging", &[("b", Some("again"))]);
    fork.git().tested = Some(mixed);
    fork.sync().await;
    assert_eq!(fork.has(&fork.branch(), "moved").as_deref(), Some("followed"));
    assert!(!fork.git().ever_had(CI, EVIL));
}

/// A listed fork without changes is moved without a pull request, unless it
/// gets something upstream never had: that has to be validated.
#[tokio::test]
async fn a_fork_without_changes_gets_a_run_when_something_is_left_out() {
    let only = || json!({"mode": "only", "repositories": ["acme/api"]});
    let fork = Forked::gated(EVIL).await;
    fork.push("staging", &[("b", Some("1"))]);
    waiting(fork.look(only()).await);
    assert_eq!((fork.hub.started(), fork.git().pulls.len()), (vec!["fix".to_owned()], 1));
    fork.merge().await;
    assert!(!fork.git().ever_had(CI, EVIL));

    // Also behind a protected branch, where upstream's own commit needs none.
    for (content, runs) in [(OLD, 0), (EVIL, 1)] {
        let fork = Forked::gated(content).await;
        fork.push("staging", &[("b", Some("1"))]);
        fork.git().is_protected = true;
        fork.look(only()).await.unwrap();
        assert_eq!(fork.hub.started().len(), runs);
    }
}
