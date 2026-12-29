//! One agent task over ACP: start or take up a session, prompt, wait out short
//! limits, and turn what the agent said into the task's output.

use std::time::Duration;

use carrier_core::model::RunnerWorkspace;
use carrier_core::ports::{AgentOutput, Launched, Usage};
use carrier_core::{json, live, Error, Object, Result, Value};
use chrono::Utc;
use tokio::sync::watch;

use super::connection::{AcpError, Reply};
use super::files::{self, FileLog};
use super::link::{Link, View};
use super::mcp::session_servers;
use super::permission::PermissionPolicy;
use super::prompt::{message_text, output_reminder, Checkpoint};
use super::site::{Address, Site};
use super::turn::{add_counts, used, used_by_meta, Said, Turn};
use crate::concurrency::Slot;
use crate::images;
use crate::limits::acp::{classify_prompt_error, PromptLimit};
use crate::limits::meters::Meters;
use crate::limits::LimitKind;
use crate::model::{AgentLimit, AgentSession, Runner, TaskStatus};
use crate::models;
use crate::outcome::{extract_report, has_expected_fields, Report};
use crate::runtimes::{Assignment, Desk};
use crate::setup::Issued;

mod gate;
mod login;
mod meters;
mod open;
mod pictures;

pub(crate) use gate::look;
use gate::{gate, give_back};

const PROTOCOL_VERSION: u32 = 1;
/// Waits for a transient limit before it counts as the account's quota.
const TRANSIENT_RETRIES: u32 = 5;
const MAX_MESSAGE_TURNS: usize = 10;

const fn minutes(n: u64) -> Duration {
    Duration::from_secs(60 * n)
}

/// Run `job` at `site`. Dropping the future leaves the agent running, so that
/// the step can take it up again; whoever ends the run stops the agent.
pub(crate) async fn run(desk: &Desk, job: &Assignment, site: &dyn Site) -> Result<Launched> {
    let machine = site.machine().await?;
    let mut slot = desk.slot(job, machine.as_ref()).await?;
    let result = match gate(desk, job, site, machine.as_ref(), &mut slot).await {
        Ok(Some(after)) => {
            job.notes.flush().await;
            return Ok(Launched::Again { after });
        }
        Ok(None) => {
            let mut session = Session::new(desk, job, site, machine);
            if job.options.recovered {
                // Turns that ended before the restart.
                session.spent = session.view.notes.stored(live::LIVE_TOKEN_USAGE).await;
            }
            let result = session.work(&mut slot).await;
            if let Err(error) = &result {
                give_back(desk, job, error).await?;
            }
            session.view.notes.flush().await;
            if let Some(link) = session.link.take() {
                link.shut_down().await;
            }
            site.stop(job).await;
            result
        }
        Err(error) => {
            give_back(desk, job, &error).await?;
            job.notes.flush().await;
            Err(error)
        }
    };
    // Only once the agent is gone does the next step get its runtime.
    slot.release().await;
    result
}

struct Session<'a> {
    desk: &'a Desk,
    job: &'a Assignment,
    site: &'a dyn Site,
    machine: Option<Runner>,
    address: Address,
    link: Option<Link>,
    view: View,
    quota: meters::Keeper,
    capabilities: Value,
    session_id: String,
    cwd: Option<String>,
    checkpoint: Option<Checkpoint>,
    issued: Issued,
    transient: u32,
    /// What the turns of this attempt used.
    spent: Option<Value>,
    /// A turn did not say what it used.
    unreported: bool,
    /// The task's pictures, until the first prompt took them along.
    pictures: Vec<Value>,
}

impl<'a> Session<'a> {
    fn new(desk: &'a Desk, job: &'a Assignment, site: &'a dyn Site, machine: Option<Runner>) -> Self {
        let runner_id = machine.as_ref().map(|m| m.id.as_str());
        let checkpoint = job.checkpoint.clone();
        let checkpoint = checkpoint.and_then(|c| c.usable(&job.task.agent.id, runner_id, site.acp_agent()));
        let (quota, heard) = watch::channel(None);
        Self {
            quota: meters::Keeper::new(heard),
            view: View {
                meters: Meters::default(),
                quota,
                notes: job.notes.clone(),
                turn: Turn::default(),
                files: FileLog::default(),
                permissions: PermissionPolicy::new(&job.options.setup.blocked_commands, &job.task.agent.agent_input),
                loading: false,
                question: None,
            },
            desk,
            job,
            site,
            machine,
            address: Address::default(),
            link: None,
            capabilities: Value::Null,
            session_id: String::new(),
            cwd: None,
            checkpoint,
            issued: Issued::default(),
            transient: 0,
            spent: None,
            unreported: false,
            pictures: Vec::new(),
        }
    }

