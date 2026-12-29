//! Proposing files to a repository as pull requests, one for each branch that
//! needs some. Those branches are never written to.

use carrier_core::{json, Object, Result, Value};
use carrier_workflow::packs::setups::{NeedStatus, Proposal, ProposedFile};

use super::files::{Snapshot, WORKFLOWS};
use super::needs::{Place, Plan};
use super::GitHubSetups;
use crate::github::api::{Installation, NewPull, Repo};
use crate::github::apps::Needs;
use crate::github::limits::{Place as Target, Unusable};
use crate::shared::json::text;

/// Branches of proposals begin with this.
pub(in crate::github) const BRANCH: &str = "carrier/setup-github";
const TITLE: &str = "ci: add the files carrier needs here";

fn body(files: &[ProposedFile]) -> String {
    let list: Vec<String> = files.iter().map(|file| format!("- `{}`", file.path)).collect();
    format!(
        "Files the setup you chose in carrier needs in this repository:\n\n{}\n\nThe comments in \
         them say what they do. Please check the values before you merge. Nothing changes until then.",
        list.join("\n")
    )
}

impl GitHubSetups {
    /// A proposal for `base` that is still open.
    pub(super) async fn open_proposal(&self, main: &Installation, repo: &Repo, base: &str) -> Result<Option<Value>> {
        let ours = |pr: &Value| {
            // Anybody can call a branch of a fork like that.
            text(&pr["head"]["ref"]).starts_with(BRANCH)
                && text(&pr["base"]["ref"]) == base
                && text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
        };
        Ok(main.open_pulls(repo).await?.into_iter().find(ours))
    }

    pub(super) async fn propose_in(&self, place: &Place<'_>, options: &Object) -> Result<Vec<Proposal>> {
        let repo = Repo::parse(place.target)?;
        let main = self.github.client_for("", place.target).await?;
        let plans = match self.plans(&main, &repo, place, options).await? {
            Ok(plans) => plans,
            Err(detail) => return Ok(vec![Proposal { target: place.target.into(), url: None, detail }]),
        };
        let mut proposals = Vec::new();
        for plan in plans {
            proposals.push(self.propose_plan(&main, &repo, place.target, plan).await?);
        }
        Ok(proposals)
    }

    async fn propose_plan(&self, main: &Installation, repo: &Repo, target: &str, plan: Plan) -> Result<Proposal> {
        let said = |url: Option<String>, detail: &str| Proposal { target: target.into(), url, detail: detail.into() };
        let Plan { at, needs } = plan;
        if let Some(open) = self.open_proposal(main, repo, &at.branch).await? {
            return Ok(said(Some(text(&open["html_url"])), "The pull request is open already."));
        }
        let possible = needs.into_iter().filter(|need| need.status == NeedStatus::Carrier);
        let files: Vec<ProposedFile> = possible.flat_map(|need| need.files).collect();
        if files.is_empty() {
            return Ok(said(None, "There is nothing carrier could propose."));
        }
        let writer = match self.committer(main, repo, &at, &files).await? {
            Ok(writer) => writer,
            Err(why) => return Ok(said(None, &why.to_string())),
        };
        // Before anything is created.
        let opener = match self.github.writer(None, main, repo, &Needs::OPEN).await? {
            Ok(opener) => opener,
            Err(why) => return Ok(said(None, &why.to_string())),
        };
        let head = commit(&writer, repo, &at, &files).await?;
        let pull = NewPull { title: TITLE.into(), head, base: at.branch.clone(), body: body(&files), draft: false };
        let opened = opener.create_pull(repo, &pull).await?;
        Ok(said(Some(text(&opened["html_url"])), "carrier opened a pull request: review and merge it."))
    }

    /// The App that may write `files`: the main one never writes workflows.
    async fn committer(
        &self,
        main: &Installation,
        repo: &Repo,
        at: &Snapshot,
        files: &[ProposedFile],
    ) -> Result<Result<Installation, Unusable>> {
        let workflows = files.iter().any(|file| file.path.starts_with(WORKFLOWS));
        if workflows {
            let place = Target::Branch { base: &at.branch, written: BRANCH };
            return self.workflows_writer(main, repo, place).await;
        }
        Ok(self.github.writer(None, main, repo, &Needs::FILES).await?)
    }
}

/// A new branch with one commit that adds `files`; its name.
async fn commit(client: &Installation, repo: &Repo, at: &Snapshot, files: &[ProposedFile]) -> Result<String> {
    let entry =
        |file: &ProposedFile| json!({"path": file.path, "mode": "100644", "type": "blob", "content": file.content});
    let tree = client.create_tree(repo, &at.tree, files.iter().map(entry).collect()).await?;
    let commit = client.create_commit(repo, TITLE, &tree, &[&at.commit]).await?;
    // A name of its own: an earlier proposal may have been closed.
    let branch = format!("{BRANCH}-{}", commit.chars().take(8).collect::<String>());
    client.create_branch(repo, &branch, &commit).await?;
    Ok(branch)
}
