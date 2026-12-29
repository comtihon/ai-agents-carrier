//! A hardened git client.
//!
//! `git` runs as a child process with an argument list, never a shell, in a
//! private temporary directory, and reads the fetched commit with plumbing
//! commands: there is no working tree, so a symlink, a `.gitattributes`
//! filter, a hook or a submodule in the repository can do nothing. A change is
//! built with plumbing too (`hash-object`, an index file, `write-tree`,
//! `commit-tree`).
//!
//! On every call: only `https` and `ssh`, no redirects, no credential helpers,
//! no prompts, no system or user configuration, checks of received objects.
//! The host is resolved and checked like any outbound request and the
//! connection pinned to the checked address, so that DNS cannot change in
//! between. git ignores settings it does not know, so a git too old for these
//! is refused. A token travels in an environment variable, never on the command
//! line or in the URL; host keys must match the configured ones.

mod commit;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{Error, Result};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::OnceCell;

use super::model::RepoProblem;
use super::target::{check_ref, is_commit, Scheme, Target, PROTOCOLS};
use crate::shared::json::cut;

const NULL_DEVICE: &str = if cfg!(windows) { "nul" } else { "/dev/null" };
/// Major and minor version of git.
pub(super) type Version = (u32, u32);
/// The first git that reads settings from `GIT_CONFIG_COUNT`.
const READS_SETTINGS: Version = (2, 31);
/// The first git that knows `http.curloptResolve`.
const PINS_HTTPS: Version = (2, 37);
/// Of the installed git, which does not change while carrier runs.
static INSTALLED: OnceCell<Version> = OnceCell::const_new();
const FETCHED: &str = "refs/carrier/fetched";
const MAX_OUTPUT: usize = 64 << 20;
const MAX_ERROR: usize = 600;

/// How much of a repository is read.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub files: usize,
    pub file_bytes: usize,
    pub total_bytes: usize,
}

impl Limits {
    /// Of a repository somebody else fills.
    pub const SHARED: Self = Self { files: 500, file_bytes: 256 << 10, total_bytes: 8 << 20 };
    /// Of one that takes everything carrier has.
    pub const EXPORT: Self = Self { files: 5000, file_bytes: 1 << 20, total_bytes: 48 << 20 };
}

/// Files to write (git's id of the content) or, with `None`, to remove.
pub(super) type FileChanges = [(String, Option<String>)];

/// Credentials in plain text, for one operation.
#[derive(Default)]
pub(super) enum Credentials {
    #[default]
    None,
    Token {
        username: Option<String>,
        token: String,
    },
    Ssh {
        private_key: String,
        known_hosts: String,
    },
}

/// One file of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct File {
    pub path: String,
    /// Git's id of the content.
    pub blob: String,
    pub content: Vec<u8>,
}

/// Who changed a file.
#[derive(Debug, Clone, Copy)]
pub(super) struct Signature<'a> {
    pub name: &'a str,
    /// Of author and committer.
    pub email: &'a str,
}

/// A private git directory for one operation.
pub(super) struct Session {
    dir: TempDir,
    target: Target,
    credentials: Credentials,
    pinned: Option<String>,
    timeout: Duration,
}

#[derive(Default)]
struct Call<'a> {
    input: Option<&'a [u8]>,
    env: &'a [(&'a str, &'a str)],
    max_output: Option<usize>,
}

fn temporary(error: std::io::Error) -> Error {
    Error::Unavailable(format!("cannot prepare a directory for git: {error}"))
}

fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(content.as_bytes())
}

fn quoted(argument: &str) -> String {
    format!("'{}'", argument.replace('\'', r"'\''"))
}

