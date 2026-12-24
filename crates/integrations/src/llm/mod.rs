//! Language models: the [`LlmProvider`] over HTTP.
//!
//! Three wire formats cover every provider: Anthropic's Messages API, OpenAI's
//! chat completions (also spoken by OpenRouter, LiteLLM, Ollama, vLLM and
//! Vertex AI's OpenAI-compatible endpoint) and Gemini's `generateContent`.

mod anthropic;
mod gemini;
mod openai;
mod streaming;
mod transport;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::integrations::{ApiStyle, LlmAuth, LlmIntegration};
use carrier_core::ports::{ChatRequest, ChatResponse, ChatStream, Llm, LlmProvider, SecretSource};
use carrier_core::{Error, Result};
use carrier_net::egress::check_google_target;
use carrier_net::gcp::{AccessTokens, CLOUD_PLATFORM};
use carrier_net::mask::masker;
use carrier_net::HttpClient;
use serde::Serialize;

/// Answer length of a request that names none.
const MAX_TOKENS: u32 = 16_000;

/// The API an endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmApi {
    /// Messages API, `x-api-key`.
    Anthropic,
    /// Chat completions, bearer token.
    OpenAi,
    /// `generateContent`, `x-goog-api-key` or a Google access token.
    Gemini,
}

/// How carrier authenticates to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmCredential {
    /// The API key under this configuration name, read at time of use.
    Key(String),
    /// A short-lived token of carrier's own Google identity.
    GoogleAdc,
}

impl LlmCredential {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Key(_) => "api_key",
            Self::GoogleAdc => "google_adc",
        }
    }
}

/// One provider ready to be called: a declared [`LlmIntegration`] or a
/// [native](Self::native) one, which needs no declaration.
#[derive(Debug, Clone)]
pub struct LlmEndpoint {
    /// What steps name in `llm_provider`; case is ignored.
    pub name: String,
    /// API base; for [`LlmApi::Anthropic`] with or without `/v1`.
    pub base_url: String,
    /// Model of a step that names none.
    pub default_model: String,
    /// Wire format.
    pub api: LlmApi,
    /// Authentication.
    pub credential: LlmCredential,
    /// Globs of the models agents may ask for through the broker; empty = all.
    pub allowed_models: Vec<String>,
}

impl From<&LlmIntegration> for LlmEndpoint {
    fn from(declared: &LlmIntegration) -> Self {
        Self {
            name: declared.name.clone(),
            base_url: declared.base_url.clone(),
            default_model: declared.default_model.clone(),
            api: match declared.api_style() {
                ApiStyle::Anthropic => LlmApi::Anthropic,
                ApiStyle::OpenAi | ApiStyle::Auto => LlmApi::OpenAi,
            },
            credential: match declared.auth {
                LlmAuth::ApiKey => LlmCredential::Key(declared.api_key_name()),
                LlmAuth::GoogleAdc => LlmCredential::GoogleAdc,
            },
            allowed_models: declared.allowed_models.clone(),
        }
    }
}

impl LlmEndpoint {
    /// The providers that need nothing but their usual API key.
    pub fn native() -> [Self; 3] {
        let native = |name: &str, base_url: &str, model: &str, api, key: &str| Self {
            name: name.into(),
            base_url: base_url.into(),
            default_model: model.into(),
            api,
            credential: LlmCredential::Key(key.into()),
            allowed_models: Vec::new(),
        };
        [
            native("anthropic", "https://api.anthropic.com", "claude-opus-4-7", LlmApi::Anthropic, "ANTHROPIC_API_KEY"),
            native("openai", "https://api.openai.com/v1", "gpt-4o", LlmApi::OpenAi, "OPENAI_API_KEY"),
            native(
                "google",
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-2.0-flash",
                LlmApi::Gemini,
                "GOOGLE_API_KEY",
            ),
        ]
    }
}

/// What providers are reached and authenticated with.
#[derive(Clone)]
pub struct LlmClients {
    /// For the endpoints the deployment configured.
    pub http: HttpClient,
    /// API keys by configuration name.
    pub secrets: Arc<dyn SecretSource>,
    /// Carrier's Google identity; `None`: `GoogleAdc` endpoints do not work.
    pub google: Option<Arc<dyn AccessTokens>>,
}

/// Every provider steps can use.
pub struct Llms {
    configured: Vec<LlmEndpoint>,
    native: Vec<LlmEndpoint>,
    default: Option<String>,
    clients: LlmClients,
}

/// One entry of `GET /llm/providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmProviderView {
    /// Its name.
    pub name: String,
    /// Model used when a step names none.
    pub default_model: String,
    /// Whether it can be used as configured.
    pub configured: bool,
    /// `api_key` or `google_adc`.
    pub auth: &'static str,
}

/// `GET /llm/providers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmProvidersView {
    /// The configured integrations; the native fallbacks are not listed.
    pub providers: Vec<LlmProviderView>,
    /// Provider of a step that names none.
    pub default_provider: Option<String>,
}

