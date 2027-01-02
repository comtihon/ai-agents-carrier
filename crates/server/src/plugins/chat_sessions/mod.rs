//! The chat, `/chat2`. A session that names no agent is one with the assistant
//! (`super::chat::assistant`); in one that names an agent a person works with
//! that agent on a connected machine, for days if need be.
//!
//! `carrier-chat` keeps the sessions; this connects it with what answers and
//! with the API. A session on a machine is as good as a shell there, so it
//! takes a setting and a permission of its own.

mod answerers;
mod backend;
mod people;
mod routes;
mod text;
mod updates;

use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use carrier_agents::conversations::{directory, Conversations};
use carrier_agents::runners::KeptDirectories;
use carrier_chat::{ChatStores, Chats, StoredSession};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use tokio_util::sync::CancellationToken;

use self::answerers::Answerers;
use self::backend::MachineAgents;
use self::people::People;
use super::chat::assistant::Assistant;
use super::chat::SWITCHED_OFF;
use super::management::Toolbox;
use super::Links;
use crate::app::{Background, Base, Extensions, Plugin, Process};

/// `toolbox`: what the assistant can do.
pub struct ChatSessionsPlugin {
    toolbox: Arc<Toolbox>,
    links: Arc<Links>,
    process: Arc<OnceLock<Weak<Process>>>,
}

impl ChatSessionsPlugin {
    pub fn new(toolbox: Arc<Toolbox>, links: Arc<Links>) -> Self {
        Self { toolbox, links, process: Arc::default() }
    }

    /// `None` unless sessions on machines are switched on.
    fn machines(&self, base: &Base) -> Option<MachineAgents> {
        let parts = self.links.agents.get().filter(|_| base.settings.chat_sessions.enabled)?;
        let url = base.settings.runner_facing_url();
        Some(MachineAgents {
            conversations: Conversations::new(parts.executor.agents.clone(), url),
            agents: Arc::clone(&base.agents),
            directory: Arc::clone(&base.directory),
            policy: Arc::clone(&base.policy),
        })
    }
}

/// `None` when the chat is switched off.
#[derive(Clone)]
struct Service {
    chats: Option<Arc<Chats>>,
    /// Whether there can be sessions on machines.
    has_machines: bool,
}

impl Service {
    fn get(&self) -> Result<&Arc<Chats>> {
        self.chats.as_ref().ok_or_else(|| Error::Unavailable(SWITCHED_OFF.into()))
    }
}

#[async_trait]
impl Plugin for ChatSessionsPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let settings = &base.settings;
        let machines = self.machines(base).filter(|_| settings.chat.enabled);
        let has_machines = machines.is_some();
        let chats = settings.chat.enabled.then(|| {
            let stores = ChatStores {
                sessions: base.store.repository(),
                plans: base.store.repository(),
                pages: base.store.repository(),
                blobs: Arc::clone(&base.blobs),
            };
            let (toolbox, links) = (Arc::clone(&self.toolbox), Arc::clone(&self.links));
            let assistant = Assistant::new(base, toolbox, links, Arc::clone(&self.process));
            let known = Arc::clone(&assistant.chats);
            let backend = Answerers { assistant, machines };
            let people = People { directory: Arc::clone(&base.directory), policy: Arc::clone(&base.policy) };
            let (values, leases) = (base.store.key_values(), base.store.leases());
            let chats = Chats::new(stores, values, leases, Arc::new(backend), Arc::new(people));
            let chats = Arc::new(chats);
            let _ = known.set(Arc::downgrade(&chats));
            chats
        });
        let background = chats.iter().map(|chats| Arc::new(Following(Arc::clone(chats))) as _).collect();
        let routes = routes::routes().under(&settings.app.api_prefix).provide(Service { chats, has_machines });
        Ok(Extensions { routes, background, ..Extensions::default() })
    }

    fn serve(&self, process: &Weak<Process>) {
        let _ = self.process.set(Weak::clone(process));
    }
}

struct Following(Arc<Chats>);

#[async_trait]
impl Background for Following {
    async fn run(&self, stop: CancellationToken) {
        Arc::clone(&self.0).run(stop.cancelled_owned()).await;
    }
}

/// The directories of sessions whose agent is still needed, or not ended yet.
/// Also asked while sessions are switched off: they are still there when they
/// come back.
pub struct SessionDirectories(pub Arc<dyn Repository<StoredSession>>);

#[async_trait]
impl KeptDirectories for SessionDirectories {
    async fn on(&self, runner_id: &str) -> Result<Vec<String>> {
        let sessions = self.0.list_all().await?;
        let places = sessions.iter().filter_map(|session| directory(session.place()?));
        Ok(places.filter(|(runner, _)| *runner == runner_id).map(|(_, dir)| dir.to_owned()).collect())
    }
}
