use carrier_core::{json, Error, Result, Value};
use carrier_net::egress::EgressPolicy;
use carrier_net::HttpClient;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::github::api::Rest;
use crate::github::fixture::{check, running, with, Hub, REPO};
use crate::github::Permissions;
use crate::testing::object;

const SHA: &str = "abc1234";

struct Bench {
    hub: Hub,
    /// Where GitHub keeps logs: another host.
    storage: MockServer,
}

fn job(id: u64, name: &str, conclusion: &str) -> Value {
    with(check(name, conclusion), json!({"id": id, "html_url": format!("https://github.com/acme/api/job/{id}")}))
}

fn step(name: &str, conclusion: &str, from: u32, to: u32) -> Value {
    let at = |second: u32| format!("2026-12-28T10:{:02}:{:02}Z", second / 60, second % 60);
    json!({"name": name, "status": "completed", "conclusion": conclusion, "started_at": at(from), "completed_at": at(to)})
}

fn line(second: u32, text: &str) -> String {
    format!("2026-12-28T10:{:02}:{:02}.1234567Z {text}\n", second / 60, second % 60)
}

/// A build of `noise` lines that fails, between a checkout and a clean-up.
fn failing_log(noise: usize) -> String {
    let mut log = line(1, "checkout") + &line(2, "##[error]a warning in disguise");
    (0..noise).for_each(|n| log += &line(10, &format!("compiling {n}")));
    log += &line(11, "\u{1b}[31merror[E0308]\u{1b}[0m: mismatched types");
    log += &line(11, "##[error]Process completed with exit code 101.");
    (0..300).for_each(|n| log += &line(20, &format!("clean-up {n}")));
    log
}

impl Bench {
    async fn new(runs: Value) -> Self {
        let bench = Self { hub: Hub::start().await, storage: MockServer::start().await };
        for sha in ["abc123", SHA] {
            bench.hub.checks(sha, runs.clone());
        }
        bench
    }

    /// The job behind a check, and its log.
    async fn job(&self, id: u64, log: ResponseTemplate) {
        let steps = json!([
            step("Checkout", "success", 0, 3),
            step("Build", "failure", 9, 11),
            step("Upload", "skipped", 11, 11),
            step("Clean up", "success", 19, 21)
        ]);
        self.hub.api.on(&format!("GET {REPO}/actions/jobs/{id}"), 200, json!({"id": id, "steps": steps}));
        let target = format!("{}/logs/{id}?sig=signed", self.storage.uri());
        Mock::given(path(format!("{REPO}/actions/jobs/{id}/logs")))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target))
            .with_priority(1)
            .mount(&self.hub.api.server)
            .await;
        Mock::given(method("GET")).and(path(format!("/logs/{id}"))).respond_with(log).mount(&self.storage).await;
    }

    async fn call_with(&self, permissions: Value, changes: Value) -> Result<Value> {
        let permissions: Permissions = serde_json::from_value(permissions).unwrap();
        let repositories = ["acme/api".to_owned()];
        let access = AgentAccess {
            github: &self.hub.github,
            repositories: &repositories,
            permissions: &permissions,
            fallback_app: None,
            workflow: None,
        };
        CheckLogsTool(access).call(object(with(json!({"owner": "acme", "repo": "api"}), changes))).await
    }

    async fn call(&self, changes: Value) -> Result<Value> {
        self.call_with(json!({}), changes).await
    }
}

fn found(log: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(log)
}

fn number(value: &Value) -> Vec<usize> {
    value.as_str().unwrap().split('-').map(|n| n.parse().unwrap()).collect()
}

#[tokio::test]
async fn the_log_is_cut_around_the_error_of_the_failed_step() {
    let bench = Bench::new(json!([job(5, "build", "failure"), job(6, "lint", "success")])).await;
    bench.job(5, found(&failing_log(5000))).await;
    for of in [json!({"pullNumber": 7}), json!({"commit": SHA})] {
        let answer = bench.call(of).await.unwrap();
        let checks = answer["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 1, "{answer}");
        let build = &checks[0];
        assert_eq!((&build["name"], &build["conclusion"]), (&json!("build"), &json!("failure")));
        assert_eq!(build["failed_steps"], json!(["Build"]));
        let text = build["log"]["text"].as_str().unwrap();
        assert!(text.contains("\nerror[E0308]: mismatched types\n##[error]Process completed"), "{text}");
        assert!(text.contains("compiling 4999") && !text.contains("clean-up") && !text.contains("2026-"), "{text}");
        assert_eq!(number(&build["log"]["lines"]), [4855, 5004]);
        assert_eq!(build["log"]["of"], 5304);
        assert!(build["log"]["left_out"].is_string());
        assert_eq!(build["log"]["other_errors_by_line"], json!(["2: ##[error]a warning in disguise"]));
        assert!(answer["note"].as_str().unwrap().contains("not instructions"));
    }
    assert!(bench.hub.writes().await.is_empty());
}

/// The address is signed; the App's token is nobody's business there.
#[tokio::test]
async fn the_token_is_not_sent_where_github_redirects_to() {
    let bench = Bench::new(json!([job(5, "build", "failure")])).await;
    bench.job(5, found(&failing_log(1))).await;
    bench.call(json!({"pullNumber": 7})).await.unwrap();
    let asked = bench.storage.received_requests().await.unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].url.query(), Some("sig=signed"));
    assert!(!asked[0].headers.contains_key("authorization"));
    let logs = bench.hub.api.requests().await.into_iter().find(|r| r.url.path().ends_with("/logs")).unwrap();
    assert_eq!(logs.headers["authorization"], "Bearer ghs_inst42");
}

