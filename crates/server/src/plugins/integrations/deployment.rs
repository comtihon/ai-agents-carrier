//! `Settings` in the terms of `carrier-integrations`, which does not know
//! them.

use std::time::Duration;

use carrier_config::settings::{BrainAuthType, BrainTeam, BrainTokenMethod};
use carrier_config::{Secret, Settings};
use carrier_integrations::gbrain::{BrainAuth, BrainDeployment, BrainsConfig, OAuthClient, TokenAuthMethod};
use carrier_integrations::github::{ExtraApp, GitHubDeployment, RouterConfig};
use carrier_integrations::openhands::OpenHandsConfig;
use carrier_integrations::pubsub::SubscriberConfig;
use carrier_integrations::repos::ReposConfig;
use carrier_integrations::sentry::SentryDeployment;
use carrier_net::EgressPolicy;

fn text(value: Option<&String>) -> String {
    value.cloned().unwrap_or_default()
}

fn secret(value: Option<&Secret>) -> String {
    value.map(|secret| secret.expose().to_owned()).unwrap_or_default()
}

pub(super) fn github(settings: &Settings) -> GitHubDeployment {
    let github = &settings.github;
    let extra_apps = github.extra_apps.iter().map(|app| ExtraApp {
        name: app.name.clone(),
        app_id: text(app.app_id.as_ref()),
        kms_key_version: text(app.kms_key_version.as_ref()),
        private_key: secret(app.private_key.as_ref()),
    });
    GitHubDeployment {
        extra_apps: extra_apps.collect(),
        app_id: text(github.app_id.as_ref()),
        app_slug: text(github.app_slug.as_ref()),
        client_id: text(github.client_id.as_ref()),
        api_url: github.api_url.clone(),
        web_url: github.web_url.clone(),
        kms_key_version: text(github.kms_key_version.as_ref()),
        private_key: secret(github.private_key.as_ref()),
        webhook_secret: secret(github.webhook_secret.as_ref()),
        client_secret: secret(github.client_secret.as_ref()),
        installation_id: text(github.installation_id.as_ref()),
        timeout: github.timeout,
    }
}

pub(super) fn github_router(settings: &Settings) -> RouterConfig {
    RouterConfig { delivery_window: settings.github.delivery_dedup, dedup_window: settings.github.dedup_window }
}

pub(super) fn sentry(settings: &Settings) -> SentryDeployment {
    let sentry = &settings.sentry;
    SentryDeployment {
        url: sentry.url.clone(),
        org: text(sentry.org.as_ref()),
        auth_token: secret(sentry.auth_token.as_ref()),
        client_secret: secret(sentry.client_secret.as_ref()),
        timeout: sentry.timeout,
    }
}

fn global_brain(settings: &Settings) -> Option<BrainDeployment> {
    let brain = &settings.brain;
    let auth = match &brain.token_url {
        None => BrainAuth::ApiKey(secret(brain.api_key.as_ref())),
        Some(token_url) => BrainAuth::ClientCredentials(OAuthClient {
            token_url: token_url.clone(),
            client_id: text(brain.client_id.as_ref()),
            client_secret: secret(brain.client_secret.as_ref()),
            scope: brain.token_scope.clone(),
            method: match brain.token_auth_method.as_str() {
                "client_secret_post" => TokenAuthMethod::ClientSecretPost,
                _ => TokenAuthMethod::ClientSecretBasic,
            },
        }),
    };
    Some(BrainDeployment {
        url: brain.url.clone()?,
        auth,
        tool_prefix: brain.tool_prefix.clone(),
        write_namespace: brain.write_namespace.clone(),
        timeout: brain.timeout,
        wake_secret: secret(brain.wake_secret.as_ref()),
    })
}