    async fn note(&self, line: impl AsRef<str>) {
        self.view.notes.add(line).await;
    }

    fn failed(&self, error: AcpError) -> Error {
        let (step, id) = (&self.job.task.step_id, &self.job.task.agent.id);
        if let (Some(machine), true) = (&self.machine, login::is_refused(&error)) {
            let agent = self.site.acp_agent().unwrap_or(id);
            let what = login::signed_out(agent, machine.title());
            return Error::Unauthorized(format!("[step '{step}'] agent '{id}': {what}"));
        }
        let message = format!("[step '{step}'] agent '{id}': {error}");
        match error {
            AcpError::Method { .. } => Error::Upstream(message),
            AcpError::Lost(_) | AcpError::Restarted(_) | AcpError::Timeout { .. } => Error::Unavailable(message),
        }
    }

    async fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, AcpError> {
        match &mut self.link {
            Some(link) => link.call(&mut self.view, method, params, timeout).await,
            None => Err(AcpError::Lost("not connected".into())),
        }
    }

    async fn work(&mut self, slot: &mut Slot) -> Result<Launched> {
        let mut reply = match self.reattach(slot).await? {
            Some(reply) => reply,
            None => self.begin().await?,
        };
        let mut said = loop {
            match self.take_turn(reply).await {
                Ok(said) => break said,
                Err(AcpError::Method { message, data, code }) => {
                    let tz = self.machine.as_ref().and_then(|m| m.tz.as_deref());
                    let rate = self.view.turn.rate_limit.as_ref();
                    let limit = classify_prompt_error(&message, &data, rate, tz, Utc::now());
                    let Some(limit) = limit else { return Err(self.failed(AcpError::Method { message, data, code })) };
                    self.wait_out(limit, slot).await?;
                    self.reconnect().await?;
                    let carry_on = Checkpoint::default().continuation(&Object::new());
                    reply = self.prompt(carry_on).await?;
                }
                Err(error) => return Err(self.failed(error)),
            }
        };
        if let Some(question) = self.view.question.take() {
            return self.ask(question).await;
        }
        if self.machine.as_ref().zip(self.site.acp_agent()).is_some_and(|(m, a)| m.limits.contains_key(a)) {
            // It answered: whatever limit it had is over.
            self.site.set_limit(None).await;
        }
        for _ in 0..MAX_MESSAGE_TURNS {
            let messages = self.desk.inbox.take(&self.job.task.run_id);
            if messages.is_empty() {
                break;
            }
            self.note(format!("passing {} message(s) from the orchestrator to the agent", messages.len())).await;
            said = said.followed_by(self.further(message_text(&messages)).await?);
            if let Some(question) = self.view.question.take() {
                return self.ask(question).await;
            }
        }
        if self.lacks_output(&said) {
            self.note("asking the agent for the structured output fields").await;
            said = said.followed_by(self.further(output_reminder(&self.job.options.expected)).await?);
        }
        if said.stop_reason == "cancelled" {
            return Err(self.job.error("agent turn was cancelled"));
        }
        self.finish(said).await
    }

    async fn take_turn(&mut self, reply: Reply) -> Result<Said, AcpError> {
        let Some(link) = &mut self.link else { return Err(AcpError::Lost("not connected".into())) };
        let result = tokio::select! {
            result = link.turn(&mut self.view, &self.session_id, reply, &self.desk.inbox) => result,
            () = self.quota.follow(self.site) => return Err(AcpError::Lost("not followed any more".into())),
        };
        self.quota.catch_up(self.site).await;
        if matches!(&result, Err(AcpError::Restarted(restart)) if restart.certain) {
            self.site.restarted().await;
        }
        match &result {
            Ok(result) => self.spend(result).await,
            Err(AcpError::Method { data, .. }) => self.spend(data).await,
            Err(_) => self.spend(&Value::Null).await,
        }
        Ok(self.view.turn.finish(&result?))
    }