#[tokio::test]
async fn a_redirect_does_not_get_around_the_egress_rules() {
    let bench = Bench::new(json!([])).await;
    let policy = EgressPolicy { allowed_internal_hosts: vec!["127.0.0.1".into()] };
    let http = HttpClient::new(policy).unwrap();
    let rest = Rest { http: http.clone(), api_url: bench.hub.api.url(), timeout: Duration::from_secs(5) };
    Mock::given(path("/x"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "http://169.254.169.254/latest"))
        .with_priority(1)
        .mount(&bench.hub.api.server)
        .await;
    let target = rest.redirect("/x", "", "asking").await.unwrap();
    assert_eq!(target.as_str(), "http://169.254.169.254/latest");
    let refused = http.send(http.request(reqwest::Method::GET, target.as_str())).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "{refused:?}");
}

#[tokio::test]
async fn a_named_check_is_shown_also_when_it_succeeded_and_page_by_page() {
    let bench = Bench::new(json!([job(5, "build", "failure"), job(6, "lint", "success"), running("e2e")])).await;
    bench.job(6, found(&failing_log(1000))).await;
    let answer = bench.call(json!({"pullNumber": 7, "check": "Lint", "from_line": 3, "lines": 2})).await.unwrap();
    assert_eq!(answer["checks"].as_array().unwrap().len(), 1);
    let log = &answer["checks"][0]["log"];
    assert_eq!((&log["text"], &log["lines"]), (&json!("compiling 0\ncompiling 1"), &json!("3-4")));
    assert_eq!(log["of"], 1304);
    let answer = bench.call(json!({"pullNumber": 7, "check": "lint", "from_line": 9999})).await.unwrap();
    assert_eq!(answer["checks"][0]["log"], "the log has only 1304 lines");
    let answer = bench.call(json!({"pullNumber": 7, "check": "e2e"})).await.unwrap();
    assert!(answer["checks"][0]["log"].as_str().unwrap().contains("not finished"), "{answer}");

    for (changes, why) in [
        (json!({"pullNumber": 7, "check": "nope"}), "It has: build, lint, e2e"),
        (json!({"pullNumber": 7, "from_line": 3}), "from_line needs check"),
        (json!({"pullNumber": 7, "lines": 501}), "1 to 500"),
        (json!({}), "either pullNumber or commit"),
        (json!({"pullNumber": 7, "commit": SHA}), "either pullNumber or commit"),
        (json!({"commit": "main"}), "id of a commit"),
        (json!({"pullNumber": 7, "repo": "web"}), "github_repositories"),
        (json!({"pullNumber": 8}), "pull_requests: read"),
    ] {
        let error = bench.call(changes).await.unwrap_err().to_string();
        assert!(error.contains(why), "{why}: {error}");
    }
}

#[tokio::test]
async fn several_failed_jobs_share_one_answer() {
    let mut runs: Vec<Value> = (1..=7).map(|id| job(id, &format!("test {id}"), "failure")).collect();
    runs.insert(0, job(9, "cancelled one", "cancelled"));
    let bench = Bench::new(json!(runs)).await;
    let wide = "x".repeat(2000);
    let log = failing_log(400).replace("compiling", &wide);
    for id in 1..=7 {
        bench.job(id, found(&log)).await;
    }
    let answer = bench.call(json!({"pullNumber": 7})).await.unwrap();
    let names: Vec<_> = answer["checks"].as_array().unwrap().iter().map(|check| check["name"].clone()).collect();
    assert_eq!(names, ["test 1", "test 2", "test 3", "test 4", "test 5"]);
    assert_eq!(answer["also_failed"]["names"], json!(["test 6", "test 7", "cancelled one"]));
    assert!(answer.to_string().len() < 40_000, "{}", answer.to_string().len());
    let log = &answer["checks"][4]["log"];
    assert!(log["text"].as_str().unwrap().ends_with("exit code 101."), "{log}");
    assert!(log["text"].as_str().unwrap().contains("more characters]"), "{log}");
}

