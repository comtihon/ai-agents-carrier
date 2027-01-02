//! Who may see a session, and what they may do in it.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{Caller, Ownership, Permission, Visibility};
use carrier_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::backend::AgentBackend;
use crate::chats::owner_of;
use crate::person::Person;
use crate::session::{SessionView, StoredSession};

const ONLY_READS: &str = "You can only read this chat.";
const NO_AGENTS: &str =
    "You may not work with agents on connected machines, so you can only read this chat and write notes.";
const OTHER_AGENT: &str = "You may not use the agent of this chat, so you can only read it and write notes.";
const NOT_NOW: &str = "Carrier cannot tell now whether you may use the agent of this chat. Try again later.";

/// The rules of the deployment for everything that has an owner and a
/// visibility, and who people are. A private session is not among what they
/// are asked about: that is its owner's alone.
#[async_trait]
pub trait Access: Send + Sync {
    /// The user with this id, with their team and permissions of now. Refused
    /// when they are not known, or may not even read.
    async fn person(&self, id: &str) -> Result<Caller>;

    fn can_see(&self, caller: &Caller, ownership: &Ownership) -> bool;

    /// Whether `caller` may do what the owner may.
    fn can_manage(&self, caller: &Caller, ownership: &Ownership) -> bool;

    /// The team `caller` shares something with: `requested`, else the `stored`
    /// one, else their own. Refused when it is not theirs to choose.
    async fn team_to_share(&self, caller: &Caller, requested: Option<&str>, stored: Option<&str>) -> Result<String>;
}

/// What the reader of a session may do in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rights {
    /// Write to the agent, answer and interrupt it.
    pub act: bool,
    /// Why not, for people.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_reason: Option<String>,
    pub note: bool,
    /// Change its title and who sees it, and end it.
    pub manage: bool,
}

/// Decides about sessions, with the help of the deployment.
#[derive(Clone)]
pub(crate) struct Rules {
    pub access: Arc<dyn Access>,
    pub backend: Arc<dyn AgentBackend>,
}

impl Rules {
    fn owns(caller: &Caller, stored: &StoredSession) -> bool {
        owner_of(caller).is_ok_and(|owner| owner == stored.owner)
    }

    fn is_open_to(&self, caller: &Caller, stored: &StoredSession) -> bool {
        let is_guest = || matches!(caller, Caller::User { .. }) && self.access.can_see(caller, &stored.ownership());
        Self::owns(caller, stored) || (stored.is_shared() && is_guest())
    }

    /// Whoever may not see a session learns nothing of it.
    pub fn check_seeing(&self, caller: &Caller, stored: &StoredSession) -> Result<()> {
        owner_of(caller)?;
        if !self.is_open_to(caller, stored) {
            return Err(Error::not_found("chat session", &stored.session.id));
        }
        let agent = stored.session.agent.as_ref();
        if !stored.is_shared() || !self.backend.is_on(agent) {
            self.backend.check_reading(caller, agent)?;
        }
        Ok(())
    }

    pub fn manages(&self, caller: &Caller, stored: &StoredSession) -> bool {
        let is_guest = || matches!(caller, Caller::User { .. }) && self.access.can_manage(caller, &stored.ownership());
        Self::owns(caller, stored) || (stored.is_shared() && is_guest())
    }

    pub fn check_managing(&self, caller: &Caller, stored: &StoredSession) -> Result<()> {
        let refusal = || Error::Forbidden("only the owner of this chat can do this".into());
        self.manages(caller, stored).then_some(()).ok_or_else(refusal)
    }

    /// Refuse what makes the agent act. Who sees a shared session is told why
    /// they cannot, and never that something is not there.
    pub async fn check_acting(&self, caller: &Caller, stored: &StoredSession) -> Result<()> {
        if !stored.is_shared() {
            return self.backend.check(caller, stored.session.agent.as_ref()).await;
        }
        self.obstacle(caller, stored).await.map_or(Ok(()), |why| Err(Error::Forbidden(why)))
    }

    async fn obstacle(&self, caller: &Caller, stored: &StoredSession) -> Option<String> {
        if !caller.has(Permission::Write) {
            return Some(ONLY_READS.into());
        }
        let why = match self.backend.check(caller, stored.session.agent.as_ref()).await {
            Ok(()) => return None,
            Err(Error::Forbidden(_)) => NO_AGENTS.into(),
            Err(Error::NotFound(_)) => OTHER_AGENT.into(),
            Err(Error::Invalid(why)) => why,
            Err(error) => {
                tracing::warn!(session = stored.session.id, %error, "could not check who may write in a chat session");
                NOT_NOW.into()
            }
        };
        Some(why)
    }

    /// Refuse a turn for `user`, who is not asking now. `None` is everybody,
    /// without authentication.
    pub async fn check_writer(&self, user: Option<&str>, stored: &StoredSession) -> Result<()> {
        if let Some(guest) = user.filter(|_| user != stored.user()) {
            let caller = self.access.person(guest).await?;
            if !self.is_open_to(&caller, stored) {
                return Err(Error::Forbidden("this chat is not open to them any more".into()));
            }
        }
        self.backend.check_absent(user, stored.session.agent.as_ref()).await
    }

    /// `caller` as they are now, some time after they asked.
    pub async fn current(&self, caller: &Caller) -> Result<Caller> {
        match caller {
            Caller::User { subject, .. } => self.access.person(&subject.id).await,
            Caller::System | Caller::ApiKey { .. } => Ok(caller.clone()),
        }
    }

    /// `view` as `caller` gets it: with what they may do, and nothing that is
    /// for somebody else.
    pub async fn personal(&self, mut view: SessionView, caller: &Caller, stored: &StoredSession) -> SessionView {
        let may_write = caller.has(Permission::Write);
        view.can = Some(match self.is_open_to(caller, stored) {
            true => {
                let act_reason = self.obstacle(caller, stored).await;
                let manage = may_write && self.manages(caller, stored);
                Rights { act: act_reason.is_none(), act_reason, note: may_write, manage }
            }
            // They just gave it away themselves.
            false => Rights { act: false, act_reason: Some(ONLY_READS.into()), note: false, manage: false },
        });
        view.owner = Self::owner_for(caller, stored);
        let user = caller.subject().map(|subject| subject.id.as_str());
        view.session.drafts = stored.drafts_of(user);
        if let Some(user) = user {
            view.session.last_seen.retain(|id, _| id == user);
        }
        view
    }

    /// The owner, as `caller` knows them: one who never shared the session has
    /// no name in it.
    pub fn owner_for(caller: &Caller, stored: &StoredSession) -> Option<Person> {
        let is_own = Self::owns(caller, stored) && stored.owner_name.is_none();
        if is_own {
            Person::of(caller)
        } else {
            stored.owner_person()
        }
    }
}

/// For a stored session that does not say: those from before sessions could be
/// shared. Everywhere else in carrier that means public.
pub(crate) fn private() -> Visibility {
    Visibility::Private
}