    /// Show what the attempt used so far: however it ends, that is known then.
    async fn spend(&mut self, result: &Value) {
        let used = add_counts(used(result), used_by_meta(result));
        self.unreported |= used.is_none();
        self.spent = add_counts(self.spent.take(), used);
        let Some(spent) = &mut self.spent else { return };
        if self.unreported {
            spent["incomplete"] = true.into();
        }
        let spent = spent.clone();
        self.view.notes.show(live::LIVE_TOKEN_USAGE, true, spent).await;
    }

    /// Another turn of the session once the task itself was answered.
    async fn further(&mut self, text: String) -> Result<Said> {
        let reply = self.prompt(text).await?;
        self.take_turn(reply).await.map_err(|e| self.failed(e))
    }

    /// An answer without any of the expected fields. An agent that reported a
    /// failure is not asked again: the reply that says why would be lost.
    fn lacks_output(&self, said: &Said) -> bool {
        let fields: Vec<&str> = self.job.options.expected.iter().map(String::as_str).collect();
        let mut output = Object::from_iter([("result".to_owned(), json!(said.text))]);
        !fields.is_empty()
            && !said.text.is_empty()
            && said.stop_reason == "end_turn"
            && !has_expected_fields(&said.text, &fields)
            && matches!(extract_report(&mut output), Report::Ok | Report::Silent)
    }

    // ─── the session ────────────────────────────────────────────────────

    /// `_meta` of `session/new` and `session/load`.
    fn meta(&self) -> Value {
        let mut config = self.issued.config.clone();
        config.insert("run_id".into(), self.job.task.run_id.clone().into());
        config.insert("task_id".into(), self.job.options.task_id.clone().into());
        let mut meta = json!({ "carrier": config });
        let system = &self.job.options.setup.system_prompt;
        if !system.is_empty() {
            // Read by claude-agent-acp; others ignore it.
            meta["systemPrompt"] = json!({ "type": "preset", "preset": "claude_code", "append": system });
        }
        let options = self.claude_code_options();
        if !options.is_empty() {
            meta["claudeCode"] = json!({ "options": options });
        }
        meta
    }

    /// `agent_input.claude_code_options`, with `agent_input.model` as the model
    /// unless they, or a session option, name one. Only claude-agent-acp reads them.
    fn claude_code_options(&self) -> Object {
        let mut options = self.job.input("claude_code_options").and_then(Value::as_object).cloned().unwrap_or_default();
        let session_option = self.job.input("acp_config_options").and_then(|o| o.get("model"));
        if let Some(model) = self.job.input("model").filter(|m| m.is_string() && session_option.is_none()) {
            options.entry("model").or_insert_with(|| model.clone());
        }
        options
    }

    async fn session_params(&mut self) -> Result<Object> {
        let cwd = self.directory().await.map_err(|e| self.job.error(e))?;
        let (servers, dropped) = session_servers(&self.issued.servers, &self.capabilities);
        if !dropped.is_empty() {
            self.note(format!("agent cannot reach MCP servers over HTTP/SSE, skipped: {}", dropped.join(", "))).await;
        }
        let params = json!({ "cwd": cwd, "mcpServers": servers, "_meta": self.meta() });
        Ok(params.as_object().cloned().unwrap_or_default())
    }

    async fn create(&mut self) -> Result<()> {
        let params = self.session_params().await?;
        let session = self.call("session/new", params.into(), minutes(15)).await.map_err(|e| self.failed(e))?;
        let id =
            session["sessionId"].as_str().ok_or_else(|| self.job.error("the agent opened a session without an id"))?;
        self.session_id = id.to_owned();
        if let (Some(machine), Some(agent)) = (&self.machine, self.site.acp_agent()) {
            models::remember(&*self.desk.values, &machine.id, agent, &session).await;
        }
        self.set_mode().await?;
        self.set_options(true).await
    }

    fn can_load(&self) -> bool {
        self.capabilities["loadSession"] == true
    }

    async fn load(&mut self, session_id: &str) -> Result<Result<Value, AcpError>> {
        let mut params = self.session_params().await?;
        params.insert("sessionId".into(), session_id.into());
        self.view.loading = true;
        let loaded = self.call("session/load", params.into(), minutes(15)).await;
        self.view.loading = false;
        Ok(loaded)
    }

