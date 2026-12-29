//! `/mcp/brain`: the few gbrain tools agents get, with a grant instead of the
//! credential.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::grants::{BrainGrant, GrantedBrain};
use carrier_core::{json, Error, Object, Result, Value};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::brains::Brains;
use super::client::BrainCall;
use super::settings::DEFAULT_NAMESPACE;
use crate::mcp::McpService;

/// One agent's access for one request.
pub struct BrainSession {
    brains: Arc<Brains>,
    grant: BrainGrant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Search,
    Query,
    GetPage,
    Recall,
    ListPages,
    PutPage,
    Remember,
}

impl Tool {
    const ALL: [Self; 7] =
        [Self::Search, Self::Query, Self::GetPage, Self::Recall, Self::ListPages, Self::PutPage, Self::Remember];

    fn name(self) -> &'static str {
        match self {
            Self::Search => "brain_search",
            Self::Query => "brain_query",
            Self::GetPage => "brain_get_page",
            Self::Recall => "brain_recall",
            Self::ListPages => "brain_list_pages",
            Self::PutPage => "brain_put_page",
            Self::Remember => "brain_remember",
        }
    }

    fn writes(self) -> bool {
        matches!(self, Self::PutPage | Self::Remember)
    }

    fn description(self) -> &'static str {
        match self {
            Self::Search => {
                "Cheap hybrid / keyword search of the shared company memory. Use it for names, identifiers and exact \
                 phrases. Returns matching pages."
            }
            Self::Query => {
                "Semantic question answering over the shared company memory. Use it for concept or topic questions \
                 (\"how do we handle X?\")."
            }
            Self::GetPage => {
                "Read one page of the shared memory in full, including its revision (pass that revision as \
                 expected_revision when updating the page)."
            }
            Self::Recall => "Recall short remembered facts, by entity, text or question.",
            Self::ListPages => "List pages of the shared memory, optionally by slug prefix or type (at most 100).",
            Self::PutPage => {
                "Create or replace a page in the shared memory under the carrier namespace (or, verbatim, under an \
                 extra write prefix this run was granted). Never put secrets, credentials or customer personal data \
                 in it."
            }
            Self::Remember => {
                "Remember one fact about an entity in the shared memory. Never store secrets, credentials or customer \
                 personal data."
            }
        }
    }

    fn schema(self) -> Value {
        let text = |about: &str| json!({"type": "string", "description": about});
        let limit = |default: u32| json!({"type": "integer", "default": default});
        let (properties, required): (Value, &[&str]) = match self {
            Self::Search => {
                (json!({"query": text("Keywords or exact names to look up"), "limit": limit(10)}), &["query"])
            }
            Self::Query => {
                (json!({"query": text("A question or topic in plain language"), "limit": limit(10)}), &["query"])
            }
            Self::GetPage => (json!({"slug": text("Page slug, e.g. 'people/jane-doe'")}), &["slug"]),
            Self::Recall => (
                json!({
                    "entity": text("Entity the facts are about"),
                    "query": text("Free-text filter"),
                    "question": text("A question to answer from facts"),
                    "limit": limit(20),
                }),
                &[],
            ),
            Self::ListPages => (
                json!({
                    "slug_prefix": text("Only slugs starting with this"),
                    "type": text("Only pages of this type"),
                    "limit": limit(50),
                }),
                &[],
            ),
            Self::PutPage => (
                json!({
                    "slug": text(
                        "Page slug; it is stored under the carrier's write namespace (named in your instructions; \
                         prefixed when missing), unless it starts with one of the extra write prefixes this run was \
                         granted (see your instructions): then it is stored at exactly this slug"
                    ),
                    "content": text("Full page content (markdown)"),
                    "reason": text("Why this page is written or changed"),
                    "expected_revision": {
                        "anyOf": [{"type": "integer"}, {"type": "string"}],
                        "description": "Required when the page already exists: the revision you read with \
                                        brain_get_page. Omit for a new page.",
                    },
                }),
                &["slug", "content", "reason"],
            ),
            Self::Remember => (
                json!({
                    "fact": text("One short, self-contained fact"),
                    "entity": text("Who or what the fact is about"),
                    "kind": {"type": "string", "default": "fact"},
                }),
                &["fact", "entity"],
            ),
        };
        json!({"type": "object", "properties": properties, "required": required})
    }
}