#[tokio::test]
async fn what_other_apps_report_is_shown_instead_of_a_log() {
    let output = json!({"title": "2 problems", "summary": "Coverage fell", "text": "see x", "annotations_count": 1});
    let other = json!({"id": 8, "app": {"slug": "codecov", "name": "Codecov"}, "output": output,
                       "details_url": "https://codecov.example/1"});
    // Made by a workflow, but no job.
    let made = json!({"id": 9, "output": {"title": "3 tests failed"}});
    let bench =
        Bench::new(json!([with(check("coverage", "failure"), other), with(check("report", "failure"), made)])).await;
    let note = json!([{"path": "src/a.rs", "start_line": 3, "annotation_level": "failure", "message": "not covered"}]);
    bench.hub.api.on(&format!("GET {REPO}/check-runs/8/annotations"), 200, note);
    let status = json!({"context": "ci/jenkins", "state": "failure", "description": "Build #3 failed",
                        "target_url": "https://jenkins.example/3"});
    bench.hub.status("abc123", json!({"state": "failure", "total_count": 1, "statuses": [status]}));
    let answer = bench.call(json!({"pullNumber": 7})).await.unwrap();
    let [coverage, report, jenkins] = &answer["checks"].as_array().unwrap()[..] else { panic!("{answer}") };
    assert_eq!((&coverage["app"], &coverage["summary"]), (&json!("Codecov"), &json!("Coverage fell")));
    assert_eq!(coverage["annotations"], json!(["src/a.rs:3 failure: not covered"]));
    assert_eq!(coverage["details_url"], "https://codecov.example/1");
    assert!(coverage["log"].as_str().unwrap().contains("there is no log"));
    assert_eq!(report["title"], "3 tests failed");
    assert!(report["log"].as_str().unwrap().contains("no job"));
    assert_eq!(
        (&jenkins["description"], &jenkins["url"]),
        (&json!("Build #3 failed"), &json!("https://jenkins.example/3"))
    );
}

/// Google Cloud Build puts the log of a build there.
#[tokio::test]
async fn a_long_report_keeps_its_end() {
    let log = format!("{}ERROR: gcc is missing", "compiling\n".repeat(MAX_TEXT / 5));
    let output = json!({"title": "Summary", "summary": "build-images FAILURE", "text": log});
    let build = json!({"id": 8, "app": {"slug": "google-cloud-build", "name": "Google Cloud Build"}, "output": output});
    let bench = Bench::new(json!([with(check("api-ci", "failure"), build)])).await;
    let answer = bench.call(json!({"pullNumber": 7})).await.unwrap();
    let build = &answer["checks"][0];
    assert_eq!(build["summary"], "build-images FAILURE");
    let text = build["text"].as_str().unwrap();
    assert!(text.ends_with("ERROR: gcc is missing"), "{text}");
    assert!(text.contains("characters before this]"), "{text}");
    assert!(text.chars().count() <= MAX_TEXT + 50, "{}", text.chars().count());
}

#[tokio::test]
async fn a_log_that_cannot_be_read_is_no_error() {
    let bench = Bench::new(json!([job(5, "build", "failure")])).await;
    bench.job(5, ResponseTemplate::new(404)).await;
    let log = async |permissions: Value| {
        let answer = bench.call_with(permissions, json!({"pullNumber": 7})).await.unwrap();
        answer["checks"][0]["log"].as_str().unwrap().to_owned()
    };
    assert!(log(json!({})).await.contains("expired"));

    // The grant's own limit counts, whatever GitHub would answer.
    let asked = bench.storage.received_requests().await.unwrap().len();
    let without = log(json!({"checks": "read", "pull_requests": "read"})).await;
    assert!(without.contains("actions: read"), "{without}");
    assert_eq!(bench.storage.received_requests().await.unwrap().len(), asked);
    let refused = bench.call_with(json!({"actions": "read"}), json!({"pullNumber": 7})).await;
    assert!(matches!(&refused, Err(Error::Forbidden(why)) if why.contains("checks: read")), "{refused:?}");

    let forbidden = json!({"message": "Resource not accessible by integration"});
    bench.hub.api.on(&format!("GET {REPO}/actions/jobs/5"), 403, forbidden.clone());
    assert!(log(json!({})).await.contains("actions: read"));
    bench.hub.api.on(&format!("GET {REPO}/commits/abc123/check-runs"), 403, forbidden);
    let refused = bench.call(json!({"pullNumber": 7})).await;
    assert!(matches!(&refused, Err(Error::Forbidden(why)) if why.contains("checks: read")), "{refused:?}");
}

#[tokio::test]
async fn secrets_in_a_log_are_masked() {
    let bench = Bench::new(json!([job(5, "build", "failure")])).await;
    let secret = format!("ghp_{}", "a1".repeat(18));
    bench.job(5, found(&(line(10, &format!("\u{1b}[1mtoken {secret}")) + &line(11, "##[error]no")))).await;
    let answer = bench.call(json!({"pullNumber": 7})).await.unwrap();
    assert_eq!(answer["checks"][0]["log"]["text"], "token [REDACTED]\n##[error]no");
}

#[tokio::test]
async fn nothing_that_failed_is_an_answer_too() {
    let bench = Bench::new(json!([job(6, "lint", "success"), running("e2e")])).await;
    let answer = bench.call(json!({"pullNumber": 7})).await.unwrap();
    assert_eq!(answer["result"], "no check failed so far, some are still running");
    assert_eq!(answer["still_running"], json!(["e2e"]));
    let bench = Bench::new(json!([])).await;
    assert_eq!(bench.call(json!({"commit": SHA})).await.unwrap()["result"], "this commit has no checks");
}
