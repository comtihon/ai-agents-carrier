//! acme/api, a fork of upstream/api, with real commits: what a merge base is
//! after an update was merged cannot be told by a script.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use percent_encoding::percent_decode_str;

use super::*;

/// Path → mode and content.
pub type Files = BTreeMap<String, (String, String)>;
type Answer = Option<(u16, Value)>;

/// Something that looks like an id of git.
fn id(of: &impl Hash) -> String {
    let part = |salt: u8| {
        let mut hasher = DefaultHasher::new();
        (salt, of).hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    [part(0), part(1), part(2)[..8].to_owned()].concat()
}

#[derive(Clone)]
struct Commit {
    parents: Vec<String>,
    files: Files,
}

#[derive(Default)]
pub struct Repository {
    commits: BTreeMap<String, Commit>,
    trees: BTreeMap<String, Files>,
    blobs: BTreeMap<String, String>,
    pub branches: BTreeMap<String, String>,
    /// Upstream's `main`.
    pub upstream: String,
    /// Every commit a branch of the fork ever was at.
    tips: Vec<String>,
    pub pulls: Vec<Value>,
    /// GitHub puts this into every tree it is asked for.
    pub smuggled: Option<(String, String)>,
    /// What GitHub makes of the pull request, instead of a merge by files.
    pub tested: Option<Files>,
    pub lists_all: bool,
    pub is_protected: bool,
}

fn change(files: &mut Files, changes: &[(&str, Option<&str>)]) {
    for (path, content) in changes {
        match content {
            Some(content) => drop(files.insert((*path).to_owned(), ("100644".to_owned(), (*content).to_owned()))),
            None => drop(files.remove(*path)),
        }
    }
}

impl Repository {
    fn commit(&mut self, parents: &[&str], files: Files) -> String {
        let sha = id(&(parents, &files, self.commits.len()));
        let parents = parents.iter().map(|parent| (*parent).to_owned()).collect();
        self.tree(&files);
        self.commits.insert(sha.clone(), Commit { parents, files });
        sha
    }

    fn tree(&mut self, files: &Files) -> String {
        self.blobs.extend(files.values().map(|(_, content)| (id(content), content.clone())));
        self.trees.insert(id(files), files.clone());
        id(files)
    }

    fn ancestors(&self, sha: &str) -> BTreeSet<String> {
        let (mut found, mut open) = (BTreeSet::new(), vec![sha.to_owned()]);
        while let Some(sha) = open.pop() {
            open.extend(self.commits[&sha].parents.iter().cloned());
            found.insert(sha);
        }
        found
    }

    fn merge_base(&self, a: &str, b: &str) -> String {
        let common: BTreeSet<String> = self.ancestors(a).intersection(&self.ancestors(b)).cloned().collect();
        let is_best = |sha: &&String| !common.iter().any(|other| other != *sha && self.ancestors(other).contains(*sha));
        common.iter().find(is_best).unwrap().clone()
    }

    /// The last commit the fork and upstream have in common.
    pub fn last_common(&self) -> String {
        self.merge_base(&self.branches["staging"], &self.upstream)
    }

    /// A merge by whole files; `None` when both changed one.
    fn merged(&self, a: &str, b: &str) -> Option<Files> {
        let base = &self.commits[&self.merge_base(a, b)].files;
        let (a, b) = (&self.commits[a].files, &self.commits[b].files);
        let mut merged = Files::new();
        for path in a.keys().chain(b.keys()) {
            let [old, a, b] = [base, a, b].map(|files| files.get(path));
            let file = if a == b || b == old { a } else { (a == old).then_some(b)? };
            merged.extend(file.map(|file| (path.clone(), file.clone())));
        }
        Some(merged)
    }

    fn point(&mut self, branch: &str, sha: &str) {
        self.branches.insert(branch.to_owned(), sha.to_owned());
        self.tips.push(sha.to_owned());
    }

    pub fn files_of(&self, branch: &str) -> &Files {
        &self.commits[&self.branches[branch]].files
    }

    /// Whether some branch ever had `content` at `path`.
    pub fn ever_had(&self, path: &str, content: &str) -> bool {
        self.tips.iter().any(|sha| self.commits[sha].files.get(path).is_some_and(|(_, now)| now == content))
    }

    fn shown(&mut self, at: usize) -> Value {
        let mut pr = self.pulls[at].clone();
        let [head, base] = ["head", "base"].map(|side| self.branches[pr[side]["ref"].as_str().unwrap()].clone());
        pr["head"]["sha"] = json!(head);
        let merged = self.tested.clone().or_else(|| self.merged(&base, &head));
        pr["mergeable"] = json!(merged.is_some());
        pr["merge_commit_sha"] = merged.map_or(Value::Null, |files| self.commit(&[&base, &head], files).into());
        pr
    }

    fn answer(&mut self, method: &str, path: &[&str], body: &Value) -> Answer {
        let of = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let missing = || Some((404, json!({"message": "Not Found"})));
        let commit_of = |sha: &str, commit: &Commit| {
            let parents: Vec<Value> = commit.parents.iter().map(|sha| json!({"sha": sha})).collect();
            json!({"sha": sha, "tree": {"sha": id(&commit.files)}, "parents": parents, "commit": {"message": "x"}})
        };
        Some(match (method, path) {
            ("GET", ["git", "ref", "heads", branch @ ..]) => match self.branches.get(&branch.join("/")) {
                Some(sha) => (200, json!({"object": {"sha": sha}})),
                None => return missing(),
            },
            ("GET", ["branches", ..]) => (200, json!({"protected": self.is_protected && path[1] == "staging"})),
            ("GET", ["git", "matching-refs", ..]) => (200, json!([])),
            ("GET", ["commits", _, "check-runs"]) => (200, json!({"check_runs": []})),
            ("GET", ["commits", _, "status"]) => (200, json!({"state": "pending", "total_count": 0, "statuses": []})),
            ("GET", ["git", "commits", sha] | ["commits", sha]) => (200, commit_of(sha, self.commits.get(*sha)?)),
            ("GET", ["git", "blobs", sha]) => {
                (200, json!({"encoding": "base64", "content": STANDARD.encode(&self.blobs[*sha])}))
            }
            ("GET", ["git", "trees", sha]) => {
                let entry = |(path, (mode, content)): (&String, &(String, String))| {
                    let kind = if mode == "160000" { "commit" } else { "blob" };
                    json!({"path": path, "mode": mode, "type": kind, "sha": id(content)})
                };
                let entries: Vec<Value> = self.trees[*sha].iter().map(entry).collect();
                (200, json!({"truncated": !self.lists_all, "tree": entries}))
            }
            ("GET", ["compare", range]) => {
                let (base, head) = range.split_once("...").unwrap();
                let behind = self.ancestors(base).difference(&self.ancestors(head)).count();
                let merge_base = self.merge_base(base, head);
                (200, json!({"behind_by": behind, "merge_base_commit": {"sha": merge_base}}))
            }
            ("POST", ["git", "trees"]) => {
                let mut files = self.trees[&of(&body["base_tree"])].clone();
                for entry in body["tree"].as_array().unwrap() {
                    let content = entry["content"].as_str().map(str::to_owned);
                    match content.or_else(|| self.blobs.get(&of(&entry["sha"])).cloned()) {
                        Some(content) => drop(files.insert(of(&entry["path"]), (of(&entry["mode"]), content))),
                        None => drop(files.remove(&of(&entry["path"]))),
                    }
                }
                if let Some((path, content)) = &self.smuggled {
                    files.insert(path.clone(), ("100644".to_owned(), content.clone()));
                }
                (201, json!({"sha": self.tree(&files)}))
            }
            ("POST", ["git", "commits"]) => {
                let parents: Vec<String> = body["parents"].as_array().unwrap().iter().map(of).collect();
                let files = self.trees[&of(&body["tree"])].clone();
                (201, json!({"sha": self.commit(&parents.iter().map(String::as_str).collect::<Vec<_>>(), files)}))
            }
            ("POST", ["git", "refs"]) => {
                let branch = of(&body["ref"]).replace("refs/heads/", "");
                if self.branches.contains_key(&branch) {
                    return Some((422, json!({"message": "Reference already exists"})));
                }
                self.point(&branch, &of(&body["sha"]));
                (201, json!({}))
            }
            ("PATCH", ["git", "refs", "heads", branch @ ..]) => {
                let (branch, sha) = (branch.join("/"), of(&body["sha"]));
                if !self.ancestors(&sha).contains(&self.branches[&branch]) {
                    return Some((422, json!({"message": "Update is not a fast forward"})));
                }
                self.point(&branch, &sha);
                (200, json!({}))
            }
            ("GET", ["pulls", "closed"]) => {
                let closed = self.pulls.iter().filter(|pr| pr["state"] == "closed");
                (200, closed.cloned().collect::<Vec<_>>().into())
            }
            ("GET", ["pulls"]) => {
                let open: Vec<usize> = (0..self.pulls.len()).filter(|at| self.pulls[*at]["state"] == "open").collect();
                (200, open.into_iter().map(|at| self.shown(at)).collect::<Vec<_>>().into())
            }
            ("POST", ["pulls"]) => {
                let side = |branch: &Value| json!({"ref": branch, "repo": {"full_name": "acme/api"}});
                let number = 7 + self.pulls.len();
                let new = json!({"number": number, "title": body["title"], "body": body["body"],
                    "html_url": format!("https://github.com/acme/api/pull/{number}"),
                    "head": side(&body["head"]), "base": side(&body["base"])});
                self.pulls.push(with(fork_update(), new));
                (201, self.shown(self.pulls.len() - 1))
            }
            (_, ["pulls", number]) => {
                let at = number.parse::<usize>().unwrap() - 7;
                if method == "PATCH" {
                    self.pulls[at] = with(self.pulls[at].clone(), body.clone());
                }
                (200, self.shown(at))
            }
            ("POST" | "DELETE", ["issues", _, "labels" | "comments", ..]) => (200, json!([])),
            _ => return None,
        })
    }
}

/// The fork, and carrier with the App for workflow files.
pub struct Forked {
    pub hub: Hub,
    repository: Arc<Mutex<Repository>>,
}

impl Forked {
    /// Both begin with `files`; then each changes the file `a` or `b`.
    pub async fn with(files: &[(&str, &str)]) -> Self {
        let mut repository = Repository { lists_all: true, ..Default::default() };
        let mut all = Files::new();
        change(&mut all, &[("a", Some("1")), ("b", Some("1"))]);
        change(&mut all, &files.iter().map(|(path, content)| (*path, Some(*content))).collect::<Vec<_>>());
        let first = repository.commit(&[], all);
        repository.upstream.clone_from(&first);
        repository.point("staging", &first);
        let hub = Hub::with_second_app().await;
        hub.fork();
        let repository = Arc::new(Mutex::new(repository));
        let served = Arc::clone(&repository);
        hub.api.serve(move |request| {
            let path = percent_decode_str(request.url.path()).decode_utf8().unwrap().into_owned();
            let mut repository = served.lock().unwrap();
            if path == "/repos/upstream/api/git/ref/heads/main" {
                return Some((200, json!({"object": {"sha": repository.upstream}})));
            }
            // `/repos/acme/api` itself is in the script.
            let mut path: Vec<&str> = path.strip_prefix("/repos/acme/api/")?.split('/').collect();
            if request.url.query().is_some_and(|query| query.contains("state=closed")) {
                path.push("closed");
            }
            let body = serde_json::from_slice(&request.body).unwrap_or_default();
            repository.answer(request.method.as_str(), &path, &body)
        });
        let fork = Self { hub, repository };
        fork.push("staging", &[("b", Some("fork"))]);
        fork.upstream(&[("a", Some("upstream"))]);
        fork
    }

    pub fn git(&self) -> MutexGuard<'_, Repository> {
        self.repository.lock().unwrap()
    }

    /// A new commit of upstream.
    pub fn upstream(&self, changes: &[(&str, Option<&str>)]) -> String {
        let mut git = self.git();
        let last = git.upstream.clone();
        let mut files = git.commits[&last].files.clone();
        change(&mut files, changes);
        git.upstream = git.commit(&[&last], files);
        git.upstream.clone()
    }

    /// Upstream has the file with this mode.
    pub fn upstream_mode(&self, path: &str, mode: &str) {
        let sha = self.upstream(&[(path, Some("x"))]);
        let mut git = self.git();
        let mut commit = git.commits[&sha].clone();
        commit.files.get_mut(path).unwrap().0 = mode.to_owned();
        git.tree(&commit.files);
        git.commits.insert(sha, commit);
    }

    /// Somebody pushes to a branch of the fork.
    pub fn push(&self, branch: &str, changes: &[(&str, Option<&str>)]) {
        let mut git = self.git();
        let last = git.branches[branch].clone();
        let mut files = git.commits[&last].files.clone();
        change(&mut files, changes);
        let commit = git.commit(&[&last], files);
        git.point(branch, &commit);
    }

    /// The branch of the latest pull request.
    pub fn branch(&self) -> String {
        self.git().pulls.last().unwrap()["head"]["ref"].as_str().unwrap().to_owned()
    }

    pub fn body(&self) -> String {
        self.git().pulls.last().unwrap()["body"].as_str().unwrap().to_owned()
    }

    /// What the agents of the latest run were told.
    pub fn brief(&self) -> String {
        let requests = self.hub.starter.requests();
        requests.last().unwrap().state["trigger_payload"]["brief"].as_str().unwrap().to_owned()
    }

    /// The content of a file on a branch of the fork.
    pub fn has(&self, branch: &str, path: &str) -> Option<String> {
        self.git().files_of(branch).get(path).map(|(_, content)| content.clone())
    }

    async fn step(&self, step: Value) -> Value {
        let kind = GitHubStep::new(self.hub.github.clone(), self.hub.effects.clone());
        let node = build(&kind, with(json!({"id": "s", "type": "github"}), step), json!([])).unwrap();
        let number = self.git().pulls.last().unwrap()["number"].clone();
        let state = json!({"trigger_payload": {"repo": "acme/api", "pr_number": number, "installation_id": "42"}});
        let mut scratch = None;
        loop {
            match node.run(NodeContext { scratch, ..context(state.clone()) }).await {
                Ok(NodeOutcome::Again { scratch: next, .. }) => scratch = Some(next),
                outcome => break done(outcome)["s"]["result"].clone(),
            }
        }
    }

    /// `sync_branch` on the pull request.
    pub async fn sync(&self) -> Value {
        self.step(json!({"operation": "sync_branch"})).await
    }

    /// The run merges, everybody agrees, and the fork's branch moves.
    pub async fn merge(&self) {
        let report = self.sync().await;
        assert!(["merged", "up_to_date"].contains(&report["status"].as_str().unwrap()), "{report}");
        let head = json!({"operation": "forward_base", "expected_head_sha": report["head_sha"]});
        assert_eq!(self.step(head).await["status"], "moved");
        self.git().pulls.last_mut().unwrap()["state"] = json!("closed");
        self.git().pulls.last_mut().unwrap()["merged_at"] = json!("2026-01-01T00:00:00Z");
        self.hub.ended(RunStatus::Completed);
    }
}