/// Whether `name` is one of the tools that read the shared memory.
pub fn reads_memory(name: &str) -> bool {
    Tool::ALL.into_iter().any(|tool| tool.name() == name && !tool.writes())
}

/// Arguments of the read tools; each uses some.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Lookup {
    query: Option<String>,
    slug: Option<String>,
    entity: Option<String>,
    question: Option<String>,
    slug_prefix: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct PutPage {
    slug: String,
    content: String,
    reason: String,
    #[serde(default)]
    expected_revision: Value,
}

#[derive(Deserialize)]
struct Remember {
    fact: String,
    entity: String,
    #[serde(default)]
    kind: Option<String>,
}

fn read<T: DeserializeOwned>(tool: Tool, arguments: Object) -> Result<T> {
    let invalid = |e: serde_json::Error| Error::Invalid(format!("{}: {e}", tool.name()));
    serde_json::from_value(Value::Object(arguments)).map_err(invalid)
}

fn required(tool: Tool, name: &str, value: Option<String>) -> Result<String> {
    value.ok_or_else(|| Error::Invalid(format!("{}: missing argument '{name}'", tool.name())))
}

fn object(value: Value) -> Object {
    match value {
        Value::Object(map) => map,
        _ => Object::new(),
    }
}

/// Whether `prefix` is, or lies inside, one the operator allows now.
fn still_allowed(prefix: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| !a.is_empty() && prefix.starts_with(a.as_str()))
}

/// Where a page is written: verbatim under a granted prefix the operator still
/// allows, else inside `namespace`. Odd slugs are refused rather than repaired:
/// the page would end up where the agent did not say.
pub(super) fn write_slug(slug: &str, namespace: &str, granted: &[String], allowed: &[String]) -> Result<String> {
    let invalid = |why: &str| Err(Error::Invalid(format!("slug must {why}")));
    let slug = slug.trim();
    if slug.is_empty() {
        return invalid("not be empty");
    }
    if slug.starts_with('/') {
        return invalid("be relative (no leading '/')");
    }
    if slug.contains('\\') {
        return invalid("not contain '\\'");
    }
    if slug.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return invalid("not contain '..', '.' or empty segments");
    }
    let under = |prefix: &&String| slug.starts_with(prefix.as_str()) && slug.len() > prefix.len();
    if granted.iter().filter(under).any(|prefix| still_allowed(prefix, allowed)) {
        return Ok(slug.to_owned());
    }
    // The agent was told that this slug is kept.
    if let Some(prefix) = granted.iter().find(|p| slug.starts_with(p.as_str()) && !still_allowed(p, allowed)) {
        return Err(Error::Forbidden(format!("Writing under '{prefix}' is no longer allowed on this backend")));
    }
    let inside = slug.strip_prefix(namespace).is_some_and(|rest| rest.starts_with('/'));
    Ok(if inside { slug.to_owned() } else { format!("{namespace}/{slug}") })
}

impl BrainSession {
    /// Access as `grant` allows. The caller has verified the grant and who
    /// presents it.
    pub fn new(brains: Arc<Brains>, grant: BrainGrant) -> Self {
        Self { brains, grant }
    }

    fn may_use(&self, tool: Tool) -> bool {
        !tool.writes() || self.grant.access == GrantedBrain::Write
    }

    fn provenance(&self) -> String {
        let known = |id: &str| if id.is_empty() { "-".to_owned() } else { id.to_owned() };
        let envelope = &self.grant.envelope;
        let (run, workflow, agent) = (&envelope.run_id, &self.grant.workflow_id, &envelope.agent_id);
        format!("carrier run={} workflow={} agent={}", known(run), known(workflow), known(agent))
    }

