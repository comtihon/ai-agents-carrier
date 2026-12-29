use async_trait::async_trait;

use crate::model::Ownership;
use crate::Result;

/// Code written on a step, on its way to the script library.
#[derive(Debug, Clone, Copy)]
pub struct InlineScript<'a> {
    /// What the library derives the script's id from. Built from workflow and
    /// step id: two workflows with a `transform` step must not share a script.
    pub key: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub code: &'a str,
    /// Of the workflow. A script of another owner is never overwritten.
    pub owner: &'a Ownership,
}

/// Keeps code written on steps where it can be found, reused and edited.
#[async_trait]
pub trait ScriptCapture: Send + Sync {
    /// Create or update the script; returns its id.
    async fn capture(&self, script: InlineScript<'_>) -> Result<String>;
}
