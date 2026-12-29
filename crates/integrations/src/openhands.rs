//! OpenHands: coding tasks in remote conversations.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{CodingPace, CodingService, CodingTask};
use carrier_core::{json, Error, Result, Value};
use carrier_net::HttpClient;
use reqwest::Method;
use tokio::time::Instant;

use crate::shared::http::{context, exchange, Reply};
use crate::shared::json::{cut, text};

const CONVERSATIONS: &str = "/api/v1/app-conversations";
const START_TASKS: &str = "/api/v1/app-conversations/start-tasks";
/// Polls in a row that may fail before a task is given up.
const TOLERATED_FAILURES: u32 = 5;
/// Conversation id in mock mode.
const MOCK: &str = "mock";

/// `OPENHANDS_*`.
#[derive(Clone)]
pub struct OpenHandsConfig {
    /// Where the service is.
    pub base_url: String,
    /// Empty = none.
    pub api_key: String,
    /// Limit of one request.
    pub timeout: Duration,
    /// Limit of one task.
    pub task_timeout: Duration,
    /// Between two looks at a task.
    pub poll_interval: Duration,
    /// Pretend every task succeeds; nothing is contacted.
    pub mock: bool,
}

/// OpenHands as a [`CodingService`].
pub struct OpenHands {
    http: HttpClient,
    config: OpenHandsConfig,
}

