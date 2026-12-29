//! Connected apps: other programs that let carrier's workflows and agents work
//! for them, such as an Immich server.
//!
//! An app calls carrier, never the other way round. So an app at home behind a
//! router can use a carrier anywhere, and carrier needs no way out to it.

mod model;
mod provision;
mod routes;
mod runs;
mod service;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::runners::{RateLimit, RunnerHub};
use carrier_core::ports::Repository;
use carrier_core::Result;

pub(super) use self::model::ConnectedApp;
use self::service::Apps;
use super::Links;
use crate::app::{Base, Extensions, Plugin};

/// Requests to be connected per address in ten minutes.
const MAX_ASKED: usize = 20;

/// Extended after the agents, whose machines it shows.
pub struct AppsPlugin {
    links: Arc<Links>,
}

impl AppsPlugin {
    pub fn new(links: Arc<Links>) -> Self {
        Self { links }
    }
}

struct AppsApi {
    apps: Apps,
    hub: Option<Arc<RunnerHub>>,
    runners: Arc<dyn Repository<carrier_agents::model::Runner>>,
}

#[async_trait]
impl Plugin for AppsPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let api = AppsApi {
            apps: Apps {
                stored: base.store.repository(),
                values: base.store.key_values(),
                asked: RateLimit::new(MAX_ASKED),
            },
            hub: self.links.agents.get().map(|agents| Arc::clone(&agents.hub)),
            runners: base.store.repository(),
        };
        let routes = routes::all(&Arc::new(api), &base.settings.app.api_prefix);
        Ok(Extensions { routes, ..Extensions::default() })
    }
}
