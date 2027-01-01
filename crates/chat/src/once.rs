use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Result, Value};
use ring::digest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const NAMESPACE: &str = "chat_operations";
/// How long a repeat still gets the first result.
pub(crate) const REMEMBERED: Duration = Duration::from_secs(24 * 60 * 60);
/// A claim outlives the work it protects: when the process dies, a repeat may
/// try again after it, and never while the first one is still at work.
const CLAIMED: Duration = Duration::from_secs(60);
const MAX_WORK: Duration = Duration::from_secs(30);
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// The client's id of an operation. It becomes part of keys and of entry ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpId(String);

impl OpId {
    pub fn parse(text: &str) -> Result<Self> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        if text.is_empty() || text.len() > 64 || !text.chars().all(allowed) {
            return Err(Error::Invalid("op_id must be 1 to 64 letters, digits, '-' or '_'".into()));
        }
        Ok(Self(text.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OpId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    /// Digest of what was asked.
    body: String,
    done: bool,
    result: Value,
}

/// Does each operation of a client once, however often it is sent.
#[derive(Clone)]
pub struct Operations {
    values: Arc<dyn KeyValueStore>,
}

impl Operations {
    pub fn new(values: Arc<dyn KeyValueStore>) -> Self {
        Self { values }
    }

    /// Run `action`, or return what it returned the first time.
    ///
    /// `scope` keeps clients apart: name the user and the session. `body` is
    /// everything that was asked, the route included; the same `op` with
    /// another one is a conflict. A failure is not remembered, so the client
    /// may send the operation again. If the process dies inside `action`, it
    /// runs again on a later repeat, so what it stores has to bear that.
    pub async fn once<T, F>(&self, scope: &str, op: &OpId, body: &Value, action: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T>>,
    {
        let key = format!("{scope}:{op}");
        let body = digest_of(body);
        let claim = record(&body, false, Value::Null)?;
        while !self.values.set_once(NAMESPACE, &key, claim.clone(), Some(CLAIMED)).await? {
            // `None`: given up or expired just now.
            let Some(stored) = self.values.get(NAMESPACE, &key).await? else { continue };
            let stored: Record = serde_json::from_value(stored).map_err(Error::internal)?;
            if stored.body != body {
                return Err(Error::Conflict(format!("op_id '{op}' was already used for something else")));
            }
            if stored.done {
                return serde_json::from_value(stored.result).map_err(Error::internal);
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
        let late = || Error::Unavailable(format!("operation '{op}' took too long, try again"));
        let result = match tokio::time::timeout(MAX_WORK, action).await.unwrap_or_else(|_| Err(late())) {
            Ok(result) => result,
            Err(error) => {
                if let Err(error) = self.values.delete(NAMESPACE, &key).await {
                    tracing::warn!(%error, "a failed chat operation can be repeated only when its claim expires");
                }
                return Err(error);
            }
        };
        let done = record(&body, true, serde_json::to_value(&result).map_err(Error::internal)?)?;
        if let Err(error) = self.values.set(NAMESPACE, &key, done, Some(REMEMBERED)).await {
            // It is done; saying otherwise would make the client repeat it.
            tracing::warn!(%error, "could not remember the result of a chat operation");
        }
        Ok(result)
    }
}

fn record(body: &str, done: bool, result: Value) -> Result<Value> {
    serde_json::to_value(Record { body: body.to_owned(), done, result }).map_err(Error::internal)
}

fn digest_of(body: &Value) -> String {
    let digest = digest::digest(&digest::SHA256, body.to_string().as_bytes());
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}
