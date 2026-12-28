//! The working directory of a session: where it is, how a machine syncs it
//! with the run's archive, and what the agent changed in it.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use carrier_core::ports::WorkspaceArchives;
use carrier_core::{json, Object, Value};
use regex::Regex;

use crate::model::Runner;
use crate::text::pattern;

const POD_DIR: &str = "/workspace";
static NOT_IN_A_NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"[^A-Za-z0-9_.-]"));

fn separator(runner: &Runner) -> &'static str {
    if runner.os == "win32" {
        "\\"
    } else {
        "/"
    }
}

fn root(runner: &Runner) -> &str {
    runner.labels.get("workspace").map_or("", |w| w.trim_end_matches(['/', '\\']))
}

/// The directory a run gets: the pod's own, or one below the workspace the
/// machine reported.
pub(super) fn session_dir(runner: Option<&Runner>, run_id: &str) -> Result<String, String> {
    let Some(runner) = runner else { return Ok(POD_DIR.into()) };
    let root = root(runner);
    if root.is_empty() {
        return Err(format!(
            "machine '{}' did not report a workspace (acp-web-proxy older than 0.2?); set agent_input.acp_cwd on the \
             agent to a directory on that machine",
            runner.title()
        ));
    }
    Ok(format!("{root}{}{}", separator(runner), NOT_IN_A_NAME.replace_all(run_id, "_")))
}

/// `config.workspace` of `_proxy/launch`: signed URLs of the run's archive for
/// a machine that has no access to the bucket itself. `Ok(None)` without an
/// `s3` add-on; `Err` says why it is not synced.
pub(super) async fn sync_config(
    archives: &dyn WorkspaceArchives,
    extra: &Object,
    runner: &Runner,
    dir: &str,
) -> Result<Option<(Value, String)>, String> {
    let text = |key: &str| extra.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (bucket, path) = (text("s3_bucket"), text("s3_path").trim_matches('/'));
    if bucket.is_empty() || path.is_empty() {
        return Ok(None);
    }
    let root = root(runner);
    if root.is_empty() || !dir.starts_with(&format!("{root}{}", separator(runner))) {
        let root = if root.is_empty() { "(none reported)" } else { root };
        return Err(format!("{dir} is outside the machine's workspace {root}"));
    }
    let exclude = extra.get("workspace_exclude").and_then(Value::as_array).into_iter().flatten();
    let exclude: Vec<String> = exclude.filter_map(Value::as_str).filter(|e| !e.is_empty()).map(str::to_owned).collect();
    let signed = archives.sign(bucket, path, &exclude).await.map_err(|e| e.to_string())?;
    let mut config = signed.to_value();
    config["dir"] = dir.into();
    Ok(Some((config, signed.uri)))
}

/// Net changes of the workspace since the step started.
#[derive(Debug, Default)]
pub(super) struct FileLog {
    /// Where the archive is, when the directory is synced.
    pub uri: Option<String>,
    pub restore: Option<String>,
    pub uploaded: bool,
    truncated: bool,
    added: BTreeSet<String>,
    modified: BTreeSet<String>,
    deleted: BTreeSet<String>,
}

impl FileLog {
    /// A `_proxy/workspace` notification; returns why an upload failed.
    pub fn follow(&mut self, params: &Value) -> Option<String> {
        match params["event"].as_str() {
            Some("uploaded") => {
                self.uploaded = true;
                self.merge(&params["changes"]);
                None
            }
            Some("unchanged") => None,
            _ => Some(params["error"].as_str().unwrap_or("no reason given").to_owned()),
        }
    }

    fn merge(&mut self, changes: &Value) {
        let paths = |kind: &str| {
            let list = changes[kind].as_array().into_iter().flatten();
            list.filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
        };
        self.truncated |= changes["truncated"] == true;
        for path in paths("added") {
            if self.deleted.remove(&path) {
                self.modified.insert(path);
            } else {
                self.added.insert(path);
            }
        }
        for path in paths("modified") {
            if !self.added.contains(&path) {
                self.modified.insert(path);
            }
        }
        for path in paths("deleted") {
            if !self.added.remove(&path) {
                self.modified.remove(&path);
                self.deleted.insert(path);
            }
        }
    }

    /// What the proxy did to the directory when the agent started.
    pub fn restored(&mut self, how: &str) -> String {
        self.restore = Some(how.to_owned());
        let uri = self.uri.as_deref().unwrap_or("its archive");
        match how {
            "restored" => format!("workspace restored from {uri}"),
            "empty" => "workspace starts empty (nothing uploaded yet)".into(),
            "kept" => "workspace kept from the previous launch".into(),
            "replaced" => format!("workspace replaced by a newer archive from {uri}"),
            other => format!("workspace: {other}"),
        }
    }

    /// The `workspace` field of the agent's output.
    pub fn report(&self) -> Option<Value> {
        let uri = self.uri.as_ref()?;
        let mut changes = json!({ "added": self.added, "modified": self.modified, "deleted": self.deleted });
        if self.truncated {
            changes["truncated"] = true.into();
        }
        let mut report = json!({ "path": uri, "uploaded": self.uploaded, "changes": changes });
        if let Some(restore) = &self.restore {
            report["restore"] = restore.clone().into();
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(os: &str, workspace: &str) -> Runner {
        let labels = if workspace.is_empty() { json!({}) } else { json!({ "workspace": workspace }) };
        serde_json::from_value(json!({ "id": "m", "name": "box", "os": os, "labels": labels })).unwrap()
    }

    #[test]
    fn every_run_has_its_own_directory() {
        assert_eq!(session_dir(None, "r").unwrap(), "/workspace");
        assert_eq!(session_dir(Some(&machine("linux", "/home/me/ws/")), "a:b/1").unwrap(), "/home/me/ws/a_b_1");
        assert_eq!(session_dir(Some(&machine("win32", "C:\\ws\\")), "r").unwrap(), "C:\\ws\\r");
        assert!(session_dir(Some(&machine("linux", "")), "r").unwrap_err().contains("did not report a workspace"));
    }

    #[test]
    fn changes_are_net_against_the_start() {
        let mut log = FileLog { uri: Some("gs://b/w.tar.gz".into()), ..FileLog::default() };
        let upload = |changes: Value| json!({ "event": "uploaded", "changes": changes });
        log.follow(&upload(json!({ "added": ["new", "gone"], "modified": ["old"], "deleted": ["back"] })));
        log.follow(&upload(
            json!({ "added": ["back"], "modified": ["new"], "deleted": ["gone", "old"], "truncated": true }),
        ));
        assert_eq!(log.follow(&json!({ "event": "unchanged" })), None);
        assert_eq!(log.follow(&json!({ "event": "failed", "error": "403" })).unwrap(), "403");
        assert_eq!(
            log.report().unwrap(),
            json!({ "path": "gs://b/w.tar.gz", "uploaded": true, "changes": {
                "added": ["new"], "modified": ["back"], "deleted": ["old"], "truncated": true,
            } })
        );
    }
}
