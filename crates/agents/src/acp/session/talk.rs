//! A session a person talks with: opened like that of a step, then followed
//! update by update instead of to the end of a task.

use std::collections::VecDeque;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::*;
use crate::acp::connection::{Arrived, Connection, Event, Events};
use crate::acp::transport::{Dial, DialError, Resumption};
use crate::runners::RunnerHub;

/// The quota of an account is stored at most this often.
const STORE_QUOTA_EVERY: Duration = Duration::from_secs(60);

/// How long something may take to get on its way while the machine is away.
/// Whoever waits does not see meanwhile that the person ends the turn.
const SEND_WITHIN: Duration = Duration::from_secs(10);

/// How to find the session again, for a later process or agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TalkPlace {
    pub runner_id: String,
    pub acp_agent: Option<String>,
    pub cwd: String,
    pub session_id: String,
    pub connection_id: Option<String>,
    /// The id the next prompt gets.
    pub next_id: i64,
    /// Of the grants the agent has.
    pub scope: String,
    /// The session option that chooses the model.
    pub model_option: Option<String>,
    pub model: Option<String>,
    /// Which definition the agent was started with.
    #[serde(default)]
    pub definition: String,
}

/// What the agent said, with the number of its frame on the connection.
#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    pub frame: u64,
    pub said: Said,
}

/// Nothing of it is masked.
#[derive(Debug, Clone, PartialEq)]
pub enum Said {
    /// `update` of a `session/update`.
    Update(Value),
    /// A `session/request_permission` the agent's policy leaves to a person:
    /// its id for [`Talk::answer`] and its parameters.
    Ask {
        id: Value,
        params: Value,
    },
    Notice(String),
    Ended(Ended),
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// With the agent's stop reason.
    Done(String),
    /// The account is out of quota.
    Exhausted(String),
    Failed(String),
}

/// Kept with the machine; repeating it does no harm.
enum Report {
    Quota,
    Limit(Option<AgentLimit>),
}

/// What a [`Talk`] is about.
pub(crate) struct Subject {
    pub desk: Desk,
    pub hub: Arc<RunnerHub>,
    pub runner: Runner,
    pub place: TalkPlace,
    pub permissions: PermissionPolicy,
}

/// See the module documentation. Dropping it leaves the agent at work.
pub struct Talk {
    connection: Connection,
    events: Events,
    about: Subject,
    /// Put before the first message of an agent that reads its instructions
    /// nowhere else.
    role: String,
    /// Frames that came before those to be followed.
    received: u64,
    heard: VecDeque<Heard>,
    reports: VecDeque<Report>,
    meters: Meters,
    quota_stored: Option<Instant>,
    /// What the agent last said about its limit, which explains a failure.
    rate_limit: Option<Value>,
    is_prompted: bool,
    /// Answers given in this turn. They are on their way even if that took
    /// too long to wait for.
    answered: Vec<(Value, Option<String>)>,
    /// Its process ended. The proxy keeps the connection all the same, and
    /// answers whatever is asked over it with an error.
    has_exited: bool,
}

impl Session<'_> {
    /// Open a session, or the one of `earlier`, and what the person should
    /// know about that. `definition` names the one the agent has now.
    pub(crate) async fn talk(
        mut self,
        hub: Arc<RunnerHub>,
        earlier: Option<&TalkPlace>,
        definition: String,
    ) -> Result<(Talk, Vec<String>)> {
        let is_resumed = match self.prepare_talk(earlier).await {
            Ok(is_resumed) => is_resumed,
            Err(error) => {
                if let Some(link) = self.link.take() {
                    link.shut_down().await;
                }
                revoke(self.desk, &self.job.options.task_id).await;
                return Err(error);
            }
        };
        let notes = if is_resumed { Vec::new() } else { self.view.notes.recent().await.0 };
        // The history of the session has the role, but maybe an older one.
        let is_told = is_resumed && earlier.is_some_and(|place| place.definition == definition);
        let role = if is_told { String::new() } else { self.with_role(String::new()) };
        let (Some(link), Some(runner)) = (self.link.take(), self.machine.take()) else {
            return Err(Error::internal("a chat session has no connection to a machine"));
        };
        let (connection, events) = link.into_parts();
        let place = TalkPlace {
            runner_id: runner.id.clone(),
            acp_agent: self.site.acp_agent().map(str::to_owned),
            cwd: self.cwd.take().unwrap_or_default(),
            session_id: self.session_id,
            connection_id: connection.connection_id(),
            next_id: connection.next_id(),
            scope: self.job.options.task_id.clone(),
            model_option: self.model_option,
            model: self.job.input("model").and_then(Value::as_str).map(str::to_owned),
            definition,
        };
        let about = Subject { desk: self.desk.clone(), hub, runner, place, permissions: self.view.permissions };
        let received = connection.received();
        Ok((Talk::new((connection, events), about, role, received), notes))
    }

    /// True when it goes on in the session of `earlier`.
    async fn prepare_talk(&mut self, earlier: Option<&TalkPlace>) -> Result<bool> {
        let configured = self.job.input("acp_cwd").and_then(Value::as_str).map(str::to_owned);
        let dir = match earlier.map(|place| place.cwd.clone()).or(configured) {
            Some(dir) => dir,
            None => files::session_dir(self.machine.as_ref(), &self.job.task.run_id).map_err(|e| self.job.error(e))?,
        };
        self.cwd = Some(dir);
        self.connect().await?;
        self.take_grants().await?;
        if let Some(place) = earlier {
            if self.reload(&place.session_id).await? {
                return Ok(true);
            }
        }
        self.create().await?;
        Ok(false)
    }
}

