//! `read_change`.

use carrier_core::{Error, Object, Result};

use super::{Done, GitHubNode, Waiting};
use crate::github::api::{Installation, Repo};
use crate::github::read_change::{self, Look, Question};
use crate::shared::json::cut;
use crate::shared::steps::render;

impl GitHubNode {
    pub(super) async fn read_change(
        &self,
        state: &Object,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let every = self.every(state)?;
        let of = |template: &Option<String>| template.as_ref().map(|template| render(Some(template), state));
        let (head, base) = (of(&self.config.expected_head_sha), of(&self.config.expected_base_branch));
        let limit = self.max_chars(state)?;
        let looked = async {
            let slug = self.reviewer().await?;
            let question =
                Question { expected_head: head.as_deref(), expected_base: base.as_deref(), limit, slug: &slug };
            read_change::look(client, repo, waiting.number, &question).await
        };
        match looked.await {
            Ok(Look::Done(result)) => Ok(Done::Result(result)),
            Ok(Look::Over(reason)) => Ok(Done::Cancel(reason)),
            Err(error) if error.error.is_transient() => waiting.later(every).ok_or(error.error),
            Err(error) => Err(error.into()),
        }
    }

    fn max_chars(&self, state: &Object) -> Result<usize> {
        let raw = render(self.config.max_chars.as_ref(), state);
        if raw.is_empty() {
            return Ok(read_change::DEFAULT_LIMIT);
        }
        let (least, most) = (read_change::LIMITS.start(), read_change::LIMITS.end());
        raw.parse().ok().filter(|limit| read_change::LIMITS.contains(limit)).ok_or_else(|| {
            Error::Invalid(format!("max_chars must be a number from {least} to {most}, not '{}'", cut(&raw, 40)))
        })
    }

    /// What GitHub calls the App of this step. The name in the settings is not
    /// enough here: it may be another App's, whose reviews are not carrier's.
    async fn reviewer(&self) -> Result<String> {
        if let Some(app) = self.options.app.as_deref() {
            if self.github.app(app).config().await?.is_none() {
                return Err(Error::Conflict(self.github.what_is_missing(app)));
            }
            return self.github.slug_of(app).await;
        }
        let unknown = || Error::Unavailable("GitHub does not say what carrier's App is called; try again".into());
        self.github.status().await.app_slug.filter(|slug| !slug.is_empty()).ok_or_else(unknown)
    }
}
