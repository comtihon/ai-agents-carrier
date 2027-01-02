use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::access::team_to_share;
use carrier_auth::directory::Directory;
use carrier_auth::policy::AuthorizationPolicy;
use carrier_auth::visibility::{can_manage, is_open_to};
use carrier_chat::Access;
use carrier_core::model::{Caller, Ownership, Permission};
use carrier_core::Result;

use crate::plugins::absent_caller;

/// Who sees a shared session: the rules there are for definitions.
pub struct People {
    pub directory: Arc<Directory>,
    pub policy: Arc<AuthorizationPolicy>,
}

#[async_trait]
impl Access for People {
    async fn person(&self, id: &str) -> Result<Caller> {
        absent_caller(&self.directory, &self.policy, Some(id), Permission::Read).await
    }

    fn can_see(&self, caller: &Caller, ownership: &Ownership) -> bool {
        is_open_to(caller, ownership)
    }

    fn can_manage(&self, caller: &Caller, ownership: &Ownership) -> bool {
        can_manage(caller, ownership)
    }

    async fn team_to_share(&self, caller: &Caller, requested: Option<&str>, stored: Option<&str>) -> Result<String> {
        team_to_share(Some(&self.directory), caller, requested, stored).await
    }
}
