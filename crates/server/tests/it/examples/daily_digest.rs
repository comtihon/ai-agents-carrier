use carrier_core::json;
use carrier_core::model::RunStatus;

use super::world::{ended, World};

const SEARCH: &str = "GET api.github.com/search/issues";
const DIGEST: &str = "*Features*\n- <https://github.com/acme/backend/pull/1|#1> CSV export (ana)";

#[tokio::test]
async fn the_merged_pull_requests_are_summed_up_and_posted() {
    // A Wednesday looks back one day, a Monday over the weekend.
    let days = [("2026-12-16T08:00:00+00:00", "2026-12-15"), ("2026-12-14T08:00:00.123456+00:00", "2026-12-11")];
    for (at, since) in days {
        let world = World::new().await;
        let pull = |number: u32, title: &str, author: &str| {
            let url = format!("https://github.com/acme/backend/pull/{number}");
            json!({ "number": number, "title": title, "html_url": url, "user": { "login": author },
                    "labels": [{ "name": "feature" }] })
        };
        let found = [pull(1, "CSV export", "ana"), pull(2, "Rounding in totals", "bo")];
        world.on(SEARCH, 200, json!({ "total_count": 2, "items": found }));
        world.says("Pull requests merged since", DIGEST);

        let run = world.scheduled("daily-digest", at).await;
        ended(&run, RunStatus::Completed, &["window", "merged_prs", "digest", "post"], &[]);
        let search = &world.sent(SEARCH).await[0];
        let query = search.url.query_pairs().find(|(name, _)| name == "q").unwrap().1;
        assert_eq!(query, format!("repo:acme/backend is:pr is:merged merged:>={since}"));
        // The model gets the records, not a reference to them.
        let prompts = world.prompts().await;
        assert_eq!(prompts.len(), 1);
        for part in [&format!("merged since {since}:"), "CSV export", "Rounding in totals", "\"bo\""] {
            assert!(prompts[0].contains(part), "{part}: {}", prompts[0]);
        }
        let post = ("C0ENGDIGEST".to_owned(), format!("*Merged since {since}*\n{DIGEST}"));
        assert_eq!(world.posts().await, [post]);
        world.all_expected();
    }
}

#[tokio::test]
async fn a_digest_without_github_says_so() {
    let world = World::new().await;
    // Not one of those that are tried again after a while.
    world.on(SEARCH, 403, json!({ "message": "API rate limit exceeded" }));
    world.says("Pull requests merged since", "Could not read GitHub today.");
    let run = world.scheduled("daily-digest", "2026-12-16T08:00:00+00:00").await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    assert!(run.state["merged_prs"]["error"].as_str().unwrap().contains("403"), "{:?}", run.state);
    assert!(world.prompts().await[0].contains("403"));
    assert!(world.posts().await[0].1.ends_with("Could not read GitHub today."));
}
