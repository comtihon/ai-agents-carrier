//! `submit_review` and `dismiss_reviews`.

use carrier_core::{Object, Result};
use carrier_graph::NodeContext;
use carrier_steps::EffectKey;

use super::{Done, GitHubNode, Subject, MAX_COMMENT};
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::followups::Held;
use crate::github::limits::Place;
use crate::github::reviews::{self, Pull, Review, Submitted, Verdict, Void};
use crate::shared::json::{cut, text};
use crate::shared::steps::render;

impl GitHubNode {
    pub(super) async fn submit_review(
        &self,
        ctx: &NodeContext,
        main: &Installation,
        repo: &Repo,
        (subject, number): (&Subject, u64),
    ) -> Result<Done> {
        let of = |template: &Option<String>| render(template.as_ref(), &ctx.state);
        let (head, base) = (of(&self.config.expected_head_sha), of(&self.config.expected_base_branch));
        // What several agents say is put together with lines between it.
        let body = cut(of(&self.config.text).trim(), MAX_COMMENT);
        let review =
            Review { verdict: self.config.verdict.unwrap_or(Verdict::Comment), head: &head, base: &base, text: &body };
        let app = self.as_app(Place::Review { number, base: &base });
        let writer = self.github.writer(app, main, repo, &Needs::REVIEW).await??;
        let pull = Pull { client: &writer, repo, number };
        let result = match reviews::submit(&pull, &review, (&self.effects, &EffectKey::of(ctx, "review"))).await? {
            Submitted::Over(reason) => return Ok(Done::Cancel(reason)),
            Submitted::Done(result) => result,
        };
        if result["status"] == "posted" {
            let followups = self.github.followups();
            followups.reviewed(&ctx.run_id, &head, &base).await?;
            match &self.config.approve_when_ready {
                Some(_) => {
                    let rule = ctx.state.get("trigger_info").map(|info| text(&info["rule"])).unwrap_or_default();
                    let held = Held {
                        rule,
                        app: self.options.app.clone(),
                        workflow: Some(self.workflow.clone()),
                        repo: repo.as_str().to_owned(),
                        number,
                        installation: subject.installation.clone(),
                        run_id: ctx.run_id.clone(),
                        head: head.clone(),
                        base: base.clone(),
                        text: cut(of(&self.config.approve_when_ready).trim(), MAX_COMMENT),
                    };
                    followups.hold(&held).await?;
                }
                None => followups.let_go(repo, number).await?,
            }
            let passed = self.config.passed
                || self.config.approve_when_ready.is_some()
                || self.config.verdict == Some(Verdict::Approve);
            if let Some(id) = result["review_id"].as_u64().filter(|_| passed) {
                reviews::lift(&pull, &self.review_slugs().await?, &review, id).await?;
            }
        }
        Ok(Done::Result(result))
    }

    pub(super) async fn dismiss_reviews(
        &self,
        state: &Object,
        main: &Installation,
        repo: &Repo,
        number: u64,
    ) -> Result<Done> {
        let writer = self.as_app(Place::TakeBack);
        let writer = self.github.writer(writer, main, repo, &Needs::REVIEW).await??;
        let slugs = self.review_slugs().await?;
        let base = self.config.expected_base_branch.as_ref().map(|template| render(Some(template), state));
        let void = if self.config.all { Void::All } else { Void::Outdated(base.as_deref()) };
        if self.config.all {
            // Neither may an earlier review approve it later.
            self.github.followups().let_go(repo, number).await?;
        }
        let pull = Pull { client: &writer, repo, number };
        reviews::dismiss(&pull, &slugs, void).await.map(Done::Result)
    }

    /// The step's App and the main one, too: it may have given reviews before
    /// the workflow got an App for them.
    async fn review_slugs(&self) -> Result<Vec<String>> {
        let mut slugs = vec![self.github.app_slug().await?];
        if let Some(app) = self.options.app.as_deref() {
            slugs.push(self.github.slug_of(app).await?);
        }
        Ok(slugs)
    }
}
