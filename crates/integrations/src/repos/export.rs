//! Commits of carrier's changes.

use std::collections::BTreeMap;

use carrier_core::model::Document;
use carrier_core::{Error, Result};

use super::git::{Session, Signature};
use super::local::Side;
use super::model::DefinitionRepo;
use super::record::{split, ItemChange};
use super::service::DefinitionRepos;

/// Items a commit message names.
const MAX_NAMED: usize = 100;

pub(super) struct Export<'a> {
    pub service: &'a DefinitionRepos,
    pub repo: &'a DefinitionRepo,
    pub session: &'a Session,
    pub side: &'a Side,
}

/// One line without control characters, for a commit.
pub(super) fn one_line(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(100).collect()
}

/// `(item, path, new content)`; no content: the file goes.
type Change = (String, String, Option<String>);

impl Export<'_> {
    fn message(&self, changes: &[&Change], by: Option<&ItemChange>) -> String {
        let action = |(key, _, blob): &Change| match blob {
            None => "delete",
            Some(_) if self.side.records.get(key).is_some_and(|record| record.blob.is_some()) => "update",
            Some(_) => "add",
        };
        let named = |change: &Change| {
            let (kind, id) = split(&change.0);
            format!("{} {kind} {id}", action(change))
        };
        let (subject, mut body) = match changes {
            [change] => (named(change), String::new()),
            many => {
                let mut names: Vec<String> = many.iter().take(MAX_NAMED).map(|change| named(change)).collect();
                if many.len() > MAX_NAMED {
                    names.push(format!("and {} more", many.len() - MAX_NAMED));
                }
                (format!("change {} items", many.len()), format!("{}\n\n", names.join("\n")))
            }
        };
        body.push_str(&by.map_or_else(
            || "Changed in carrier.\n".to_owned(),
            |by| format!("Changed in carrier by {}.\n\nCarrier-User: {}\n", by.author, by.user_id),
        ));
        format!("carrier: {subject}\n\n{body}")
    }

    /// One commit per person, on top of `head`, pushed together; the last one.
    /// `None` when there is nothing to do.
    pub async fn push(&self, head: Option<&str>, changes: &[Change]) -> Result<Option<String>> {
        let made =
            self.service.changes.find([("repo_id".to_owned(), self.repo.id.clone().into())].into_iter().collect());
        let made: BTreeMap<String, ItemChange> = made.await?.into_iter().map(|c| (c.id.clone(), c)).collect();
        if !changes.is_empty() {
            let mut by_person: BTreeMap<Option<(&str, &str)>, Vec<&Change>> = BTreeMap::new();
            for change in changes {
                let person = made.get(&change.0).map(|by| (by.author.as_str(), by.user_id.as_str()));
                by_person.entry(person).or_default().push(change);
            }
            let mut commit = head.map(str::to_owned);
            for changes in by_person.values() {
                let by = made.get(&changes[0].0);
                let files: Vec<_> = changes.iter().map(|(_, path, blob)| (path.clone(), blob.clone())).collect();
                let name = by.map_or("carrier", |by| by.author.as_str());
                let author = Signature { name, email: &self.service.config.commit_email };
                let message = self.message(changes, by);
                commit = Some(self.session.commit_files(commit.as_deref(), &files, &message, author).await?);
            }
            let commit = commit.unwrap_or_default();
            self.session.push(&commit, &self.repo.git_ref).await.map_err(|error| match error {
                Error::Upstream(why) => Error::Upstream(format!("the change was not accepted: {why}")),
                other => other,
            })?;
            tracing::info!(repository = self.repo.id, commit, items = changes.len(), "changes exported");
            self.told(&made, |key| changes.iter().any(|change| change.0 == key)).await?;
            return Ok(Some(commit));
        }
        // Changed and changed back, or not for this repository after all.
        self.told(&made, |key| !self.side.is_pending(key)).await?;
        Ok(None)
    }

    /// Git has these. Whoever changed an item again meanwhile is kept.
    async fn told(&self, made: &BTreeMap<String, ItemChange>, done: impl Fn(&str) -> bool) -> Result<()> {
        for (key, change) in made.iter().filter(|(key, _)| done(key)) {
            if self.service.changes.get(key).await?.as_ref() == Some(change) {
                self.service.changes.delete(change.id()).await?;
            }
        }
        Ok(())
    }
}
