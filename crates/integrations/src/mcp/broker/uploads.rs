//! The second half of `upload_files`, and of `merge_base_branch` with large
//! files: what an agent sends from its shell.
//!
//! The tool call leaves a ticket in the key-value store and hands out its id in
//! a URL and its secret in a header. The secret stands for the checked call and
//! nothing else, so the request needs no grant; but the grant the ticket was
//! made for must still be valid. Tickets survive a restart of carrier.

use std::collections::BTreeMap;
use std::time::Duration;

use carrier_agents::runners::random_secret;
use carrier_auth::{bearer, secrets_match};
use carrier_core::{json, Error, Result, Value};
use carrier_net::jws;
use serde::{Deserialize, Serialize};

use super::tools::{own_access, McpBroker, McpSession};
use super::{Admitted, Audit};
use crate::github::{AgentAccess, MergePlan, Plan, ResolveTool, UploadTool};

const TICKETS: &str = "agent_uploads";
/// How long a URL can be used, and how long sending the files may take.
pub const UPLOAD_WINDOW: Duration = Duration::from_secs(600);
/// Largest request body: the files and what `multipart/form-data` adds.
pub const UPLOAD_LIMIT: usize = 20 << 20;
/// Between the server and the id of the ticket in the path.
pub const UPLOAD_PATH: &str = "/uploads/";

/// A checked call that waits for its files.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Announced {
    Files(Plan),
    Merge(MergePlan),
}

impl Announced {
    fn tool(&self) -> &'static str {
        match self {
            Self::Files(_) => UploadTool::NAME,
            Self::Merge(_) => ResolveTool::NAME,
        }
    }

    fn parts(&self) -> Vec<(String, &str)> {
        match self {
            Self::Files(plan) => plan.parts().collect(),
            Self::Merge(plan) => plan.parts().collect(),
        }
    }
}

/// Holds no secret in the clear.
#[derive(Serialize, Deserialize)]
struct Ticket {
    secret_hash: String,
    server: String,
    sender: Admitted,
    plan: Announced,
}

fn hash(secret: &str) -> String {
    jws::encode(jws::sha256(secret))
}

/// `text` as one word of a POSIX shell.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn command(url: &str, secret: &str, plan: &Announced) -> String {
    // curl's own quotes: a path may contain `,` and `;`.
    let part =
        |(name, path): (String, &str)| format!(" -F {}", quoted(&format!("{name}=@\"{}\"", path.replace('"', "\\\""))));
    let parts: String = plan.parts().into_iter().map(part).collect();
    // As a bearer token it is redacted wherever commands of agents are shown.
    format!("curl -sS -X POST -H {}{parts} {}", quoted(&format!("Authorization: Bearer {secret}")), quoted(url))
}

impl McpSession {
    /// Hand out what to send the files with.
    pub(super) async fn announce(&self, plan: Announced) -> Result<Value> {
        let (id, secret) = (uuid::Uuid::new_v4().simple().to_string(), random_secret()?);
        let url = format!("{}{UPLOAD_PATH}{id}", self.url.trim_end_matches('/'));
        let command = command(&url, &secret, &plan);
        let server = self.upstream.server.name.clone();
        let ticket = Ticket { secret_hash: hash(&secret), server, sender: self.sender.clone(), plan };
        let ticket = serde_json::to_value(ticket).map_err(Error::internal)?;
        self.tickets.set(TICKETS, &id, ticket, Some(UPLOAD_WINDOW)).await?;
        Ok(json!({
            "status": "waiting_for_files", "upload_url": url, "command": command,
            "expires_in_seconds": UPLOAD_WINDOW.as_secs(), "max_bytes": UPLOAD_LIMIT,
            "next": "Nothing is committed yet. Run the command once in the root of your checkout; it prints the new \
                     head_sha, or in detail what went wrong. After a failure call this tool again.",
        }))
    }
}

/// An upload whose ticket was accepted. The ticket is used up.
pub struct Upload {
    session: McpSession,
    plan: Announced,
}

