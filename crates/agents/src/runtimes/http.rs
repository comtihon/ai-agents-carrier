//! The HTTP protocol of pi-cloud-agent, and the health check every agent
//! server answers.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::HttpClient;
use reqwest::Method;
use serde::Deserialize;
use tokio::time::Instant;

const HEALTH_POLL: Duration = Duration::from_millis(500);
/// How often a starting server is checked for having died.
const STATE_CHECK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Working,
    Finished,
    Failed,
    /// It has no task: it never got one, or lost it.
    #[default]
    Idle,
    #[serde(other)]
    Unknown,
}

/// What `GET /poll` says. Each output is delivered once.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Poll {
    pub status: AgentState,
    /// `{type: "final" | "progress", content}`.
    pub outputs: Vec<Value>,
}

impl Poll {
    pub fn progress(&self) -> impl Iterator<Item = &str> {
        let lines = self.outputs.iter().filter(|o| o["type"] == "progress");
        lines.filter_map(|o| o["content"]["message"].as_str()).filter(|m| !m.is_empty() && !m.starts_with("__"))
    }
}

/// The last `final` output among `outputs`.
pub(crate) fn final_output(outputs: &[Value]) -> Option<Object> {
    outputs.iter().rev().find(|o| o["type"] == "final").map(|o| match &o["content"] {
        Value::Object(output) => output.clone(),
        other => Object::from_iter([("result".to_owned(), other.clone())]),
    })
}

/// Tells why a starting server will never be healthy.
#[async_trait]
pub(super) trait Probe: Send + Sync {
    /// `Some` when it is gone, with what it said last.
    async fn died(&self) -> Option<String>;
    /// Its last output, for the error of a server that is only slow.
    async fn tail(&self) -> String;
}

/// Client of agent servers.
#[derive(Clone)]
pub struct AgentHttp {
    http: HttpClient,
}

impl AgentHttp {
    /// `http` must reach the agents: the cluster's network, localhost.
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    async fn post(&self, url: String, body: &Value, timeout: u64) -> Result<Value> {
        let request = self.http.request(Method::POST, &url).json(body).timeout(Duration::from_secs(timeout));
        let response = self.http.send(request).await?;
        if response.status().is_success() {
            // Not every agent says something.
            return Ok(response.json().await.unwrap_or_default());
        }
        Err(Error::Upstream(format!("{url} answered with HTTP {}", response.status().as_u16())))
    }

    pub async fn is_healthy(&self, agent_url: &str) -> bool {
        let request = self.http.request(Method::GET, &format!("{agent_url}/health")).timeout(Duration::from_secs(2));
        let response = self.http.send(request).await;
        response.is_ok_and(|r| r.status().as_u16() == 200)
    }

    /// Give the agent its task; it answers at once and works on. False when it
    /// takes the task for one it has had: pi-cloud-agent tells tasks apart by
    /// their run only.
    pub async fn start(&self, agent_url: &str, task: &Value) -> Result<bool> {
        let answer = self.post(format!("{agent_url}/start"), task, 10).await?;
        Ok(answer["status"] != "already_processed")
    }

    pub async fn poll(&self, agent_url: &str) -> Result<Poll> {
        let url = format!("{agent_url}/poll");
        let request = self.http.request(Method::GET, &url).timeout(Duration::from_secs(10));
        let response = self.http.send(request).await?;
        if !response.status().is_success() {
            return Err(Error::Upstream(format!("{url} answered with HTTP {}", response.status().as_u16())));
        }
        response.json().await.map_err(|e| Error::Upstream(format!("{url}: {e}")))
    }

    /// Ask the server to end; it may be gone already.
    pub async fn terminate(&self, agent_url: &str) {
        let _ = self.post(format!("{agent_url}/terminate"), &json!({}), 3).await;
    }

    pub(super) async fn wait_healthy(&self, agent_url: &str, seconds: u64, probe: Option<&dyn Probe>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut checked = Instant::now();
        loop {
            if self.is_healthy(agent_url).await {
                return Ok(());
            }
            if let Some(probe) = probe.filter(|_| checked.elapsed() >= STATE_CHECK) {
                checked = Instant::now();
                if let Some(last) = probe.died().await {
                    return Err(Error::Upstream(format!("exited before becoming healthy. Last output:\n{last}")));
                }
            }
            if Instant::now() >= deadline {
                let last = match probe {
                    Some(probe) => format!(". Last output:\n{}", probe.tail().await),
                    None => String::new(),
                };
                return Err(Error::Upstream(format!("at {agent_url} did not become healthy within {seconds}s{last}")));
            }
            tokio::time::sleep(HEALTH_POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_answers() {
        let poll: Poll = serde_json::from_value(json!({
            "status": "working",
            "outputs": [
                { "type": "progress", "content": { "message": "cloning" } },
                { "type": "progress", "content": { "message": "__token__:{}" } },
                { "type": "final", "content": { "answer": 1 } },
            ],
        }))
        .unwrap();
        assert_eq!(poll.status, AgentState::Working);
        assert_eq!(poll.progress().collect::<Vec<_>>(), ["cloning"]);
        assert_eq!(final_output(&poll.outputs), json!({ "answer": 1 }).as_object().cloned());
        let odd: Poll = serde_json::from_value(json!({ "status": "thinking" })).unwrap();
        assert_eq!((odd.status, final_output(&odd.outputs)), (AgentState::Unknown, None));
        assert_eq!(serde_json::from_value::<Poll>(json!({})).unwrap().status, AgentState::Idle);
    }
}
