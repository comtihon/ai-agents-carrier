//! What Slack sends to carrier: button clicks and thread replies.

use std::collections::BTreeMap;

use carrier_core::{json, Error, Result, Value};
use url::form_urlencoded;

use crate::shared::json::{first_text, text};
use crate::shared::signature;

/// Checks and reads requests from Slack.
pub struct SlackInbound {
    signing_secret: String,
    /// Whether carrier writes to Slack itself.
    has_bot: bool,
}

/// What a button asks for. Its value is a run id, or a case id for `Case*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickAction {
    /// Approve a run.
    Approve,
    /// Reject a run.
    Reject,
    /// Approve a data-source case.
    CaseApprove,
    /// Reject a data-source case.
    CaseReject,
    /// Cancel a case approved without a person.
    CaseVeto,
}

impl ClickAction {
    fn parse(id: &str) -> Option<Self> {
        Some(match id {
            "approve" => Self::Approve,
            "reject" => Self::Reject,
            "ds_approval_approve" => Self::CaseApprove,
            "ds_approval_reject" => Self::CaseReject,
            "ds_approval_veto" => Self::CaseVeto,
            _ => return None,
        })
    }
}

/// A click on one of carrier's buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Click {
    /// What for.
    pub action: ClickAction,
    /// Run id or case id.
    pub target: String,
    /// Which request of the run the message showed.
    pub request: Option<String>,
    /// Who clicked: display name and Slack id.
    pub user_name: String,
    /// Slack id of who clicked.
    pub user_id: String,
    /// Where the message with the button is.
    pub channel: String,
    /// The message with the button.
    pub message_ts: String,
}

impl Click {
    /// What replaces the buttons and is posted into the thread.
    pub fn notice(&self) -> String {
        let user = &self.user_name;
        match self.action {
            ClickAction::Approve => format!("✅ Approved by {user}"),
            ClickAction::Reject => format!("🚫 Rejected by {user}"),
            ClickAction::CaseApprove => format!("✅ Deletion approved by {user}"),
            ClickAction::CaseReject => format!("🚫 Deletion rejected by {user}"),
            ClickAction::CaseVeto => format!("🛑 Cancelled by {user}"),
        }
    }

    /// The answer to Slack, which removes the buttons.
    pub fn response(&self) -> Value {
        let notice = self.notice();
        json!({
            "replace_original": true,
            "text": notice,
            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": notice}}],
        })
    }
}

/// An event of the Events API that carrier reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlackEvent {
    /// Slack checks the URL: answer `{"challenge": …}`.
    Challenge(String),
    /// Somebody replied in a thread.
    Reply {
        /// The message that started the thread.
        thread_ts: String,
        /// The reply.
        text: String,
    },
    /// Nothing to do: answer `{}`.
    Ignored,
}

impl SlackInbound {
    /// `signing_secret` is `SLACK_SIGNING_SECRET`, `has_bot` whether there is a
    /// `SLACK_BOT_TOKEN`.
    ///
    /// Without a secret nothing tells a request of Slack from anybody else's,
    /// and only what a deployment may depend on is accepted: with a bot, what
    /// is said about the bot's own messages. Without one the only buttons are
    /// those a workflow sent through a webhook of Slack; they name a run, and
    /// do what the open link to that run does, too.
    pub fn new(signing_secret: impl Into<String>, has_bot: bool) -> Self {
        let signing_secret = signing_secret.into();
        if signing_secret.is_empty() && has_bot {
            tracing::error!(
                "SLACK_SIGNING_SECRET is not set: anybody who reaches the Slack callbacks can approve, reject and \
                 answer in the name of any Slack user. Set it to the signing secret of the Slack app"
            );
        }
        Self { signing_secret, has_bot }
    }

    /// Whether a request that passed [`Self::verify`] is known to be Slack's.
    pub fn is_signed(&self) -> bool {
        !self.signing_secret.is_empty()
    }

    /// Refuse what cannot come from Slack because carrier never wrote there.
    fn expect_bot(&self) -> Result<()> {
        if self.has_bot || !self.signing_secret.is_empty() {
            return Ok(());
        }
        Err(Error::Forbidden("Slack is not configured on this carrier: set SLACK_SIGNING_SECRET".into()))
    }