impl OpenHands {
    /// A client; nothing is contacted yet.
    pub fn new(http: HttpClient, config: OpenHandsConfig) -> Self {
        Self { http, config }
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Result<Reply> {
        let url = format!("{}{path}", self.config.base_url.trim_end_matches('/'));
        let mut request = self.http.request(method, &url);
        if !self.config.api_key.is_empty() {
            request = request.bearer_auth(&self.config.api_key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        exchange(&self.http, request, self.config.timeout).await.map_err(|e| context("OpenHands", e))
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let reply = self.send(method, path, body).await?;
        if reply.is_success() {
            return Ok(reply.json());
        }
        let message = format!("OpenHands answered {}: {}", reply.status, reply.excerpt(300));
        Err(if reply.status == 429 || reply.status >= 500 {
            Error::Unavailable(message)
        } else {
            Error::Upstream(message)
        })
    }

    /// One item by id; `None` when the service does not know it.
    async fn find(&self, path: &str, id: &str) -> Result<Option<Value>> {
        let ids = url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>();
        let found = self.call(Method::GET, &format!("{path}?ids={ids}"), None).await?;
        Ok(found.get(0).filter(|item| !item.is_null()).cloned())
    }

    /// Look at an item until `done` says so.
    async fn poll(&self, what: &str, path: &str, id: &str, done: fn(&Value) -> bool) -> Result<Value> {
        let deadline = Instant::now() + self.config.task_timeout;
        let mut failures = 0;
        while Instant::now() < deadline {
            tokio::time::sleep(self.config.poll_interval).await;
            match self.find(path, id).await {
                Ok(Some(item)) if done(&item) => return Ok(item),
                Ok(Some(_)) => failures = 0,
                Ok(None) => return Err(unknown(what, id)),
                Err(error) if error.is_transient() && failures < TOLERATED_FAILURES => failures += 1,
                Err(error) => return Err(error),
            }
        }
        let limit = self.config.task_timeout.as_secs();
        Err(Error::Upstream(format!("OpenHands {what} {id} did not finish within {limit}s")))
    }
}

/// The agent clones with its own access: OpenHands' checkout before the
/// conversation fails for branches other than the default one.
fn instructions(task: &CodingTask) -> String {
    let repos: Vec<_> = task.repo.split(',').map(str::trim).filter(|r| !r.is_empty()).collect();
    let branch = task.branch.as_deref().filter(|b| !b.is_empty());
    let preface = match (repos.as_slice(), branch) {
        ([], _) => return task.instructions.clone(),
        ([repo], branch) => {
            let on = branch.map(|b| format!(" on branch `{b}`")).unwrap_or_default();
            format!(
                "Before doing anything else, clone repository `{repo}`{on} into a sub-directory of the current \
                 working directory and `cd` into it."
            )
        }
        (repos, branch) => {
            let list = repos.iter().map(|r| format!("- `{r}`")).collect::<Vec<_>>().join("\n");
            let on = branch.map(|b| format!("\nUse branch `{b}` for each repository.\n")).unwrap_or_default();
            format!(
                "Before doing anything else, clone the following repositories into sub-directories of the current \
                 working directory:\n\n{list}{on}"
            )
        }
    };
    format!("{preface}\n\n{}", task.instructions)
}

fn started(task: &Value) -> bool {
    matches!(task["status"].as_str(), Some("READY" | "ERROR"))
}

fn ended(conversation: &Value) -> bool {
    matches!(conversation["execution_status"].as_str(), Some("finished" | "error" | "stuck"))
}

fn unknown(what: &str, id: &str) -> Error {
    Error::Upstream(format!("OpenHands {what} {id} not found"))
}

/// What the step stores of a conversation that ended.
fn outcome(id: &str, conversation: &Value, task: &CodingTask) -> Value {
    json!({
        "conversation_id": id,
        "execution_status": conversation["execution_status"],
        "conversation_url": conversation["conversation_url"],
        "selected_repository": task.repo,
        "selected_branch": task.branch,
    })
}

fn mock_result(task: &CodingTask) -> Value {
    let name = || format!("feature/openhands-{}", cut(&task.repo.replace('/', "-"), 20));
    json!({
        "status": "success",
        "branch": task.branch.clone().filter(|b| !b.is_empty()).unwrap_or_else(name),
        "summary": format!("Mock execution completed for '{}'.", task.repo),
        "mock": true,
    })
}

#[async_trait]
impl CodingService for OpenHands {
    async fn start(&self, task: &CodingTask) -> Result<String> {
        if self.config.mock {
            return Ok(MOCK.into());
        }
        let content = json!([{"type": "text", "text": instructions(task)}]);
        let mut body = json!({
            "trigger": "openhands_api",
            "initial_message": {"role": "user", "content": content, "run": true},
        });
        if let Some(id) = task.conversation_id.as_deref().filter(|id| !id.is_empty()) {
            // Without this check a removed conversation would fail the task.
            match self.find(CONVERSATIONS, id).await {
                Ok(Some(_)) => body["conversation_id"] = json!(id),
                _ => tracing::warn!(conversation = id, "OpenHands conversation not found, starting a new one"),
            }
        }
        let mut start = self.call(Method::POST, CONVERSATIONS, Some(body)).await?;
        if !started(&start) {
            let id = text(&start["id"]);
            start = self.poll("start task", START_TASKS, &id, started).await?;
        }
        if start["status"] == "ERROR" {
            let why = text(&start["detail"]);
            return Err(Error::Upstream(format!("OpenHands failed to start the conversation: {why}")));
        }
        let id = start["app_conversation_id"].as_str().filter(|id| !id.is_empty());
        id.map(str::to_owned).ok_or_else(|| Error::Upstream("OpenHands named no conversation".into()))
    }

    async fn wait(&self, conversation_id: &str, task: &CodingTask) -> Result<Value> {
        if self.config.mock {
            return Ok(mock_result(task));
        }
        let conversation = self.poll("conversation", CONVERSATIONS, conversation_id, ended).await?;
        Ok(outcome(conversation_id, &conversation, task))
    }

    async fn look(&self, conversation_id: &str, task: &CodingTask) -> Result<Option<Value>> {
        if self.config.mock {
            return Ok(Some(mock_result(task)));
        }
        let conversation = self.find(CONVERSATIONS, conversation_id).await?;
        let conversation = conversation.ok_or_else(|| unknown("conversation", conversation_id))?;
        Ok(ended(&conversation).then(|| outcome(conversation_id, &conversation, task)))
    }

    fn pace(&self) -> CodingPace {
        let poll = if self.config.mock { Duration::ZERO } else { self.config.poll_interval };
        CodingPace { poll, limit: self.config.task_timeout }
    }

    async fn close(&self, conversation_id: &str) -> Result<()> {
        if self.config.mock {
            return Ok(());
        }
        let id = percent_encoding::utf8_percent_encode(conversation_id, percent_encoding::NON_ALPHANUMERIC);
        let id = id.to_string().replace("%2D", "-");
        let reply = self.send(Method::DELETE, &format!("{CONVERSATIONS}/{id}"), None).await?;
        if reply.is_success() || reply.status == 404 {
            return Ok(());
        }
        Err(Error::Upstream(format!("OpenHands answered {} to closing {conversation_id}", reply.status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{clients, Api};

    fn service(api: &Api, mock: bool) -> OpenHands {
        let config = OpenHandsConfig {
            base_url: api.url(),
            api_key: "key".into(),
            timeout: Duration::from_secs(5),
            task_timeout: Duration::from_millis(500),
            poll_interval: Duration::from_millis(1),
            mock,
        };
        OpenHands::new(clients().trusted, config)
    }

    fn task() -> CodingTask {
        CodingTask {
            repo: "acme/api".into(),
            branch: Some("dev".into()),
            instructions: "Fix it".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_task_from_start_to_end() {
        let api = Api::start().await;
        let conversations = format!("GET {CONVERSATIONS}");
        api.on(&format!("POST {CONVERSATIONS}"), 200, json!({"id": "t1", "status": "WORKING"}));
        api.on(&format!("GET {START_TASKS}"), 200, json!([{"id": "t1", "status": "WORKING"}])).then(
            &format!("GET {START_TASKS}"),
            200,
            json!([{"status": "READY", "app_conversation_id": "c-1"}]),
        );
        api.on(&conversations, 200, json!([{"execution_status": "running"}]))
            .then(&conversations, 503, json!({}))
            .then(&conversations, 200, json!([{"execution_status": "finished", "conversation_url": "u"}]));
        api.on(&format!("DELETE {CONVERSATIONS}/c-1"), 204, Value::Null);
        let service = service(&api, false);
        let id = service.start(&task()).await.unwrap();
        assert_eq!(
            service.wait(&id, &task()).await.unwrap(),
            json!({
            "conversation_id": "c-1", "execution_status": "finished", "conversation_url": "u",
            "selected_repository": "acme/api", "selected_branch": "dev"})
        );
        assert_eq!(service.look(&id, &task()).await.unwrap().unwrap()["execution_status"], "finished");
        service.close(&id).await.unwrap();
        service.close("gone").await.unwrap();
        let text = "Before doing anything else, clone repository `acme/api` on branch `dev` into a sub-directory of \
                    the current working directory and `cd` into it.\n\nFix it";
        assert_eq!(
            api.bodies(&format!("POST {CONVERSATIONS}")).await,
            [json!({
            "trigger": "openhands_api",
            "initial_message": {"role": "user", "content": [{"type": "text", "text": text}], "run": true}})]
        );
        assert_eq!(api.requests().await[0].headers["authorization"], "Bearer key");
    }

    #[tokio::test]
    async fn conversations_are_continued_while_they_exist() {
        for (known, expected) in [(json!([{}]), json!("old")), (json!([null]), Value::Null)] {
            let api = Api::start().await;
            api.on(&format!("GET {CONVERSATIONS}"), 200, known);
            let start = json!({"status": "READY", "app_conversation_id": "c"});
            api.on(&format!("POST {CONVERSATIONS}"), 200, start);
            let task = CodingTask { conversation_id: Some("old".into()), ..task() };
            service(&api, false).start(&task).await.unwrap();
            assert_eq!(api.bodies(&format!("POST {CONVERSATIONS}")).await[0]["conversation_id"], expected);
        }
    }

    #[tokio::test]
    async fn failures() {
        let api = Api::start().await;
        api.on(&format!("POST {CONVERSATIONS}"), 200, json!({"status": "ERROR", "detail": "no sandbox"}));
        let service = service(&api, false);
        assert!(service.start(&task()).await.unwrap_err().to_string().contains("no sandbox"));
        api.on(&format!("GET {CONVERSATIONS}"), 200, json!([]));
        assert!(service.wait("c", &task()).await.unwrap_err().to_string().contains("not found"));
        assert!(service.look("c", &task()).await.unwrap_err().to_string().contains("not found"));
        api.on(&format!("GET {CONVERSATIONS}"), 200, json!([{"execution_status": "running"}]));
        assert_eq!(service.look("c", &task()).await, Ok(None));
        assert!(service.wait("c", &task()).await.unwrap_err().to_string().contains("did not finish"));
        api.on(&format!("GET {CONVERSATIONS}"), 500, json!({}));
        assert!(service.wait("c", &task()).await.unwrap_err().is_transient());
    }

    #[tokio::test]
    async fn mock_mode_contacts_nobody() {
        let api = Api::start().await;
        let service = service(&api, true);
        let task = CodingTask { repo: "acme/a-very-long-repository".into(), ..Default::default() };
        let id = service.start(&task).await.unwrap();
        assert_eq!(
            service.wait(&id, &task).await.unwrap(),
            json!({
            "status": "success", "branch": "feature/openhands-acme-a-very-long-rep",
            "summary": "Mock execution completed for 'acme/a-very-long-repository'.", "mock": true})
        );
        service.close(&id).await.unwrap();
        assert!(api.requests().await.is_empty());
    }

    #[test]
    fn several_repositories() {
        let task = CodingTask {
            repo: "a/b, c/d".into(),
            branch: Some("x".into()),
            instructions: "Go".into(),
            ..Default::default()
        };
        assert_eq!(
            instructions(&task),
            "Before doing anything else, clone the following repositories into sub-directories of the current working \
             directory:\n\n- `a/b`\n- `c/d`\nUse branch `x` for each repository.\n\n\nGo"
        );
        assert_eq!(instructions(&CodingTask { instructions: "Go".into(), ..Default::default() }), "Go");
    }
}