/// The agent is gone, and with it the need for its grants.
pub(crate) async fn revoke(desk: &Desk, scope: &str) {
    if let Err(error) = desk.grants.revoke_scope(scope).await {
        tracing::warn!(scope, %error, "could not revoke the grants of a chat session");
    }
}

impl Talk {
    fn new((connection, events): (Connection, Events), about: Subject, role: String, received: u64) -> Self {
        Self {
            connection,
            events,
            about,
            role,
            received,
            heard: VecDeque::new(),
            reports: VecDeque::new(),
            meters: Meters::default(),
            quota_stored: None,
            rate_limit: None,
            is_prompted: false,
            answered: Vec::new(),
            has_exited: false,
        }
    }

    /// Take up the connection another process left after `last_seq` frames,
    /// while the prompt it sent at the place may still be answered.
    pub(crate) async fn resume(dial: Arc<dyn Dial>, about: Subject, last_seq: u64) -> Result<Self, DialError> {
        let Some(connection_id) = about.place.connection_id.clone() else {
            return Err(DialError::Lost("the connection has no name".into()));
        };
        let from = Resumption { connection_id, last_seq };
        let parts = Connection::resume(dial, from, about.place.next_id).await?;
        Ok(Self { is_prompted: true, ..Self::new(parts, about, String::new(), last_seq) })
    }

    /// The proxy's id of the connection, and how many frames opening it took.
    pub fn connection(&self) -> (String, u64) {
        (self.about.place.connection_id.clone().unwrap_or_default(), self.received)
    }

    /// Where the next prompt is sent, for [`crate::conversations`].
    pub fn place(&self) -> Value {
        json!(TalkPlace { next_id: self.connection.next_id(), ..self.about.place.clone() })
    }

    /// Switch to `model` unless the agent has it already.
    pub async fn set_model(&mut self, model: &str) -> Result<()> {
        let place = &self.about.place;
        if place.model.as_deref() == Some(model) {
            return Ok(());
        }
        let option = place.model_option.as_deref().unwrap_or("model");
        let params = json!({ "sessionId": place.session_id, "configId": option, "value": model });
        let (connection, events) = (&self.connection, &mut self.events);
        let mut meanwhile = Vec::new();
        let answer = {
            let answer = connection.request("session/set_config_option", params, Duration::from_secs(30));
            tokio::pin!(answer);
            loop {
                tokio::select! {
                    biased;
                    Some(arrived) = events.recv() => meanwhile.push(arrived),
                    answer = &mut answer => break answer,
                }
            }
        };
        meanwhile.into_iter().for_each(|arrived| self.take(arrived));
        answer.map_err(|error| match error {
            AcpError::Method { .. } => Error::Upstream(format!("the agent refused the model '{model}': {error}")),
            // No answer is no refusal: the machine may be back soon.
            _ => error.into(),
        })?;
        self.about.place.model = Some(model.to_owned());
        Ok(())
    }

    /// Begin a turn; [`Said::Ended`] ends it.
    pub async fn prompt(&mut self, text: &str) -> Result<()> {
        let text = format!("{}{text}", std::mem::take(&mut self.role));
        let prompt = json!([{ "type": "text", "text": text }]);
        let params = json!({ "sessionId": self.about.place.session_id, "prompt": prompt });
        self.is_prompted = true;
        self.connection.follow("session/prompt", params);
        self.sent().await
    }

    /// Ask the agent to end the turn, as soon as it can be reached.
    pub fn interrupt(&self) {
        self.connection.notify("session/cancel", json!({ "sessionId": self.about.place.session_id }));
    }

    async fn sent(&self) -> Result<()> {
        let late = |_| Error::Unavailable("the machine of the agent does not answer".into());
        Ok(tokio::time::timeout(SEND_WITHIN, self.connection.flushed()).await.map_err(late)??)
    }

