//! Development chat sessions, `/chat2`: a person works with an agent on a
//! connected machine, for days if need be.
//!
//! `carrier-chat` keeps the sessions; this connects it with carrier's agents
//! and the API. A session is as good as a shell on the machine, so it takes a
//! setting and a permission of its own.

mod backend;
mod routes;
mod text;
mod updates;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::conversations::{directory, Conversations};
use carrier_agents::runners::KeptDirectories;
use carrier_chat::{ChatStores, Chats, StoredSession};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};
use tokio_util::sync::CancellationToken;

use self::backend::MachineAgents;
use super::Links;
use crate::app::{Background, Base, Extensions, Plugin};

pub struct ChatSessionsPlugin {
    links: Arc<Links>,
}

impl ChatSessionsPlugin {
    pub fn new(links: Arc<Links>) -> Self {
        Self { links }
    }
}

/// `None` when they are switched off.
#[derive(Clone)]
struct Service(Option<Arc<Chats>>);

impl Service {
    fn get(&self) -> Result<&Arc<Chats>> {
        self.0
            .as_ref()
            .ok_or_else(|| Error::Unavailable("chat sessions are switched off (CHAT_SESSIONS_ENABLED)".into()))
    }
}

#[async_trait]
impl Plugin for ChatSessionsPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let settings = &base.settings;
        let agents = self.links.agents.get().filter(|_| settings.chat_sessions.enabled);
        let chats = agents.map(|parts| {
            let conversations = Conversations::new(parts.executor.agents.clone(), settings.runner_facing_url());
            let stores = ChatStores {
                sessions: base.store.repository(),
                plans: base.store.repository(),
                pages: base.store.repository(),
                blobs: Arc::clone(&base.blobs),
            };
            let backend = MachineAgents {
                conversations,
                agents: Arc::clone(&base.agents),
                directory: Arc::clone(&base.directory),
                policy: Arc::clone(&base.policy),
            };
            Arc::new(Chats::new(stores, base.store.key_values(), base.store.leases(), Arc::new(backend)))
        });
        let background = chats.iter().map(|chats| Arc::new(Following(Arc::clone(chats))) as _).collect();
        let routes = routes::routes().under(&settings.app.api_prefix).provide(Service(chats));
        Ok(Extensions { routes, background, ..Extensions::default() })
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
