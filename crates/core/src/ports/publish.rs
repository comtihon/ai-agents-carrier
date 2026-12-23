use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{Error, Object, Result, Value};

/// One message, ready to send.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishRequest {
    /// `projects/<p>/topics/<t>`.
    pub topic: String,
    pub data: Vec<u8>,
    pub attributes: BTreeMap<String, String>,
    pub timeout: Duration,
}

/// A message broker (Google Cloud Pub/Sub).
#[async_trait]
pub trait Publisher: Send + Sync {
    /// The broker's message id.
    async fn publish(&self, request: PublishRequest) -> Result<String>;
}

/// A message as an author describes it: the `pubsub_publish` step and an agent
/// step's `on_start_publish`. String fields are templates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishSpec {
    pub topic: String,
    #[serde(default)]
    pub project_id: Option<String>,
    /// An object or list (sent as JSON), or a string.
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub attributes: Option<Object>,
    #[serde(default)]
    pub timeout_seconds: Option<f64>,
}

impl PublishSpec {
    /// Structural check on save. The topic is usually a template and the
    /// allow-list belongs to the deployment, so both are enforced on publish.
    pub fn validate(&self) -> Result<()> {
        let invalid = |message: &str| Err(Error::Invalid(message.to_owned()));
        if self.topic.trim().is_empty() {
            return invalid("'topic' is required");
        }
        if self.topic.starts_with("projects/") && !self.topic.contains('{') {
            full_topic(&self.topic, None)?;
        }
        if !matches!(&self.data, None | Some(Value::Null | Value::Object(_) | Value::Array(_) | Value::String(_))) {
            return invalid("'data' must be an object, list or string");
        }
        for (name, value) in self.attributes.iter().flatten() {
            if value.is_object() || value.is_array() {
                return Err(Error::Invalid(format!("attribute '{name}' must be a string")));
            }
        }
        if self.timeout_seconds.is_some_and(|t| !t.is_finite() || t <= 0.0) {
            return invalid("'timeout_seconds' must be a positive number");
        }
        Ok(())
    }
}

/// Which topics may be published to. Empty by default: nothing.
#[derive(Debug, Clone, Default)]
pub struct TopicPolicy {
    pub project_id: Option<String>,
    /// Globs matched against the full path and the short name.
    pub allowed_topics: Vec<String>,
}

impl TopicPolicy {
    /// The full path of an already rendered topic, if it may be published to.
    pub fn resolve(&self, topic: &str, project_id: Option<&str>) -> Result<String> {
        let project = project_id.map(str::trim).filter(|p| !p.is_empty()).or(self.project_id.as_deref());
        let path = full_topic(topic, project)?;
        if self.allowed_topics.is_empty() {
            return Err(Error::Forbidden(
                "publishing to Pub/Sub is disabled on this backend (PUBSUB_PUBLISH_ALLOWED_TOPICS is empty)".into(),
            ));
        }
        let short = path.rsplit('/').next().unwrap_or_default();
        if self.allowed_topics.iter().any(|glob| glob_match(glob, &path) || glob_match(glob, short)) {
            return Ok(path);
        }
        Err(Error::Forbidden(format!("Pub/Sub topic '{path}' is not in PUBSUB_PUBLISH_ALLOWED_TOPICS")))
    }
}

/// `projects/<p>/topics/<t>` for a short name or a full path.
pub fn full_topic(topic: &str, project_id: Option<&str>) -> Result<String> {
    let topic = topic.trim();
    if topic.is_empty() {
        return Err(Error::Invalid("pubsub_publish needs a non-empty 'topic'".into()));
    }
    if topic.starts_with("projects/") {
        return match topic.split('/').collect::<Vec<_>>()[..] {
            ["projects", project, "topics", name] if !project.is_empty() && !name.is_empty() => Ok(topic.to_owned()),
            _ => {
                Err(Error::Invalid(format!("invalid Pub/Sub topic path '{topic}' (expected projects/<p>/topics/<t>)")))
            }
        };
    }
    if topic.contains('/') {
        return Err(Error::Invalid(format!("invalid Pub/Sub topic name '{topic}'")));
    }
    let project = project_id.filter(|p| !p.is_empty()).ok_or_else(|| {
        Error::Invalid(format!(
            "Pub/Sub topic '{topic}' is a short name and no project is configured — set PUBSUB_PROJECT_ID, \
             the step's project_id, or use a full projects/<p>/topics/<t> path"
        ))
    })?;
    Ok(format!("projects/{project}/topics/{topic}"))
}

/// `*` and `?`, case-sensitive, over the whole text.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (pattern, text): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(c) if *c == '?' || *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((at, from)) = star else { return false };
                star = Some((at, from + 1));
                p = at + 1;
                t = from + 1;
            }
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_is_closed_unless_the_topic_is_listed() {
        let policy = |globs: &[&str]| TopicPolicy {
            project_id: Some("acme".into()),
            allowed_topics: globs.iter().map(|g| (*g).to_owned()).collect(),
        };
        assert!(matches!(policy(&[]).resolve("builds", None), Err(Error::Forbidden(_))));
        assert!(matches!(policy(&["other*"]).resolve("builds", None), Err(Error::Forbidden(_))));
        assert_eq!(policy(&["b*s"]).resolve("builds", None).unwrap(), "projects/acme/topics/builds");
        assert_eq!(policy(&["projects/x/*"]).resolve("t", Some("x")).unwrap(), "projects/x/topics/t");
        assert!(policy(&["*"]).resolve("projects/acme/builds", None).is_err());
        assert!(policy(&["*"]).resolve("a/b", None).is_err());
        assert!(TopicPolicy { project_id: None, allowed_topics: vec!["*".into()] }.resolve("t", None).is_err());
    }

    #[test]
    fn validation_is_structural() {
        let spec = |value: Value| serde_json::from_value::<PublishSpec>(value).unwrap().validate();
        assert!(spec(crate::json!({"topic": "{t}", "data": {"a": "{b}"}, "attributes": {"n": 1}})).is_ok());
        for bad in [
            crate::json!({"topic": " "}),
            crate::json!({"topic": "projects/x/y"}),
            crate::json!({"topic": "t", "data": 5}),
            crate::json!({"topic": "t", "attributes": {"a": {}}}),
            crate::json!({"topic": "t", "timeout_seconds": 0}),
        ] {
            assert!(spec(bad.clone()).is_err(), "{bad}");
        }
    }
}
