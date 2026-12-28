//! `approve`.

use carrier_core::{Object, Result};

use super::{Done, GitHubNode};
use crate::github::api::{Installation, Repo};
use crate::github::approval::{self, Approved, Validated};
use crate::shared::steps::render;

impl GitHubNode {
    pub(super) async fn approve(
        &self,
        state: &Object,
        client: &Installation,
        repo: &Repo,
        number: u64,
    ) -> Result<Done> {
        let head = render(self.config.expected_head_sha.as_ref(), state);
        let base = render(self.config.expected_base_branch.as_ref(), state);
        let bot = self.github.own_bot().await?;
        Ok(match approval::approve(client, repo, number, Validated { head: &head, base: &base }, &bot).await? {
            Approved::Over(reason) => Done::Cancel(reason),
            Approved::Done(answer) => Done::Result(answer),
        })
    }
}