    /// Go on in an earlier attempt's session. When that is impossible, false,
    /// with a connection a new session can be opened on.
    async fn reload(&mut self, session_id: &str) -> Result<bool> {
        if !self.can_load() {
            self.note("the agent cannot reload its earlier session (no loadSession); starting a new one").await;
            return Ok(false);
        }
        if let Err(error) = self.load(session_id).await? {
            self.note(format!("earlier session could not be reloaded ({error}); starting a new one")).await;
            if !matches!(error, AcpError::Method { .. }) {
                // The connection may be out of step.
                if let Some(link) = self.link.take() {
                    link.shut_down().await;
                }
                self.connect().await?;
            }
            return Ok(false);
        }
        self.session_id = session_id.to_owned();
        self.set_mode().await?;
        self.set_options(false).await?;
        self.note(format!("▶ resumed the session of the earlier attempt ({session_id})")).await;
        Ok(true)
    }

    /// Make sure of a live connection to the session after a pause.
    async fn reconnect(&mut self) -> Result<()> {
        match &self.link {
            Some(link) if link.connection.lost().is_none() => return Ok(()),
            _ => {}
        }
        if let Some(link) = self.link.take() {
            link.connection.close().await;
        }
        self.connect().await?;
        if !self.can_load() {
            return Err(self
                .job
                .error("the agent's connection was lost and it cannot reload its session (no loadSession)"));
        }
        let session_id = self.session_id.clone();
        self.load(&session_id).await?.map_err(|e| self.failed(e))?;
        self.set_mode().await?;
        self.set_options(false).await
    }

    /// `agent_input.acp_session_mode`. An agent that is not in the mode its
    /// definition asks for must not work.
    async fn set_mode(&mut self) -> Result<()> {
        let Some(mode) = self.job.input("acp_session_mode").and_then(Value::as_str) else { return Ok(()) };
        let params = json!({ "sessionId": self.session_id, "modeId": mode });
        self.call("session/set_mode", params, minutes(2)).await.map(drop).map_err(|error| {
            self.job
                .error(format!("the agent could not be put in mode '{mode}' (agent_input.acp_session_mode): {error}"))
        })
    }

    /// `agent_input.acp_config_options`. A refused option fails a new session
    /// (`strict`); one that is mid-task goes on as it was.
    async fn set_options(&mut self, strict: bool) -> Result<()> {
        let options = self.job.input("acp_config_options").and_then(Value::as_object);
        for (id, value) in options.into_iter().flatten().filter(|(id, v)| !id.is_empty() && !v.is_null()) {
            let params = json!({ "sessionId": self.session_id, "configId": id, "value": value });
            let Err(error) = self.call("session/set_config_option", params, minutes(2)).await else { continue };
            let shown = value.as_str().map_or_else(|| value.to_string(), |v| format!("'{v}'"));
            if strict {
                return Err(self.job.error(format!(
                    "the agent refused session option {id}={shown} (agent_input.acp_config_options): {error}"
                )));
            }
            self.note(format!("session option {id}={shown} not applied: {error}")).await;
        }
        Ok(())
    }

    /// Start a turn; stored first, so that a restarted carrier finds it.
    async fn prompt(&mut self, text: String) -> Result<Reply> {
        let Some(link) = &self.link else { return Err(self.failed(AcpError::Lost("not connected".into()))) };
        let prompt_id = link.connection.next_id();
        let session = AgentSession {
            agent_url: self.address.agent_url.clone(),
            runner_id: self.machine.as_ref().map(|m| m.id.clone()),
            acp_agent: self.site.acp_agent().map(str::to_owned),
            connection_id: link.connection.connection_id(),
            session_id: self.session_id.clone(),
            prompt_id: Some(prompt_id),
            next_id: prompt_id + 1,
            workspace_uri: self.view.files.uri.clone(),
            cwd: self.cwd.clone(),
        };
        self.desk.update(self.job, |record| record.acp = Some(session.clone())).await?;
        let mut prompt = vec![json!({ "type": "text", "text": text })];
        prompt.append(&mut self.pictures);
        let params = json!({ "sessionId": self.session_id, "prompt": prompt });
        Ok(link.connection.start("session/prompt", params).1)
    }

    // ─── stopping ───────────────────────────────────────────────────────

