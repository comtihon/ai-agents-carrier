//! `forward_base`.

use carrier_core::{json, Object, Result};

use super::{Done, GitHubNode};
use crate::github::api::{Installation, Repo};
use crate::github::limits::Place;
use crate::github::sync;
use crate::shared::steps::render;

impl GitHubNode {
    pub(super) async fn forward(
        &self,
        state: &Object,
        client: &Installation,
        repo: &Repo,
        number: u64,
    ) -> Result<Done> {
        let validated = render(self.config.expected_head_sha.as_ref(), state);
        // The base branch is what it writes to.
        let writers = self.writers(Place::Pull(number));
        Ok(Done::Result(json!(sync::forward(client, &writers, repo, number, &validated).await?)))
    }
}
