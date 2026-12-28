//! Runs the script of the shipped merge workflow, with a GitHub that is a
//! directory of answers.

use std::collections::BTreeMap;
use std::process::Command;

use super::*;

const BOT: &str = "acme-carrier[bot]";
const HEAD: &str = "abc123";
const RECORD: &str = "<!-- carrier:approved head=abc123 base=main -->\ncarrier validated it";
/// Answers with the file named like the path, and writes down what it is asked to do.
const GH: &str = r##"#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "pr list") echo 7 ;;
  "pr merge" | "workflow run") echo "$*" >>"$CALLS" ;;
  "api "*)
    path=${2%%\?*}; shift 2; filter=.
    while [ $# -gt 0 ]; do [ "$1" = --jq ] && { filter=$2; shift; }; shift; done
    file="$ANSWERS/${path//\//_}"
    [ -f "$file" ] || { echo "HTTP 500" >&2; exit 1; }
    jq -r "$filter" "$file" ;;
esac
"##;

/// The scripts of Actions have `jq`; a computer that builds carrier may not.
fn has_jq() -> bool {
    let found = Command::new("jq").arg("--version").output().is_ok();
    assert!(found || std::env::var_os("CI").is_none(), "jq is needed to test the merge workflow");
    found
}

fn comment(login: &str, body: &str, edited: bool) -> Value {
    let updated = if edited { "2026-12-28T11:00:00Z" } else { "2026-12-28T10:00:00Z" };
    json!({"user": {"login": login}, "body": body, "created_at": "2026-12-28T10:00:00Z", "updated_at": updated})
}

fn run_of(repo: &str, branch: &str, conclusion: &str, at: u32) -> Value {
    json!({"head_repository": {"full_name": repo}, "head_branch": branch, "conclusion": conclusion,
        "created_at": format!("2026-12-28T10:{at:02}:00Z")})
}

/// Pull request 7 as carrier approved it.
struct GitHub(BTreeMap<&'static str, Value>);

const PULL: &str = "pulls_7";
const EVENTS: &str = "issues_7_events";
const COMMENTS: &str = "issues_7_comments";
const RUNS: &str = "actions_workflows_ci.yml_runs";

impl GitHub {
    fn approved() -> Self {
        let pull = json!({"user": {"login": "dependabot[bot]"}, "base": {"ref": "main"},
            "head": {"ref": "dependabot/a", "sha": HEAD, "repo": {"full_name": "acme/api"}},
            "labels": [{"name": "carrier-approved"}]});
        let label = json!({"event": "labeled", "label": {"name": "carrier-approved"}, "actor": {"login": BOT}});
        Self(BTreeMap::from([
            (PULL, pull),
            (EVENTS, json!([label])),
            (COMMENTS, json!([comment("ada", "hi", false), comment(BOT, RECORD, false)])),
            (RUNS, json!({"workflow_runs": [run_of("acme/api", "dependabot/a", "success", 1)]})),
        ]))
    }

    fn with(mut self, key: &'static str, answer: Value) -> Self {
        self.0.insert(key, answer);
        self
    }

    /// What the script says, and what it did.
    fn merge(&self) -> (String, String) {
        let text = include_str!("../../../../packs/github/repository/dependabot-merge.yml");
        let file: Value = serde_norway::from_str(text).unwrap();
        let script = file["jobs"]["merge"]["steps"][0]["run"].as_str().unwrap();
        let place = tempfile::tempdir().unwrap();
        let at = |name: &str| place.path().join(name);
        for (key, answer) in &self.0 {
            std::fs::write(at(&format!("repos_acme_api_{key}")), answer.to_string()).unwrap();
        }
        std::fs::write(at("calls"), "").unwrap();
        std::fs::create_dir(at("bin")).unwrap();
        std::fs::write(at("bin/gh"), GH).unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(at("bin/gh"), executable).unwrap();
        let path = format!("{}:{}", at("bin").display(), std::env::var("PATH").unwrap());
        let done = Command::new("bash")
            .args(["-c", script])
            .env("PATH", path)
            .env("ANSWERS", place.path())
            .env("CALLS", at("calls"))
            .env("GITHUB_STEP_SUMMARY", at("summary"))
            .envs([("GH_REPO", "acme/api"), ("CARRIER_BOT", BOT), ("AUTHOR", "dependabot[bot]"), ("HEADS", "")])
            .envs([
                ("CI_WORKFLOW", "ci.yml"),
                ("BASE", "main"),
                ("BASE_FIXES", ""),
                ("AFTER_MERGE", ""),
                ("NUMBER", ""),
            ])
            .output()
            .unwrap();
        let said = String::from_utf8(done.stdout).unwrap();
        assert!(done.status.success(), "{said}{}", String::from_utf8_lossy(&done.stderr));
        (said, std::fs::read_to_string(at("calls")).unwrap())
    }

    fn refuses(self, why: &str) {
        let (said, calls) = self.merge();
        assert!(calls.is_empty() && said.contains(why), "{why}: {said}{calls}");
    }
}

#[test]
fn exactly_what_carrier_approved_is_merged() {
    if !has_jq() {
        return;
    }
    let (said, calls) = GitHub::approved().merge();
    assert_eq!(calls, "pr merge 7 --merge --match-head-commit abc123\n", "{said}");
    // The last record counts.
    let older = comment(BOT, "<!-- carrier:approved head=old base=main -->", false);
    let (_, calls) = GitHub::approved().with(COMMENTS, json!([older, comment(BOT, RECORD, false)])).merge();
    assert!(!calls.is_empty());
}

#[test]
fn an_approval_of_something_else_merges_nothing() {
    if !has_jq() {
        return;
    }
    let records = |comments: Value| GitHub::approved().with(COMMENTS, comments);
    // A push between the check and the label: whatever its committer's clock said.
    let pushed = "<!-- carrier:approved head=older base=main -->";
    records(json!([comment(BOT, RECORD, false), comment(BOT, pushed, false)])).refuses("approved another commit");
    let other_base = "<!-- carrier:approved head=abc123 base=staging -->";
    records(json!([comment(BOT, other_base, false)])).refuses("another base branch");
    records(json!([comment(BOT, RECORD, true)])).refuses("somebody edited");
    // Only the App says it, and only by itself.
    for forged in [comment("ada", RECORD, false), comment(BOT, &format!("ada wrote: {RECORD}"), false)] {
        records(json!([forged])).refuses("an earlier version of carrier approved it");
    }
    let (said, _) = records(json!([])).merge();
    assert!(said.contains("::warning::#7: an earlier version"), "{said}");
}

#[test]
fn labels_and_silence_are_no_approval() {
    if !has_jq() {
        return;
    }
    let label = json!({"event": "labeled", "label": {"name": "carrier-approved"}, "actor": {"login": "ada"}});
    GitHub::approved().with(EVENTS, json!([label])).refuses("not added by acme-carrier[bot]");
    for key in [EVENTS, COMMENTS, RUNS] {
        let mut github = GitHub::approved();
        github.0.remove(key);
        github.refuses("GitHub did not answer");
    }
}

#[test]
fn only_ci_of_this_repository_and_branch_counts() {
    if !has_jq() {
        return;
    }
    let runs = |runs: Value| GitHub::approved().with(RUNS, json!({"workflow_runs": runs}));
    let own = |conclusion: &str| run_of("acme/api", "dependabot/a", conclusion, 1);
    // Newer runs of the same commit, by somebody who made CI green.
    for foreign in [run_of("evil/api", "dependabot/a", "success", 9), run_of("acme/api", "other", "success", 9)] {
        runs(json!([foreign, own("failure")])).refuses("CI of abc123: failure");
        runs(json!([foreign])).refuses("CI of abc123: not done");
    }
    let deleted = with(own("success"), json!({"head_repository": null}));
    runs(json!([deleted])).refuses("not done");
    let (_, calls) = runs(json!([run_of("evil/api", "dependabot/a", "failure", 9), own("success")])).merge();
    assert!(!calls.is_empty());
}
