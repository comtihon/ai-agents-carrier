//! What `carrier-agents` asks of the rest of carrier.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::ports::{
    BrokerAccess, DeviceKey, DeviceKeys, GitHubTokens, GitServer, GitServers, GrantScope, Grants, SharedMemory,
    SignedRequest, Visibility,
};
use carrier_agents::setup::access::Permissions;
use carrier_auth::grants::{
    AgentGrant, BrainGrant, CallbackGrant, DatasourceGrant, Envelope, GrantAuthority, GrantKey, GrantedBrain,
    SignedGrant,
};
use carrier_auth::identity::{self, jwk_thumbprint, normalize_public_jwk, ProofVerifier};
use carrier_auth::visibility;
use carrier_config::{Secret, Settings};
use carrier_core::model::{BrainAccess, Caller, GitAccess, Standing};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_integrations::gbrain::Brains;
use carrier_integrations::github::{git_server, GitHub};

use crate::app::Base;

/// A signing key and how long what it signs is valid.
struct Signing {
    key: Option<Secret>,
    ttl: Duration,
}

impl Signing {
    fn mint(&self, grant: impl SignedGrant) -> Option<String> {
        grant.mint(self.key.as_ref().map(Secret::expose), self.ttl)
    }
}

/// Mints the grants of agents with the keys of the deployment.
pub struct DeploymentGrants {
    authority: Arc<GrantAuthority>,
    broker_enabled: bool,
    data_sources: Signing,
    brain: Signing,
    callback: Signing,
}

/// The authority over broker grants. KMS is preferred: its key never is in
/// carrier's memory.
pub fn authority(base: &Base) -> GrantAuthority {
    let config = &base.settings.agent_grants;
    let kms = config.kms_key_version.as_ref().zip(base.google.as_ref());
    let kms =
        kms.map(|(version, google)| GrantKey::Kms { client: google.client.clone(), key_version: version.clone() });
    if config.kms_key_version.is_some() && kms.is_none() {
        tracing::error!("AGENT_GRANT_KMS_KEY_VERSION is set but carrier has no Google identity to use it with");
    }
    // A declared KMS key that cannot be used is no reason to sign with another.
    let hmac = config.signing_key.as_ref().filter(|_| config.kms_key_version.is_none());
    let key = kms.or_else(|| hmac.map(|key| GrantKey::Hmac(key.expose().to_owned())));
    GrantAuthority::new(key, config.max_ttl, base.store.repository())
}

fn envelope(scope: &GrantScope) -> Envelope {
    let cnf = scope.binding.claim().and_then(|claim| claim.as_object().cloned()).unwrap_or_default();
    Envelope { run_id: scope.run_id.clone(), agent_id: scope.agent_id.clone(), cnf, ..Envelope::default() }
}

impl DeploymentGrants {
    pub fn new(settings: &Settings, authority: Arc<GrantAuthority>) -> Self {
        let signing = |key: Option<&Secret>, ttl| Signing { key: key.cloned(), ttl };
        Self {
            authority,
            broker_enabled: settings.agent_grants.broker_enabled,
            data_sources: signing(settings.datasource_grant_key(), settings.mcp.datasource_grant_ttl),
            brain: signing(settings.brain_grant_key(), settings.brain.grant_ttl),
            callback: signing(settings.callback_grant_key(), settings.agent_grants.callback_ttl),
        }
    }
}

#[async_trait]
impl Grants for DeploymentGrants {
    fn broker_active(&self) -> bool {
        self.broker_enabled
    }

    async fn broker(&self, scope: &GrantScope, access: &BrokerAccess) -> Result<String> {
        let Envelope { cnf, .. } = envelope(scope);
        let access = access.clone();
        let grant = AgentGrant {
            run_id: scope.run_id.clone(),
            scope: scope.scope.clone(),
            agent_id: scope.agent_id.clone(),
            workflow_id: scope.workflow_id.clone(),
            mcp: access.mcp,
            mcp_layers: access.mcp_layers,
            mcp_opts: access.mcp_opts,
            llm: access.llm,
            cnf,
            ..AgentGrant::default()
        };
        self.authority.mint(grant, None).await
    }

    async fn data_sources(
        &self,
        scope: &GrantScope,
        operations: &BTreeMap<String, Vec<String>>,
    ) -> Result<Option<String>> {
        Ok(self.data_sources.mint(DatasourceGrant { envelope: envelope(scope), grants: operations.clone() }))
    }