    /// Check `X-Slack-Request-Timestamp` and `X-Slack-Signature`; `now` is the
    /// Unix time.
    pub fn verify(&self, body: &[u8], timestamp: Option<&str>, signature: Option<&str>, now: i64) -> Result<()> {
        if self.signing_secret.is_empty() {
            return Ok(());
        }
        let timestamp = timestamp.unwrap_or_default();
        let signed = [b"v0:", timestamp.as_bytes(), b":", body].concat();
        let digest = signature.and_then(|s| s.strip_prefix("v0="));
        let valid = signature::is_recent(timestamp, now)
            && digest.is_some_and(|digest| signature::valid(&self.signing_secret, &signed, digest));
        valid.then_some(()).ok_or_else(|| Error::Forbidden("Invalid Slack signature".into()))
    }

    /// The click in a body of `POST /callbacks/slack/interactive`; `None` when
    /// it is not about a button of carrier.
    pub fn click(&self, body: &[u8]) -> Result<Option<Click>> {
        let payload = form_urlencoded::parse(body).find(|(name, _)| name == "payload").map(|(_, value)| value);
        let payload: Value = payload
            .and_then(|p| serde_json::from_str(&p).ok())
            .ok_or_else(|| Error::BadRequest("Invalid payload".into()))?;
        let button = &payload["actions"][0];
        if !button.is_object() {
            return Ok(None);
        }
        let value = text(&button["value"]);
        let (target, request) = match value.split_once('#') {
            Some((target, request)) => (target.to_owned(), Some(request.to_owned())),
            None => (value, None),
        };
        if target.is_empty() {
            return Err(Error::BadRequest("Missing run/case id in action value".into()));
        }
        let id = text(&button["action_id"]);
        let Some(action) = ClickAction::parse(&id) else {
            tracing::warn!(action = id, "unknown Slack button");
            return Ok(None);
        };
        if !matches!(action, ClickAction::Approve | ClickAction::Reject) {
            self.expect_bot()?;
        }
        Ok(Some(Click {
            action,
            target,
            request,
            user_name: first_text([&payload["user"]["name"], &json!("someone")]),
            user_id: text(&payload["user"]["id"]),
            channel: text(&payload["channel"]["id"]),
            message_ts: first_text([&payload["message"]["ts"], &payload["container"]["message_ts"]]),
        }))
    }

    /// The event in a body of `POST /callbacks/slack/events`. Messages of bots,
    /// edits and messages outside threads are ignored.
    pub fn event(&self, body: &[u8]) -> Result<SlackEvent> {
        self.expect_bot()?;
        let data: Value = serde_json::from_slice(body).map_err(|_| Error::BadRequest("Invalid JSON".into()))?;
        if data["type"] == "url_verification" {
            return Ok(SlackEvent::Challenge(text(&data["challenge"])));
        }
        let event = &data["event"];
        let from_person = data["type"] == "event_callback"
            && event["type"] == "message"
            && first_text([&event["subtype"], &event["bot_id"]]).is_empty();
        let thread_ts = text(&event["thread_ts"]);
        if !from_person || thread_ts.is_empty() || event["thread_ts"] == event["ts"] {
            return Ok(SlackEvent::Ignored);
        }
        Ok(SlackEvent::Reply { thread_ts, text: text(&event["text"]).trim().to_owned() })
    }
}

/// `1. answer` → (0, `answer`).
fn numbered(line: &str) -> Option<(usize, &str)> {
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, rest) = line.split_at(digits);
    let rest = rest.strip_prefix(['.', ')'])?;
    Some((number.parse::<usize>().ok()?.checked_sub(1)?, rest.trim_start()))
}

/// Split a reply into answers to `questions` questions, keyed `"0"`, `"1"`, …:
/// by number if any line has one, else line by line.
pub fn parse_answers(reply: &str, questions: usize) -> BTreeMap<String, String> {
    let lines: Vec<&str> = reply.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut answers = vec![""; questions.max(1)];
    let by_number: Vec<_> = lines.iter().filter_map(|line| numbered(line)).collect();
    let by_line = || lines.iter().copied().enumerate().collect();
    for (index, answer) in if by_number.is_empty() { by_line() } else { by_number } {
        if let Some(slot) = answers.get_mut(index) {
            *slot = answer;
        }
    }
    answers.into_iter().enumerate().map(|(index, answer)| (index.to_string(), answer.to_owned())).collect()
}