    fn team(&self) -> Option<&str> {
        Some(self.grant.team_id.as_str()).filter(|team| !team.is_empty())
    }

    async fn request(&self, tool: Tool, arguments: Object) -> Result<(&'static str, Object)> {
        let limit = |given: Option<i64>, default: i64, max: i64| given.unwrap_or(default).clamp(1, max);
        let (name, arguments) = match tool {
            Tool::PutPage => {
                let page: PutPage = read(tool, arguments)?;
                let namespace = self.brains.write_namespace(self.team()).await;
                let namespace = namespace.unwrap_or_else(|| DEFAULT_NAMESPACE.into());
                let allowed = self.brains.write_prefixes();
                let slug = write_slug(&page.slug, &namespace, &self.grant.write_prefixes, allowed)?;
                tracing::info!(slug, by = self.provenance(), "an agent writes a gbrain page");
                (
                    "put_page",
                    json!({
                        "slug": slug,
                        "content": page.content,
                        "content_origin": "inferred",
                        "reason": format!("{}: {}", self.provenance(), page.reason.trim()),
                        "request_id": uuid::Uuid::new_v4().to_string(),
                        "expected_revision": page.expected_revision,
                    }),
                )
            }
            Tool::Remember => {
                let fact: Remember = read(tool, arguments)?;
                tracing::info!(entity = fact.entity, by = self.provenance(), "an agent stores a gbrain fact");
                (
                    "remember",
                    json!({
                        "fact": fact.fact,
                        "entity": fact.entity,
                        "kind": fact.kind.filter(|k| !k.is_empty()).unwrap_or_else(|| "fact".into()),
                        "provenance": self.provenance(),
                        "content_origin": "inferred",
                    }),
                )
            }
            _ => {
                let ask: Lookup = read(tool, arguments)?;
                match tool {
                    Tool::Search | Tool::Query => {
                        let query = required(tool, "query", ask.query)?;
                        let name = if tool == Tool::Search { "search" } else { "query" };
                        (name, json!({"query": query, "limit": limit(ask.limit, 10, 50)}))
                    }
                    Tool::GetPage => ("get_page", json!({"slug": required(tool, "slug", ask.slug)?})),
                    Tool::Recall => (
                        "recall",
                        json!({
                            "entity": ask.entity,
                            "query": ask.query,
                            "question": ask.question,
                            "limit": limit(ask.limit, 20, 100),
                        }),
                    ),
                    _ => (
                        "list_pages",
                        json!({
                            "slug_prefix": ask.slug_prefix,
                            "type": ask.kind,
                            "limit": limit(ask.limit, 50, 100),
                        }),
                    ),
                }
            }
        };
        Ok((name, object(arguments)))
    }
}

#[async_trait]
impl McpService for BrainSession {
    fn name(&self) -> &str {
        "brain"
    }

    async fn list_tools(&self) -> Result<Vec<Value>> {
        let describe =
            |tool: Tool| json!({"name": tool.name(), "description": tool.description(), "inputSchema": tool.schema()});
        Ok(Tool::ALL.into_iter().filter(|tool| self.may_use(*tool)).map(describe).collect())
    }

    async fn call_tool(&self, name: &str, arguments: Object) -> Result<Value> {
        let tool = Tool::ALL.into_iter().find(|tool| tool.name() == name && self.may_use(*tool));
        let Some(tool) = tool else {
            tracing::warn!(tool = name, by = self.provenance(), "a brain tool was refused");
            return Err(Error::Forbidden(format!("Tool not granted: {name}")));
        };
        let brain = self.brains.resolve(self.team()).await;
        let Some(active) = brain.usable().await else {
            return Err(Error::Unavailable("Shared memory is not configured on this backend".into()));
        };
        let (upstream, arguments) = self.request(tool, arguments).await?;
        let options = BrainCall { run_id: Some(&self.grant.envelope.run_id), ..BrainCall::default() };
        let answer = active.client.call(upstream, &arguments, options).await?;
        let text = answer.as_str().map_or_else(|| answer.to_string(), str::to_owned);
        Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
    }
}
