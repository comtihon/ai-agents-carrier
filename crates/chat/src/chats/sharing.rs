//! Sessions that several people use: which there are, who sees them, and what
//! they write to each other.

use super::*;

/// Which sessions to list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Scope {
    /// Those the caller began.
    Mine,
    /// Those of others that are open to the caller.
    Shared,
    #[default]
    All,
}

/// Who sees a session from now on.
pub(super) struct Sharing {
    visibility: Visibility,
    team_id: Option<String>,
}

impl Chats {
    /// The sessions in `scope` that `caller` may see, in no order.
    pub(super) async fn visible(&self, caller: &Caller, scope: Scope) -> Result<Vec<StoredSession>> {
        let owner = owner_of(caller)?;
        let mut filters = Vec::new();
        if scope != Scope::Shared {
            filters.push(vec![("owner", json!(owner))]);
        }
        if let Some(subject) = caller.subject().filter(|_| scope != Scope::Mine) {
            filters.push(vec![("visibility", json!(Visibility::Public))]);
            let teams = ("visibility", json!(Visibility::Team));
            match &subject.team {
                _ if subject.is_super_admin => filters.push(vec![teams]),
                Some((team, _)) => filters.push(vec![teams, ("team_id", json!(team))]),
                None => {}
            }
        }
        let mut found: Vec<StoredSession> = Vec::new();
        for filter in filters {
            let filter = Object::from_iter(filter.into_iter().map(|(name, value)| (name.to_owned(), value)));
            for stored in self.stores.sessions.find(filter).await? {
                let is_new = found.iter().all(|known| known.session.id != stored.session.id);
                let is_asked = scope != Scope::Shared || stored.owner != owner;
                if is_new && is_asked && self.rules.check_seeing(caller, &stored).is_ok() {
                    found.push(stored);
                }
            }
        }
        Ok(found)
    }

    /// Who is to see a session as `visibility` and `team_id` ask for. `before`:
    /// the team it is shared with.
    pub(super) async fn sharing(
        &self,
        caller: &Caller,
        visibility: Visibility,
        team_id: Option<&str>,
        before: Option<&str>,
    ) -> Result<Sharing> {
        if visibility != Visibility::Private && !matches!(caller, Caller::User { .. }) {
            return Err(Error::Invalid("without authentication there is nobody to share a chat with".into()));
        }
        let team_id = match visibility {
            Visibility::Team => Some(self.rules.access.team_to_share(caller, team_id, before).await?),
            Visibility::Private | Visibility::Public => None,
        };
        Ok(Sharing { visibility, team_id })
    }

    pub(super) async fn share(
        &self,
        caller: &Caller,
        chat: &Chat,
        stored: &StoredSession,
        sharing: Sharing,
    ) -> Result<()> {
        let Sharing { visibility, team_id } = sharing;
        // The others get to know the owner by their name of now.
        let owner = Person::of(caller).filter(|person| stored.user() == Some(&person.id));
        let mut before = None;
        chat.update_stored(|stored| {
            before = Some((stored.visibility, stored.team_id.clone()));
            stored.visibility = visibility;
            stored.team_id.clone_from(&team_id);
            if let Some(owner) = owner.as_ref().filter(|_| visibility != Visibility::Private) {
                stored.owner_name = Some(owner.name.clone());
            }
        })
        .await?;
        let (from, from_team) = before.unwrap_or((stored.visibility, None));
        let details = json!({ "from": from, "from_team_id": from_team, "to": visibility, "to_team_id": team_id });
        audit(caller, chat.id(), "visibility", details);
        Ok(())
    }

    /// Write to the other people only. Whoever may write at all may do this,
    /// also where they may not use the agent, and when its quota is used up.
    pub async fn note(&self, caller: &Caller, id: &str, op: &OpId, text: String) -> Result<Entry> {
        let (open, stored) = self.of(caller, id).await?;
        caller.require(Permission::Write)?;
        check_message(&text)?;
        let body = json!(["note", text]);
        let text = self.rules.backend.written(stored.session.agent.as_ref(), text);
        let note = async {
            let entry = open.chat.note(&Writer(Person::of(caller)), op, text).await?;
            audit(caller, id, "note", json!({ "entry": entry.id }));
            Ok(entry)
        };
        self.operations.once(&self.scope(caller, id)?, op, &body, note).await
    }
}

impl Sharing {
    pub fn into_parts(self) -> (Visibility, Option<String>) {
        (self.visibility, self.team_id)
    }
}
