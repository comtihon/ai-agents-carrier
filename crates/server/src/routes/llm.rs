//! What a deployment has configured, by name. Never a value.

use axum::extract::State;
use carrier_config::settings::LlmAuth;
use carrier_core::json;
use carrier_core::ports::SecretSource;

use super::answer;
use crate::http::{ApiResult, App, Routes};

pub fn routes() -> Routes {
    Routes::default()
        .get("/llm/providers", providers)
        .get("/llm/config/keys", config_keys)
        .get("/llm/service-identities", service_identities)
}

async fn providers(State(app): App) -> ApiResult {
    let llm = &app.settings.llm;
    let mut providers = Vec::new();
    for provider in &llm.integrations {
        let google = provider.auth == LlmAuth::GoogleAdc;
        let configured = google || app.secrets.get(&provider.api_key_name()).await?.is_some_and(|key| !key.is_empty());
        providers.push(json!({
            "name": provider.name,
            "default_model": provider.default_model,
            "configured": configured,
            "auth": if google { "google_adc" } else { "api_key" },
        }));
    }
    answer(json!({ "providers": providers, "default_provider": llm.default_provider, "names": app.llms.names() }))
}

/// Keys that may be forwarded to agents and data sources.
async fn config_keys(State(app): App) -> ApiResult {
    answer(json!({ "keys": app.secrets.forwardable_names() }))
}

async fn service_identities(State(app): App) -> ApiResult {
    let config = &app.settings.service_auth;
    if !config.enabled {
        let error = "SERVICE_AUTH_ENABLED is not set on this backend";
        return answer(json!({ "enabled": false, "identities": [], "default_identity": null, "error": error }));
    }
    let given = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
    let mut identities = Vec::new();
    for name in app.identities.names() {
        let entry = match app.identities.describe(Some(name)) {
            Ok((identity, error)) => json!({
                "name": name,
                "configured": error.is_none(),
                "client_id": given(&identity.client_id),
                "token_url": given(&identity.token_url),
                "audience": given(&identity.audience),
                "scopes": identity.scopes,
                "error": error,
            }),
            Err(error) => json!({
                "name": name, "configured": false, "client_id": null, "token_url": null, "audience": null,
                "scopes": null, "error": error.to_string(),
            }),
        };
        identities.push(entry);
    }
    let only = (identities.len() == 1).then(|| identities[0]["name"].clone());
    let default = config.default_identity.clone().filter(|name| !name.is_empty()).map(Into::into).or(only);
    let error = identities.is_empty().then_some("No service identity is configured");
    answer(json!({ "enabled": true, "identities": identities, "default_identity": default, "error": error }))
}