impl Llms {
    /// `configured` comes from `LLM_INTEGRATIONS`; a native provider is found after
    /// them, when its API key is among `native_keys`. `default` is
    /// `LLM_PROVIDER`.
    pub fn new(
        configured: Vec<LlmEndpoint>,
        native_keys: &[&str],
        default: Option<String>,
        clients: LlmClients,
    ) -> Self {
        let has_key =
            |e: &LlmEndpoint| matches!(&e.credential, LlmCredential::Key(k) if native_keys.contains(&k.as_str()));
        let native = LlmEndpoint::native().into_iter().filter(has_key).collect();
        Self { configured, native, default: default.filter(|d| !d.trim().is_empty()), clients }
    }

    fn find(&self, provider: Option<&str>) -> Result<&LlmEndpoint> {
        let named = provider.map(str::trim).filter(|p| !p.is_empty()).or(self.default.as_deref());
        let mut all = self.configured.iter().chain(&self.native);
        let found = match named {
            Some(name) => all.find(|e| e.name.eq_ignore_ascii_case(name)),
            None => self.native.first(),
        };
        found.ok_or_else(|| {
            Error::Invalid(format!(
                "no LLM is configured for provider '{}'; set LLM_PROVIDER and configure either LLM_INTEGRATIONS or a \
                 standalone API key",
                named.unwrap_or_default()
            ))
        })
    }

    /// `GET /llm/providers`.
    pub async fn describe(&self) -> LlmProvidersView {
        let mut providers = Vec::with_capacity(self.configured.len());
        for endpoint in &self.configured {
            let configured = match &endpoint.credential {
                LlmCredential::GoogleAdc => true,
                LlmCredential::Key(name) => {
                    self.clients.secrets.get(name).await.is_ok_and(|key| key.is_some_and(|k| !k.is_empty()))
                }
            };
            providers.push(LlmProviderView {
                name: endpoint.name.clone(),
                default_model: endpoint.default_model.clone(),
                configured,
                auth: endpoint.credential.as_str(),
            });
        }
        LlmProvidersView { providers, default_provider: self.default.clone() }
    }
}

impl LlmProvider for Llms {
    fn get(&self, provider: Option<&str>) -> Result<Arc<dyn Llm>> {
        let endpoint = self.find(provider)?.clone();
        Ok(Arc::new(Client { endpoint, clients: self.clients.clone() }))
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for endpoint in self.configured.iter().chain(&self.native) {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&endpoint.name)) {
                names.push(endpoint.name.clone());
            }
        }
        names
    }
}

impl LlmClients {
    /// The credential for one request to `endpoint`, registered for masking.
    pub(crate) async fn credential(&self, credential: &LlmCredential, name: &str, url: &str) -> Result<String> {
        let secret = match credential {
            LlmCredential::GoogleAdc => {
                check_google_target(url)?;
                let google = self.google.as_ref().ok_or_else(|| {
                    Error::Unavailable(format!("LLM provider '{name}' needs Google credentials, and there are none"))
                })?;
                google.token(&[CLOUD_PLATFORM]).await?
            }
            LlmCredential::Key(key) => self
                .secrets
                .get(key)
                .await?
                .filter(|k| !k.is_empty())
                .ok_or_else(|| Error::Invalid(format!("LLM provider '{name}' has no API key; set {key}")))?,
        };
        masker().add(&secret);
        Ok(secret)
    }
}

struct Client {
    endpoint: LlmEndpoint,
    clients: LlmClients,
}

impl Client {
    async fn call(&self, request: ChatRequest) -> Result<transport::Call> {
        let endpoint = &self.endpoint;
        let credential = self.clients.credential(&endpoint.credential, &endpoint.name, &endpoint.base_url).await?;
        let model = request.model.clone().filter(|m| !m.is_empty()).unwrap_or_else(|| endpoint.default_model.clone());
        Ok(transport::Call {
            http: self.clients.http.clone(),
            endpoint: endpoint.clone(),
            credential,
            model,
            max_tokens: request.max_tokens.unwrap_or(MAX_TOKENS),
            request,
        })
    }
}

#[async_trait]
impl Llm for Client {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let call = self.call(request).await?;
        match call.endpoint.api {
            LlmApi::Anthropic => anthropic::chat(&call).await,
            LlmApi::OpenAi => openai::chat(&call).await,
            LlmApi::Gemini => gemini::chat(&call).await,
        }
    }

    async fn chat_stream(&self, request: ChatRequest) -> Result<ChatStream> {
        let call = self.call(request).await?;
        match call.endpoint.api {
            LlmApi::Anthropic => anthropic::stream(call).await,
            LlmApi::OpenAi => openai::stream(call).await,
            LlmApi::Gemini => gemini::stream(call).await,
        }
    }
}

#[cfg(test)]
mod streaming_tests;
#[cfg(test)]
mod tests;