    async fn brain(
        &self,
        scope: &GrantScope,
        access: BrainAccess,
        write_prefixes: &[String],
    ) -> Result<Option<String>> {
        let access = match access {
            BrainAccess::None => return Ok(None),
            BrainAccess::Read => GrantedBrain::Read,
            BrainAccess::Write => GrantedBrain::Write,
        };
        Ok(self.brain.mint(BrainGrant {
            envelope: envelope(scope),
            workflow_id: scope.workflow_id.clone(),
            team_id: scope.team_id.clone().unwrap_or_default(),
            access,
            write_prefixes: write_prefixes.to_vec(),
        }))
    }

    async fn callback(&self, scope: &GrantScope) -> Result<Option<String>> {
        Ok(self.callback.mint(CallbackGrant {
            envelope: envelope(scope),
            step_id: scope.step_id.clone(),
            scope: scope.scope.clone(),
            ..CallbackGrant::default()
        }))
    }

    async fn revoke_scope(&self, scope: &str) -> Result<()> {
        self.authority.revoke_scope(scope).await
    }

    async fn revoke_run(&self, run_id: &str) -> Result<()> {
        self.authority.revoke_run(run_id).await
    }
}

/// The visibility rules every other definition follows.
pub struct Rules;

impl Visibility for Rules {
    fn can_see(&self, caller: &Caller, item: Standing<'_>) -> bool {
        visibility::can_see(caller, item)
    }

    fn can_edit(&self, caller: &Caller, item: Standing<'_>) -> bool {
        visibility::can_edit(caller, item)
    }

    fn can_manage(&self, caller: &Caller, item: Standing<'_>) -> bool {
        visibility::can_manage(caller, item.ownership)
    }

    fn can_change_visibility(&self, caller: &Caller, item: Standing<'_>) -> bool {
        visibility::can_change_visibility(caller, item)
    }
}

/// Device keys of machines, and the proofs signed with them.
pub struct ProvenKeys(pub ProofVerifier);

#[async_trait]
impl DeviceKeys for ProvenKeys {
    fn parse(&self, jwk: &Object) -> Result<DeviceKey> {
        let members = normalize_public_jwk(jwk)?;
        let thumbprint = jwk_thumbprint(&members)?;
        let text = |(name, value): (String, Value)| Some((name, value.as_str()?.to_owned()));
        Ok(DeviceKey { jwk: members.into_iter().filter_map(text).collect(), thumbprint })
    }

    async fn verify(&self, request: &SignedRequest<'_>, thumbprint: &str) -> Result<()> {
        let signed = identity::SignedRequest { token: request.token, method: request.method, url: request.url };
        let expected = |key: &str| !thumbprint.is_empty() && key == thumbprint;
        self.0.verify(request.proof, &signed, expected).await.map(drop)
    }
}

/// Installation tokens of the GitHub App, if there is one.
pub struct AppTokens(pub Option<Arc<GitHub>>);

impl AppTokens {
    pub async fn ready(&self) -> bool {
        match &self.0 {
            Some(github) => github.can_mint_tokens().await,
            None => false,
        }
    }
}

#[async_trait]
impl GitHubTokens for AppTokens {
    async fn token(
        &self,
        repositories: Option<&[String]>,
        permissions: Option<&Permissions>,
    ) -> Result<Option<String>> {
        let Some(github) = &self.0 else { return Ok(None) };
        if !github.can_mint_tokens().await {
            return Ok(None);
        }
        let mut narrowed = carrier_integrations::github::Permissions::new();
        for (name, level) in permissions.into_iter().flatten() {
            let level = json!(level);
            let level = level.as_str().ok_or_else(|| Error::internal("a permission level is not a text"))?;
            narrowed.insert(name.clone(), level.to_owned());
        }
        // For the App "no permissions" means all of them, for a caller none.
        if permissions.is_some_and(BTreeMap::is_empty) {
            return Err(Error::Forbidden("no GitHub permission is left for this token".into()));
        }
        github.installation_token(repositories.unwrap_or_default(), &narrowed).await.map(Some)
    }
}

/// GitHub is the only git integration so far.
#[async_trait]
impl GitServers for AppTokens {
    async fn server(&self, access: GitAccess) -> Result<Option<GitServer>> {
        if !self.ready().await {
            return Ok(None);
        }
        git_server(access).map(Some)
    }
}

/// The company memory, if there is one.
pub struct Memory(pub Option<Arc<Brains>>);

#[async_trait]
impl SharedMemory for Memory {
    async fn namespace(&self, team_id: Option<&str>) -> Result<Option<String>> {
        match &self.0 {
            Some(brains) => Ok(brains.write_namespace(team_id).await),
            None => Ok(None),
        }
    }
}
