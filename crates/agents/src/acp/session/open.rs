//! From a task to a session that works on it: attach to one that runs, or
//! connect, launch the agent and give it its directory.

use super::*;
use crate::acp::transport::{DialError, Resumption};

impl Session<'_> {
    /// Take up the turn an earlier execution of this step left running. When
    /// its connection is gone its session becomes the checkpoint to go on from.
    pub(super) async fn reattach(&mut self, slot: &mut Slot) -> Result<Option<Reply>> {
        let record = self.desk.record(self.job).await?;
        let Some(stored) = record.acp.filter(|_| record.status == TaskStatus::Working) else { return Ok(None) };
        let same_place = stored.runner_id.as_ref() == self.machine.as_ref().map(|m| &m.id);
        let (Some(connection_id), Some(prompt_id), true) = (&stored.connection_id, stored.prompt_id, same_place) else {
            return Ok(None);
        };
        // The turn is executing already.
        slot.retake().await?;
        // From the first frame: the answer is rebuilt from its updates.
        let from = Resumption { connection_id: connection_id.clone(), last_seq: 0 };
        let opened = match self.site.find(self.job, stored.agent_url.clone()).await {
            Some(address) => {
                self.address = address;
                self.await_machine(true).await;
                let opened = Link::open(self.site.dial(&self.address)?, Some(from), stored.next_id).await;
                self.await_machine(false).await;
                opened
            }
            None => Err(DialError::Lost("its server is gone".into())),
        };
        match opened {
            Ok(link) => {
                let reply = link.connection.expect(prompt_id);
                self.link = Some(link);
                self.session_id = stored.session_id;
                self.cwd = stored.cwd;
                self.view.files.uri = stored.workspace_uri;
                Ok(Some(reply))
            }
            Err(DialError::Retry(why)) if self.machine.is_some() => Err(self.offline(&why)),
            Err(error) => {
                tracing::info!(task = record.id, %error, "the agent's connection is gone, going on from its session");
                self.checkpoint = Some(Checkpoint {
                    session_id: Some(stored.session_id),
                    cwd: stored.cwd,
                    workspace_uri: stored.workspace_uri,
                    ..self.checkpoint_now().await
                });
                // The slot stays: this very task goes on in it.
                Ok(None)
            }
        }
    }

    pub(super) async fn begin(&mut self) -> Result<Reply> {
        self.desk.announce(self.job).await?;
        self.address = self.site.start(self.job).await?;
        self.connect().await?;
        let (binding, base_url) = self.site.audience(self.job);
        self.issued = self.desk.issue(self.job, binding, &base_url).await;
        if !self.issued.withheld.is_empty() {
            let names = self.issued.withheld.join(", ");
            self.note(format!(
                "MCP servers that need a carrier credential are not offered to a runner (enable MCP_BROKER_ENABLED to \
                 broker them): {names}"
            ))
            .await;
        }
        let earlier = self.checkpoint.clone();
        if let Some(checkpoint) = &earlier {
            if let Some(session_id) = &checkpoint.session_id {
                if self.reload(session_id).await? {
                    return self.prompt(checkpoint.continuation(&self.job.options.input)).await;
                }
            }
        }
        self.create().await?;
        self.pictures = self.take_pictures().await?;
        let mut text = self.job.task.prompt.clone();
        let system = &self.job.options.setup.system_prompt;
        if self.job.input("system_prompt_in_prompt").is_some() && !system.is_empty() {
            text = format!("## Your instructions\n{system}\n\n## Your task\n{text}");
        }
        if let Some(checkpoint) = &earlier {
            text = format!("{text}\n\n{}", checkpoint.note());
        }
        self.prompt(text).await
    }

    /// Say on the run that the step waits for its machine.
    async fn await_machine(&self, waiting: bool) {
        let Some(machine) = self.machine.as_ref().filter(|_| !waiting || !self.site.is_ready()) else { return };
        let notes = &self.view.notes;
        if waiting {
            self.note(format!("waiting for machine '{}' to come online", machine.title())).await;
            let since = Utc::now();
            let wait = json!({ "runner_id": machine.id, "runner_name": machine.title(), "since": since });
            notes.set(live::RUNNER_WAIT, Some(wait)).await;
        } else {
            notes.set(live::RUNNER_WAIT, None).await;
        }
    }

    fn offline(&self, why: &str) -> Error {
        let name = self.machine.as_ref().map_or("?", Runner::title);
        Error::Unavailable(format!("[step '{}'] machine '{name}' is offline: {why}", self.job.task.step_id))
    }

    /// A new connection with the agent launched and initialized.
    pub(super) async fn connect(&mut self) -> Result<()> {
        self.await_machine(true).await;
        let opened = Link::open(self.site.dial(&self.address)?, None, 1).await;
        self.await_machine(false).await;
        self.link = Some(opened.map_err(|error| match &self.machine {
            Some(_) => self.offline(&error.to_string()),
            None => self.failed(AcpError::Lost(error.to_string())),
        })?);
        // It reports its workspace when it connects.
        self.machine = self.site.machine().await?;
        self.launch().await.map_err(|e| self.failed(e))
    }

    async fn launch(&mut self) -> Result<(), AcpError> {
        let mut params = Object::new();
        if let Some(agent) = self.site.acp_agent() {
            params.insert("agent".into(), agent.into());
        }
        if let Some(workspace) = self.workspace().await? {
            params.insert("config".into(), json!({ "workspace": workspace }));
        }
        let launched = self.call("_proxy/launch", params.into(), minutes(10)).await?;
        if let (Some(link), Some(id)) = (&self.link, launched["connection_id"].as_str()) {
            link.connection.name(id);
        }
        if let Some(how) = launched["workspace"]["restore"].as_str() {
            let line = self.view.files.restored(how);
            self.note(line).await;
        }
        let client = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
            "clientInfo": { "name": "ai-agents-carrier", "version": "1" },
        });
        let agent = self.call("initialize", client, minutes(5)).await?;
        if let Some(method) = self.job.input("acp_auth_method") {
            self.call("authenticate", json!({ "methodId": method }), minutes(2)).await?;
        }
        self.capabilities = agent["agentCapabilities"].clone();
        self.agent_name = agent["agentInfo"]["name"].as_str().map(str::to_owned);
        Ok(())
    }

    async fn workspace(&mut self) -> Result<Option<Value>, AcpError> {
        let dir = self.directory().await.map_err(AcpError::Lost)?;
        let Some(machine) = &self.machine else { return Ok(None) };
        match files::sync_config(&*self.desk.archives, &self.job.options.setup.extra, machine, &dir).await {
            Ok(synced) => Ok(synced.map(|(config, uri)| {
                self.view.files.uri = Some(uri);
                config
            })),
            Err(why) => {
                self.note(format!("workspace not synced: {why}")).await;
                Ok(None)
            }
        }
    }

    /// The session's working directory. One made for this run is recorded on
    /// it, to be removed when the run is over; a configured one belongs to the
    /// machine's owner, an earlier attempt's is on record already.
    pub(super) async fn directory(&mut self) -> Result<String, String> {
        if let Some(dir) = &self.cwd {
            return Ok(dir.clone());
        }
        let run_id = &self.job.task.run_id;
        let earlier = self.checkpoint.as_ref().and_then(|c| c.cwd.clone());
        let configured = self.job.input("acp_cwd").and_then(Value::as_str).map(str::to_owned);
        let dir = match earlier.or(configured) {
            Some(dir) => dir,
            None => {
                let dir = files::session_dir(self.machine.as_ref(), run_id)?;
                if let Some(machine) = &self.machine {
                    let used = RunnerWorkspace {
                        step_id: self.job.task.step_id.clone(),
                        runner_id: machine.id.clone(),
                        dir: dir.clone(),
                        recorded_at: Utc::now(),
                    };
                    if let Err(error) = self.desk.runs.add_workspace(run_id, &used).await {
                        tracing::warn!(run = run_id, dir, %error, "a directory on a machine could not be recorded");
                    }
                }
                dir
            }
        };
        self.cwd = Some(dir.clone());
        Ok(dir)
    }
}