fn team_brain(team: &BrainTeam) -> BrainDeployment {
    let auth = &team.auth;
    BrainDeployment {
        url: team.url.clone(),
        auth: match auth.kind {
            BrainAuthType::ApiKey => BrainAuth::ApiKey(secret(team.api_key.as_ref())),
            BrainAuthType::ClientCredentials => BrainAuth::ClientCredentials(OAuthClient {
                token_url: auth.token_url.clone(),
                client_id: auth.client_id.clone(),
                client_secret: secret(auth.client_secret.as_ref()),
                scope: auth.scope.clone(),
                method: match auth.auth_method {
                    BrainTokenMethod::ClientSecretBasic => TokenAuthMethod::ClientSecretBasic,
                    BrainTokenMethod::ClientSecretPost => TokenAuthMethod::ClientSecretPost,
                },
            }),
        },
        tool_prefix: text(team.tool_prefix.as_ref()),
        write_namespace: text(team.write_namespace.as_ref()),
        // Out of range: the brain is refused with a message, not the process.
        timeout: team.timeout_seconds.and_then(|s| Duration::try_from_secs_f64(s).ok()).unwrap_or_default(),
        wake_secret: secret(team.wake_secret.as_ref()),
    }
}

pub(super) fn brains(settings: &Settings) -> BrainsConfig {
    let brain = &settings.brain;
    BrainsConfig {
        global: global_brain(settings),
        teams: brain.teams.iter().map(|(team, brain)| (team.clone(), team_brain(brain))).collect(),
        maintenance_timeout: brain.maintenance_timeout,
        call_operations: brain.call_operations.clone(),
        write_prefixes_allowed: brain.write_prefixes_allowed.clone(),
        grant_signing_key_set: settings.brain_grant_key().is_some(),
    }
}

pub(super) fn egress(settings: &Settings) -> EgressPolicy {
    EgressPolicy { allowed_internal_hosts: settings.datasources.egress_allowed_internal_hosts.clone() }
}

pub(super) fn open_hands(settings: &Settings) -> OpenHandsConfig {
    let open_hands = &settings.openhands;
    OpenHandsConfig {
        base_url: open_hands.base_url.clone(),
        api_key: secret(open_hands.api_key.as_ref()),
        timeout: open_hands.timeout,
        task_timeout: open_hands.task_timeout,
        poll_interval: open_hands.poll_interval,
        mock: open_hands.mock,
    }
}

pub(super) fn subscriber(settings: &Settings) -> SubscriberConfig {
    let pubsub = &settings.pubsub;
    SubscriberConfig {
        project_id: pubsub.project_id.clone(),
        subscription_prefix: pubsub.subscription_prefix.clone(),
        ack_deadline: pubsub.ack_deadline,
        max_messages: pubsub.max_messages.into(),
        drop_invalid_messages: pubsub.drop_invalid_messages,
        delete_orphaned_subscriptions: pubsub.delete_orphaned_subscriptions,
    }
}

pub(super) fn repos(settings: &Settings) -> ReposConfig {
    let repos = &settings.definition_repos;
    ReposConfig {
        api_prefix: settings.app.api_prefix.clone(),
        git_timeout: repos.git_timeout,
        private_hosts: repos.private_hosts.clone(),
        commit_email: repos.commit_email.clone(),
        webhook_secret: settings.app.webhook_secret.as_ref().map(|secret| secret.expose().to_owned()),
    }
}

/// The names of the provider keys that are set, for providers nobody declared.
pub(super) fn native_llm_keys(settings: &Settings) -> Vec<&'static str> {
    let llm = &settings.llm;
    let keys = [
        ("ANTHROPIC_API_KEY", &llm.anthropic_api_key),
        ("OPENAI_API_KEY", &llm.openai_api_key),
        ("GOOGLE_API_KEY", &llm.google_api_key),
    ];
    keys.into_iter().filter(|(_, key)| key.is_some()).map(|(name, _)| name).collect()
}

/// The address of `path` below the API, as other systems reach it.
pub(super) fn public_url(settings: &Settings, path: &str) -> String {
    format!("{}{}{path}", settings.app.base_url.trim_end_matches('/'), settings.app.api_prefix)
}