/// `git version 2.39.3 (Apple Git-146)`.
pub(super) fn parse_version(text: &str) -> Option<Version> {
    let mut parts = text.trim().strip_prefix("git version ")?.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

impl Session {
    /// Fails when the installed git would ignore the protections above.
    pub async fn open(
        target: Target,
        credentials: Credentials,
        pinned: Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix("carrier-repo-").tempdir().map_err(temporary)?;
        for name in ["no-hooks", "home"] {
            std::fs::create_dir(dir.path().join(name)).map_err(temporary)?;
        }
        if let Credentials::Ssh { private_key, known_hosts } = &credentials {
            write_private(&dir.path().join("known_hosts"), &format!("{}\n", known_hosts.trim())).map_err(temporary)?;
            write_private(&dir.path().join("id_key"), &format!("{}\n", private_key.trim())).map_err(temporary)?;
        }
        let session = Self { dir, target, credentials, pinned, timeout };
        session.check_version(*INSTALLED.get_or_try_init(|| session.version()).await?)?;
        session.git(&["init", "-q", "--bare", &session.path("repo.git")], Call::default()).await?;
        Ok(session)
    }

    async fn version(&self) -> Result<Version> {
        let output = self.git(&["--version"], Call::default()).await?;
        let text = String::from_utf8_lossy(&output);
        parse_version(&text)
            .ok_or_else(|| Error::Unavailable(format!("cannot tell the version of git from '{}'", cut(&text, 80))))
    }

    /// Whether a git of this version connects only where it is told to.
    pub(super) fn check_version(&self, installed: Version) -> Result<()> {
        let pins_https = self.target.scheme == Scheme::Https && self.pinned.is_some();
        let needed = if pins_https { PINS_HTTPS } else { READS_SETTINGS };
        if installed >= needed {
            return Ok(());
        }
        let ((major, minor), (needs_major, needs_minor)) = (installed, needed);
        Err(Error::Unavailable(format!(
            "git {major}.{minor} is too old to connect safely to '{}': it cannot be held to the checked address; \
             install git {needs_major}.{needs_minor} or newer in the carrier image",
            self.target.host
        )))
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }

    fn config(&self) -> Vec<(String, String)> {
        let mut config: Vec<(String, String)> = [
            ("core.hooksPath", self.path("no-hooks").as_str()),
            ("core.fsmonitor", "false"),
            ("core.symlinks", "false"),
            ("credential.helper", ""),
            ("http.followRedirects", "false"),
            ("protocol.allow", "never"),
            ("transfer.fsckObjects", "true"),
            ("submodule.recurse", "false"),
            ("fetch.recurseSubmodules", "false"),
            ("commit.gpgSign", "false"),
            ("gc.auto", "0"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        config.extend(PROTOCOLS.iter().map(|p| (format!("protocol.{p}.allow"), "always".to_owned())));
        if let (Scheme::Https, Some(ip)) = (self.target.scheme, &self.pinned) {
            let ip = if ip.contains(':') { format!("[{ip}]") } else { ip.clone() };
            let port = self.target.port.unwrap_or(443);
            config.push(("http.curloptResolve".into(), format!("{}:{port}:{ip}", self.target.host)));
        }
        if let Credentials::Token { username, token } = &self.credentials {
            let user = username.as_deref().unwrap_or("x-access-token");
            let basic = STANDARD.encode(format!("{user}:{token}"));
            config.push(("http.extraHeader".into(), format!("Authorization: Basic {basic}")));
        }
        config
    }

    fn ssh_command(&self) -> String {
        let mut arguments = vec!["ssh".to_owned(), "-F".into(), NULL_DEVICE.into()];
        let mut option = |text: String| arguments.extend(["-o".to_owned(), text]);
        for text in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "IdentitiesOnly=yes",
            "ConnectTimeout=15",
            "ForwardAgent=no",
            "ClearAllForwardings=yes",
            "PermitLocalCommand=no",
            "UpdateHostKeys=no",
        ] {
            option(text.to_owned());
        }
        option(format!("UserKnownHostsFile={}", self.path("known_hosts")));
        option(format!("GlobalKnownHostsFile={NULL_DEVICE}"));
        if let Some(ip) = &self.pinned {
            option(format!("HostName={ip}"));
            option(format!("HostKeyAlias={}", self.target.host));
        }
        arguments.extend(["-i".to_owned(), self.path("id_key")]);
        arguments.iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" ")
    }

    pub(super) fn environment(&self) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = [
            ("HOME", self.path("home").as_str()),
            ("LC_ALL", "C"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_ASKPASS", ""),
            ("SSH_ASKPASS", ""),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", NULL_DEVICE),
            ("GIT_ALLOW_PROTOCOL", PROTOCOLS.join(":").as_str()),
            ("GIT_PROTOCOL_FROM_USER", "0"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        // The last four: processes do not start on Windows without them.
        for name in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "USERPROFILE"] {
            env.extend(std::env::var(name).ok().map(|value| (name.to_owned(), value)));
        }
        let config = self.config();
        env.insert("GIT_CONFIG_COUNT".into(), config.len().to_string());
        for (i, (name, value)) in config.into_iter().enumerate() {
            env.insert(format!("GIT_CONFIG_KEY_{i}"), name);
            env.insert(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        if self.target.scheme == Scheme::Ssh {
            env.insert("GIT_SSH_COMMAND".into(), self.ssh_command());
            env.insert("GIT_SSH_VARIANT".into(), "ssh".into());
        }
        env
    }

    /// Error output that is safe to show.
    pub(super) fn cleaned(&self, output: &str) -> String {
        let mut text = output.trim().to_owned();
        let secret = match &self.credentials {
            Credentials::None => "",
            Credentials::Token { token, .. } => token,
            Credentials::Ssh { private_key, .. } => private_key,
        };
        if !secret.is_empty() {
            text = text.replace(secret, "********");
        }
        let words: Vec<_> = text.split("Authorization: Basic ").collect();
        let mut clean = words[0].to_owned();
        for rest in &words[1..] {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            clean.push_str("Authorization: ********");
            clean.push_str(&rest[end..]);
        }
        cut(&clean, MAX_ERROR)
    }

    async fn git(&self, arguments: &[&str], call: Call<'_>) -> Result<Vec<u8>> {
        let name = arguments[0];
        let failed = |why: String| Error::Upstream(format!("git {name} failed: {why}"));
        let mut child = Command::new("git")
            .args(arguments)
            .current_dir(self.dir.path())
            .env_clear()
            .envs(self.environment())
            .envs(call.env.iter().copied())
            .stdin(if call.input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Error::Unavailable("git is not installed in this carrier image".into()),
                _ => failed(error.to_string()),
            })?;
        let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let limit = call.max_output.unwrap_or(MAX_OUTPUT);
        let write = async {
            if let (Some(mut stdin), Some(input)) = (stdin, call.input) {
                // git may stop reading; its exit status says why.
                let _ = stdin.write_all(input).await;
            }
        };

        let read_error = async {
            let mut text = Vec::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut text).await;
            }
            text
        };
        let work = async {
            let ((), output, error) = tokio::join!(write, read_up_to(stdout, limit), read_error);
            // Closing the pipe early makes git stop.
            (child.wait().await, output, error)
        };
        let Ok((status, output, error)) = tokio::time::timeout(self.timeout, work).await else {
            return Err(Error::Upstream(format!("git {name} timed out after {}s", self.timeout.as_secs())));
        };
        let output = output.map_err(|e| failed(e.to_string()))?;
        if output.len() > limit {
            return Err(Error::Upstream(format!("git {name} returned more than {limit} bytes")));
        }
        let status = status.map_err(|e| failed(e.to_string()))?;
        if status.success() {
            return Ok(output);
        }
        let why = self.cleaned(&String::from_utf8_lossy(&error));
        Err(failed(if why.is_empty() { status.to_string() } else { why }))
    }

    async fn in_repo(&self, arguments: &[&str], call: Call<'_>) -> Result<Vec<u8>> {
        // Through the environment, so that errors name the actual command.
        let git_dir = self.path("repo.git");
        let env: Vec<_> = call.env.iter().copied().chain([("GIT_DIR", git_dir.as_str())]).collect();
        self.git(arguments, Call { env: &env, ..call }).await
    }

    async fn line(&self, arguments: &[&str], call: Call<'_>) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.in_repo(arguments, call).await?).trim().to_owned())
    }

    /// Fetch a branch, tag or commit, without its history; the commit.
    pub async fn fetch(&self, git_ref: &str) -> Result<String> {
        let git_ref = git_ref.trim();
        let force = if is_commit(git_ref) { "" } else { "+" };
        let git_ref = if force.is_empty() { git_ref } else { check_ref(git_ref)? };
        let refspec = format!("{force}{git_ref}:{FETCHED}");
        let options = ["--depth", "1", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head", "--"];
        let arguments = [&["fetch", "-q"][..], &options, &[&self.target.url, &refspec]].concat();
        self.in_repo(&arguments, Call::default()).await?;
        let commit = self.line(&["rev-parse", "--verify", &format!("{FETCHED}^{{commit}}")], Call::default()).await?;
        if !is_commit(&commit) {
            return Err(Error::Upstream("could not read the fetched commit".into()));
        }
        Ok(commit)
    }

    /// [`Self::fetch`] for a repository carrier may be the first to write to:
    /// `None` while it has no branch at all.
    pub async fn head(&self, git_ref: &str) -> Result<Option<String>> {
        match self.fetch(git_ref).await {
            Ok(commit) => Ok(Some(commit)),
            Err(error) => {
                let arguments = ["ls-remote", "--heads", "--", &self.target.url];
                // A branch that is missing beside others is a wrong setting.
                match self.in_repo(&arguments, Call::default()).await {
                    Ok(heads) if heads.is_empty() => Ok(None),
                    _ => Err(error),
                }
            }
        }
    }

    /// Path and content id of every regular file of `commit` under `root`.
    pub async fn tree(&self, commit: &str, root: &str) -> Result<BTreeMap<String, String>> {
        let root = root.trim_matches('/');
        let mut arguments = vec!["ls-tree", "-r", "-l", "-z", "--full-tree", commit, "--"];
        arguments.extend(Some(root).filter(|root| !root.is_empty()));
        let listing = self.in_repo(&arguments, Call::default()).await?;
        let entries = listing.split(|b| *b == 0).filter_map(Entry::parse).filter(|entry| entry.kind == "blob");
        Ok(entries.map(|entry| (entry.path, entry.blob.to_owned())).collect())
    }

    /// The regular files of `commit` under `root` that end in one of
    /// `suffixes`, and why others were left out.
    pub async fn snapshot(
        &self,
        commit: &str,
        root: &str,
        suffixes: &[&str],
        limits: Limits,
    ) -> Result<(Vec<File>, Vec<RepoProblem>)> {
        let root = root.trim_matches('/');
        let mut arguments = vec!["ls-tree", "-r", "-l", "-z", "--full-tree", commit, "--"];
        arguments.extend(Some(root).filter(|root| !root.is_empty()));
        let listing = self.in_repo(&arguments, Call::default()).await?;
        let (mut files, mut problems, mut total) = (Vec::<File>::new(), Vec::new(), 0);
        for entry in listing.split(|b| *b == 0).filter_map(Entry::parse) {
            let lower = entry.path.to_lowercase();
            if !suffixes.iter().any(|suffix| lower.ends_with(suffix)) {
                continue;
            }
            let problem = if entry.kind != "blob" || !matches!(entry.mode, "100644" | "100755") {
                Some("not a regular file (symlink or submodule); skipped".to_owned())
            } else if entry.size > limits.file_bytes {
                Some(format!("larger than {} KiB; skipped", limits.file_bytes >> 10))
            } else if files.len() >= limits.files {
                Some(format!("more than {} files; skipped", limits.files))
            } else if total + entry.size > limits.total_bytes {
                Some(format!("repository content over {} MiB; skipped", limits.total_bytes >> 20))
            } else {
                None
            };
            match problem {
                Some(error) => problems.push(RepoProblem { path: entry.path, error }),
                None => {
                    total += entry.size;
                    files.push(File { path: entry.path, blob: entry.blob.to_owned(), content: Vec::new() });
                }
            }
        }
        if !files.is_empty() {
            self.read_contents(&mut files, limits).await?;
        }
        Ok((files, problems))
    }

    async fn read_contents(&self, files: &mut [File], limits: Limits) -> Result<()> {
        let wanted: String = files.iter().map(|file| format!("{}\n", file.blob)).collect();
        let max_output = Some(limits.total_bytes + 1024 * (files.len() + 1));
        let call = Call { input: Some(wanted.as_bytes()), max_output, ..Call::default() };
        let output = self.in_repo(&["cat-file", "--batch"], call).await?;
        let mut rest = output.as_slice();
        for file in files {
            // "<id> blob <size>\n<content>\n"
            let content = rest.iter().position(|b| *b == b'\n').and_then(|end| {
                let header = std::str::from_utf8(&rest[..end]).ok()?;
                let size: usize = header.strip_prefix(&file.blob)?.strip_prefix(" blob ")?.parse().ok()?;
                let content = rest.get(end + 1..end + 1 + size)?;
                rest = rest.get(end + 2 + size..)?;
                Some(content.to_vec())
            });
            let missing = || Error::Upstream(format!("unexpected object for {}", file.path));
            file.content = content.ok_or_else(missing)?;
        }
        Ok(())
    }

    /// Git's id of the file at `path`, if there is one.
    pub async fn blob_of(&self, commit: &str, path: &str) -> Result<Option<String>> {
        let listing =
            self.in_repo(&["ls-tree", "-l", "-z", "--full-tree", commit, "--", path], Call::default()).await?;
        let entry = listing.split(|b| *b == 0).find_map(Entry::parse);
        Ok(entry.filter(|entry| entry.kind == "blob").map(|entry| entry.blob.to_owned()))
    }

    /// The text of the file with id `blob`, which was fetched.
    pub async fn text(&self, blob: &str) -> Result<String> {
        let output = self.in_repo(&["cat-file", "blob", blob], Call::default()).await?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    #[cfg(test)]
    pub(super) fn directory(&self) -> std::path::PathBuf {
        self.dir.path().to_owned()
    }
}

async fn read_up_to(pipe: Option<tokio::process::ChildStdout>, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(limit as u64 + 1).read_to_end(&mut output).await?;
    }
    Ok(output)
}

/// A line of `ls-tree -l`.
struct Entry<'a> {
    mode: &'a str,
    kind: &'a str,
    blob: &'a str,
    size: usize,
    path: String,
}

impl<'a> Entry<'a> {
    fn parse(record: &'a [u8]) -> Option<Self> {
        let tab = record.iter().position(|b| *b == b'\t')?;
        let mut fields = std::str::from_utf8(&record[..tab]).ok()?.split_whitespace();
        Some(Self {
            mode: fields.next()?,
            kind: fields.next()?,
            blob: fields.next()?,
            // "-" for what is not a file.
            size: fields.next()?.parse().unwrap_or(0),
            path: String::from_utf8_lossy(&record[tab + 1..]).into_owned(),
        })
    }
}