    async fn checkpoint_now(&self) -> Checkpoint {
        let earlier = self.job.checkpoint.clone().unwrap_or_default();
        let (recent, plan) = self.view.notes.recent().await;
        Checkpoint {
            agent_id: Some(self.job.task.agent.id.clone()),
            task_key: Some(self.job.options.task_id.clone()),
            runner_id: self.machine.as_ref().map(|m| m.id.clone()),
            acp_agent: self.site.acp_agent().map(str::to_owned),
            session_id: Some(self.session_id.clone()).filter(|s| !s.is_empty()),
            cwd: self.cwd.clone(),
            workspace_run_id: earlier.workspace_run_id.or_else(|| Some(self.job.task.run_id.clone())),
            workspace_uri: self.view.files.uri.clone(),
            plan: plan.or(earlier.plan),
            recent,
            limited_at: None,
            questions: Vec::new(),
        }
    }

    /// End the attempt with a question; the next one has the answer.
    async fn ask(&mut self, question: String) -> Result<Launched> {
        self.view.turn.interrupted(&self.view.notes).await;
        self.note("⏸ waiting for an answer").await;
        let questions = vec![question];
        let checkpoint = Checkpoint { questions: questions.clone(), ..self.checkpoint_now().await };
        self.desk
            .update(self.job, |record| {
                record.status = TaskStatus::Limited;
                record.acp = None;
            })
            .await?;
        Ok(Launched::Question { questions, resume_from: json!(checkpoint) })
    }

    /// Wait out a transient limit in the session, without occupying the
    /// runtime. A spent account ends the attempt with [`Error::Exhausted`].
    async fn wait_out(&mut self, limit: PromptLimit, slot: &mut Slot) -> Result<()> {
        // What it said before the limit is not the answer.
        self.view.turn.interrupted(&self.view.notes).await;
        self.transient += 1;
        if matches!(limit, PromptLimit::Spent { .. }) || self.transient > TRANSIENT_RETRIES {
            return Err(self.give_up(limit).await);
        }
        let delay = (60 << (self.transient - 1)).min(900);
        self.note(format!("⏸ provider overloaded or rate limited — retrying in {delay}s: {}", limit.message())).await;
        self.view.notes.flush().await;
        slot.release().await;
        tokio::time::sleep(Duration::from_secs(delay)).await;
        slot.acquire().await?;
        self.note("▶ resuming").await;
        Ok(())
    }

    async fn give_up(&mut self, limit: PromptLimit) -> Error {
        let now = Utc::now();
        let limit = limit.into_usage_limit(now, &self.desk.limits);
        let words = match limit.kind {
            LimitKind::UsageLimit => "usage limit reached",
            LimitKind::RateLimited => "rate limited",
            LimitKind::CreditsExhausted => "account out of credits",
        };
        self.site.set_limit(Some(AgentLimit::of(&limit, now))).await;
        self.note(format!("⏸ {words}: {}", limit.message)).await;
        let checkpoint = Checkpoint { limited_at: Some(now.to_rfc3339()), ..self.checkpoint_now().await };
        self.view.notes.set(live::QUOTA_CHECKPOINT, Some(json!(checkpoint))).await;
        limit.into_error()
    }

    async fn finish(&mut self, said: Said) -> Result<Launched> {
        let text = if said.text.is_empty() { "(no output)".to_owned() } else { said.text };
        let files = &self.view.files;
        let uploaded = files.uri.clone().filter(|_| files.uploaded);
        let stop =
            Some(said.stop_reason).filter(|s| matches!(s.as_str(), "max_tokens" | "max_turn_requests" | "refusal"));
        let mut raw = Object::from_iter([("result".to_owned(), json!(text))]);
        let optional = [
            ("token_usage", said.usage.clone()),
            ("meta_token_usage", said.meta_usage),
            ("workspace_s3_path", said.workspace_path.or(uploaded).map(Value::from)),
            ("workspace", files.report()),
            ("stop_reason", stop.map(Value::from)),
        ];
        raw.extend(optional.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?))));
        self.desk
            .update(self.job, |record| {
                record.status = TaskStatus::Finished;
                record.acp = None;
                record.outputs = vec![json!({ "type": "final", "content": raw })];
            })
            .await?;
        if self.checkpoint.is_some() {
            // A later visit must not take it for an interrupted one.
            self.view.notes.set(live::QUOTA_CHECKPOINT, None).await;
        }
        let count = |key: &str| said.usage.as_ref().and_then(|u| u[key].as_u64()).unwrap_or_default();
        let usage =
            Usage { input_tokens: count("input_tokens"), output_tokens: count("output_tokens"), ..Usage::default() };
        Ok(Launched::Finished(AgentOutput { text, fields: raw, usage, workspace: None }))
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
