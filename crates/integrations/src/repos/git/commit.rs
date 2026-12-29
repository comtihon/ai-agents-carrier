//! Commits, made without a working copy, and pushing them.

use carrier_core::Result;

use super::super::target::check_ref;
use super::{Call, FileChanges, Session, Signature};

impl Session {
    /// Store `content`; its id.
    pub async fn hash(&self, content: &[u8]) -> Result<String> {
        self.line(&["hash-object", "-w", "--stdin"], Call { input: Some(content), ..Call::default() }).await
    }

    /// A commit on top of `parent` with `content` at `path`; `None` removes
    /// the file.
    pub async fn commit(
        &self,
        parent: &str,
        path: &str,
        content: Option<&[u8]>,
        message: &str,
        author: Signature<'_>,
    ) -> Result<String> {
        let blob = match content {
            Some(content) => Some(self.hash(content).await?),
            None => None,
        };
        self.commit_files(Some(parent), &[(path.to_owned(), blob)], message, author).await
    }

    /// A commit with these changes on top of `parent`; without one, the first.
    pub async fn commit_files(
        &self,
        parent: Option<&str>,
        changes: &FileChanges,
        message: &str,
        author: Signature<'_>,
    ) -> Result<String> {
        let index = self.path("index");
        let env = [("GIT_INDEX_FILE", index.as_str())];
        let with = |input| Call { input, env: &env, ..Call::default() };
        self.in_repo(&["read-tree", parent.unwrap_or("--empty")], with(None)).await?;
        let mut entries = Vec::new();
        for (path, blob) in changes {
            match (blob, parent) {
                (Some(blob), _) => entries.push(format!("100644 {blob}\t{path}\0")),
                // Mode 0 removes the entry.
                (None, Some(parent)) => entries.push(format!("0 {}\t{path}\0", "0".repeat(parent.len()))),
                (None, None) => {}
            }
        }
        let entries = entries.concat();
        self.in_repo(&["update-index", "-z", "--index-info"], with(Some(entries.as_bytes()))).await?;
        let tree = self.line(&["write-tree"], with(None)).await?;
        let env = [
            ("GIT_AUTHOR_NAME", author.name),
            ("GIT_AUTHOR_EMAIL", author.email),
            ("GIT_COMMITTER_NAME", "carrier"),
            ("GIT_COMMITTER_EMAIL", author.email),
        ];
        let call = Call { input: Some(message.as_bytes()), env: &env, ..Call::default() };
        let mut arguments = vec!["commit-tree", &tree];
        arguments.extend(parent.into_iter().flat_map(|parent| ["-p", parent]));
        arguments.extend(["-F", "-"]);
        self.line(&arguments, call).await
    }

    /// Push `commit` as the new head of `branch`.
    pub async fn push(&self, commit: &str, branch: &str) -> Result<()> {
        let refspec = format!("{commit}:refs/heads/{}", check_ref(branch)?);
        self.in_repo(&["push", "-q", "--no-verify", "--", &self.target.url, &refspec], Call::default()).await?;
        Ok(())
    }
}