impl McpBroker {
    /// `POST /mcp/proxy/<server>/uploads/<id>`, before the body is read.
    pub async fn upload(&self, server: &str, id: &str, authorization: Option<&str>) -> Result<Upload> {
        let audit = Audit::new("upload", server);
        let refuse = |ticket: Option<&Ticket>, outcome: &str| {
            let tool = ticket.map_or(UploadTool::NAME, |ticket| ticket.plan.tool());
            audit.log(ticket.map(|ticket| &ticket.sender), tool, outcome, None);
            let why =
                "this upload is unknown, expired or was used already: call the tool that gave you the command again";
            Error::Unauthorized(why.into())
        };
        let Some(stored) = self.tickets.get(TICKETS, id).await? else {
            return Err(refuse(None, "rejected: no such upload"));
        };
        let ticket: Ticket = serde_json::from_value(stored).map_err(Error::internal)?;
        let presented = bearer(authorization).map(hash).unwrap_or_default();
        if !secrets_match(&presented, &ticket.secret_hash) || ticket.server != server {
            return Err(refuse(None, "rejected: wrong secret"));
        }
        // Of requests at the same time only one gets it.
        if self.tickets.take(TICKETS, id).await?.is_none() {
            return Err(refuse(Some(&ticket), "rejected: used already"));
        }
        let Some(upstream) = self.servers.get(server).filter(|u| u.server.brokered()).cloned() else {
            return Err(refuse(Some(&ticket), "rejected: no such server"));
        };
        let upload = Upload { session: self.session(upstream, ticket.sender, String::new()), plan: ticket.plan };
        upload.check_grant().await?;
        Ok(upload)
    }
}

impl Upload {
    fn log(&self, outcome: &str) {
        let audit = Audit::new("upload", &self.session.upstream.server.name);
        audit.log(Some(&self.session.sender), self.plan.tool(), outcome, None);
    }

    /// The run may have ended since the tool call.
    async fn check_grant(&self) -> Result<()> {
        self.session.grants.still_valid(&self.session.sender.grant).await.map_err(|error| {
            self.log(&format!("rejected: {error}"));
            Error::Forbidden("the run this upload belongs to is over; nothing was committed".into())
        })
    }

    /// The files could not be read.
    pub fn abandon(self, why: &str) {
        self.log(&format!("error: {why}"));
    }

    /// Commit the files, by the name of their part of the form.
    pub async fn commit(self, parts: BTreeMap<String, Vec<u8>>) -> Result<Value> {
        match self.push(parts).await {
            Ok(answer) => {
                match answer["app"].as_str() {
                    Some(app) => {
                        let audit = Audit::new("upload", &self.session.upstream.server.name);
                        let line = audit.record_as(app, &self.session.sender, self.plan.tool(), "ok");
                        tracing::info!("broker_audit {line}");
                    }
                    None => self.log("ok"),
                }
                Ok(answer)
            }
            Err(error) if McpSession::is_for_the_agent(&error) => {
                self.log("error");
                Err(error)
            }
            Err(error) => {
                self.log("error");
                let server = &self.session.upstream.server.name;
                tracing::warn!(server, %error, "committing uploaded files failed");
                let why = "GitHub could not be reached or failed: look at the head of the branch before you try again";
                Err(Error::Upstream(why.into()))
            }
        }
    }

    async fn push(&self, parts: BTreeMap<String, Vec<u8>>) -> Result<Value> {
        let limits = self.session.own_limits(self.plan.tool());
        let limits = limits.ok_or_else(|| Error::Forbidden("this agent may not upload files".into()))?;
        let workflow = self.session.workflow();
        let (fallback_app, workflow) = (self.session.fallback_app(), Some(&workflow));
        let access = AgentAccess { fallback_app, workflow, ..own_access(&self.session.upstream, &limits)? };
        match &self.plan {
            Announced::Files(plan) => {
                let ready = UploadTool(access).commit(plan, parts).await?;
                self.check_grant().await?;
                ready.publish().await
            }
            Announced::Merge(plan) => {
                let tool = ResolveTool(access);
                let stored = tool.store(plan, parts).await?;
                self.check_grant().await?;
                tool.finish(plan.clone(), &stored).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_reads_the_command_as_it_was_meant() {
        assert_eq!(quoted("it's $(x) `y`"), r"'it'\''s $(x) `y`'");
    }
}