    /// Answer [`Said::Ask`] with the id of an option, or call it off. After an
    /// error it is not known to have arrived: repeat it.
    pub async fn answer(&mut self, id: &Value, option: Option<&str>) -> Result<()> {
        let answer = (id.clone(), option.map(str::to_owned));
        if self.answered.contains(&answer) {
            return self.sent().await;
        }
        let outcome = match option {
            Some(option) => json!({ "outcome": "selected", "optionId": option }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.connection.respond(id.clone(), Ok(json!({ "outcome": outcome })));
        self.answered.push(answer);
        self.sent().await
    }

    /// What the agent says next; `None` when the connection or the agent is
    /// gone. Nothing is lost when the future is dropped.
    pub async fn next(&mut self) -> Option<Heard> {
        loop {
            while let Some(report) = self.reports.front() {
                self.store(report).await;
                self.reports.pop_front();
            }
            if let Some(heard) = self.heard.pop_front() {
                return Some(heard);
            }
            if self.has_exited && !self.is_prompted {
                return None;
            }
            let arrived = self.events.recv().await?;
            self.take(arrived);
        }
    }

    /// End the agent.
    pub async fn close(self) {
        let Self { connection, events, about, .. } = self;
        // What it still says must not hold up the end.
        drop(events);
        // First: the machine may be away, and then its end takes a while.
        revoke(&about.desk, &about.place.scope).await;
        connection.shut_down().await;
    }

    fn take(&mut self, Arrived { frame, event }: Arrived) {
        let said = match event {
            Event::Answer { result, .. } => Said::Ended(self.ended(result)),
            Event::Notification { method, mut params } => match method.as_str() {
                "session/update" => {
                    let update = params["update"].take();
                    let limit = &update["_meta"]["_claude/rateLimit"];
                    if limit.is_object() {
                        self.meters.claude_event(limit, Utc::now());
                        self.rate_limit = Some(limit.clone());
                        self.report_quota(false);
                    }
                    Said::Update(update)
                }
                "quota/status_update" => {
                    self.meters.snapshot(&params, Utc::now());
                    return self.report_quota(false);
                }
                "_proxy/agent_exited" => {
                    self.has_exited = true;
                    Said::Notice(format!("The agent exited (code {}).", params["code"]))
                }
                _ => return,
            },
            Event::Request { id, method, params } => match method.as_str() {
                "session/request_permission" => match self.about.permissions.refuse(&params) {
                    Some((answer, title)) => {
                        self.connection.respond(id, Ok(answer));
                        Said::Notice(format!("The policy of this agent refused: {title}"))
                    }
                    None if params["options"].as_array().is_none_or(Vec::is_empty) => {
                        self.connection.respond(id, Ok(json!({ "outcome": { "outcome": "cancelled" } })));
                        Said::Notice("The agent asked for a permission without any option to choose.".into())
                    }
                    None => Said::Ask { id, params },
                },
                other => return self.connection.respond(id, Err(AcpError::unknown_method(other))),
            },
        };
        self.heard.push_back(Heard { frame, said });
    }

    fn ended(&mut self, result: Result<Value, AcpError>) -> Ended {
        self.is_prompted = false;
        self.answered.clear();
        self.report_quota(true);
        let error = match result {
            Ok(result) => {
                // It answered: whatever limit it had is over.
                self.reports.push_back(Report::Limit(None));
                return Ended::Done(result["stopReason"].as_str().unwrap_or("end_turn").to_owned());
            }
            Err(error) => error,
        };
        let Subject { place, runner, desk, .. } = &self.about;
        if login::is_refused(&error) {
            let agent = place.acp_agent.as_deref().unwrap_or("the agent");
            return Ended::Failed(login::signed_out(agent, runner.title()));
        }
        let AcpError::Method { message, data, .. } = &error else { return Ended::Failed(error.to_string()) };
        let now = Utc::now();
        match classify_prompt_error(message, data, self.rate_limit.as_ref(), runner.tz.as_deref(), now) {
            Some(limit @ PromptLimit::Spent { .. }) => {
                let limit = limit.into_usage_limit(now, &desk.limits);
                self.reports.push_back(Report::Limit(Some(AgentLimit::of(&limit, now))));
                Ended::Exhausted(limit.message)
            }
            Some(limit) => Ended::Failed(format!("The provider is overloaded or limits the rate: {}", limit.message())),
            None => Ended::Failed(error.to_string()),
        }
    }

    fn report_quota(&mut self, now: bool) {
        let is_due = now || self.quota_stored.is_none_or(|at| at.elapsed() >= STORE_QUOTA_EVERY);
        if is_due && !self.meters.list().is_empty() {
            self.quota_stored = Some(Instant::now());
            self.reports.push_back(Report::Quota);
        }
    }

    async fn store(&self, report: &Report) {
        let Subject { hub, place, .. } = &self.about;
        let (runner, Some(agent)) = (&place.runner_id, &place.acp_agent) else { return };
        let stored = match report {
            Report::Quota => hub.set_quota(runner, agent, self.meters.list()).await,
            Report::Limit(limit) => hub.set_limit(runner, agent, limit.clone()).await,
        };
        if let Err(error) = stored {
            tracing::warn!(runner, agent, %error, "could not store the quota of an agent");
        }
    }
}
