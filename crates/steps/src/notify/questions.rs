use std::collections::BTreeMap;

use carrier_core::ports::{ChatAddon, Messaging, Suspension, NOT_SENT};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::jws::{encode, sha256};
use carrier_net::mask::{mask_value, masker};

use super::text::{numbered, render_payload, truncate, BLOCK_TEXT_LIMIT};
use super::SuspensionNotifier;
use crate::template;

/// Run state that remembers the thread questions of the run are asked in; the
/// chat webhook finds the waiting run by it.
const THREAD: &str = "_slack_ask_context_ts";
/// Leaves room in the message for the solution.
const QUESTION_LIMIT: usize = 1500;
/// Blocks for what is decided. Slack also refuses a message whose blocks are too
/// long together.
const MAX_SECTIONS: usize = 4;
const IS_CUT: &str = ":warning: *This is not all of it.* Open the run in carrier and read the rest before you approve.";
const CHANNEL: &str = "_slack_ask_context_channel";

/// Post questions: with the add-on's own template, into the run's thread, or
/// as a new message that starts one.
pub(super) async fn ask(
    notifier: &SuspensionNotifier,
    at: Suspension<'_>,
    addon: &ChatAddon,
    questions: &[String],
) -> Result<Object> {
    let Some((chat, channel)) = target(notifier, addon) else { return Ok(Object::new()) };
    let listed = numbered(questions);
    if let Some(payload) = filled(&addon.slack_payload) {
        let extra = [("questions", listed.as_str())];
        return post_template(notifier, at, addon, chat, &channel, payload, &extra).await;
    }
    let known = |key: &str| at.state.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
    if let (Some(thread), Some(channel)) = (known(THREAD), known(CHANNEL)) {
        let text = format!("I need a bit more information to proceed:\n\n{listed}");
        chat.post(channel, Some(thread), json!({ "text": text })).await?;
        return Ok(Object::new());
    }
    let hint = match questions.len() {
        1 => "Reply in this thread with your answer.".to_owned(),
        n => format!("Reply in this thread with {n} numbered answers, one per line."),
    };
    let subject = at.state.get("ticket_id").filter(|t| carrier_expr::truthy(t)).map(carrier_expr::python_str);
    let subject = subject.as_deref().unwrap_or(at.run_id);
    let text = format!("*Context needed for `{subject}`*\n\n{listed}\n\n_{hint}_");
    let message = chat.post(&channel, None, json!({ "text": text })).await?;
    Ok(remember(&channel, message))
}

/// Post a dynamic step's open decisions with Approve / Reject buttons.
pub(super) async fn decide(
    notifier: &SuspensionNotifier,
    at: Suspension<'_>,
    addon: &ChatAddon,
    payload: &Object,
) -> Result<Object> {
    let Some((chat, channel)) = target(notifier, addon) else { return Ok(Object::new()) };
    let stuck = stuck_text(payload);
    let plan = stuck.or_else(|| payload.get("plan").map(as_text)).unwrap_or_default();
    if let Some(template) = filled(&addon.slack_payload) {
        post_template(notifier, at, addon, chat, &channel, template, &[("plan", &plan), ("questions", "")]).await?;
        return Ok(Object::new());
    }
    let decisions = payload.get("decisions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let names = decisions.iter().map(|d| [&d["summary"], &d["kind"]].into_iter().map(as_text).find(|t| !t.is_empty()));
    let names: Vec<String> = names.map(Option::unwrap_or_default).collect();
    let text = format!("Decision needed for run {}: {}", at.run_id, names.join("; "));
    let blocks = decision_blocks(notifier, at, payload, &plan, decisions);
    // The request of the run is not from the payload.
    let body = masker().mask_known(json!({ "text": truncate(&text, BLOCK_TEXT_LIMIT), "blocks": blocks }));
    chat.post(&channel, None, body).await?;
    Ok(Object::new())
}

fn remember(channel: &str, message: String) -> Object {
    Object::from_iter([(THREAD.to_owned(), message.into()), (CHANNEL.to_owned(), channel.into())])
}

fn target<'a>(notifier: &'a SuspensionNotifier, addon: &ChatAddon) -> Option<(&'a dyn Messaging, String)> {
    let channel = filled(&addon.slack_channel).or(filled(&notifier.config.approvals_channel))?;
    Some((notifier.chat.as_deref()?, channel.to_owned()))
}

fn filled(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|v| !v.trim().is_empty())
}

/// Post the JSON template an author wrote for the message.
async fn post_template(
    notifier: &SuspensionNotifier,
    at: Suspension<'_>,
    addon: &ChatAddon,
    chat: &dyn Messaging,
    channel: &str,
    template: &str,
    extra: &[(&str, &str)],
) -> Result<Object> {
    let mut context = notifier.context(at);
    context.entry("request").or_insert("".into());
    if let Some(channel) = filled(&addon.slack_channel) {
        context.insert("slack_channel".into(), channel.into());
    }
    for (key, value) in extra {
        context.insert((*key).to_owned(), (*value).into());
    }
    // Rendered after parsing, so a quote in a value cannot break the JSON. A
    // template with escaped braces only becomes JSON once it is rendered.
    let parsed =
        serde_json::from_str::<Value>(template).or_else(|_| serde_json::from_str(&template::text(template, &context)));
    let parsed = parsed.map_err(|e| Error::Invalid(format!("slack_payload is not JSON: {e}")))?;
    let body = mask_value(render_payload(&parsed, &context, notifier.meta_llm.as_ref()).await);
    let channel = body["channel"].as_str().filter(|c| !c.is_empty()).unwrap_or(channel).to_owned();
    let thread = body["thread_ts"].as_str().map(str::to_owned);
    let message = chat.post(&channel, thread.as_deref(), body).await?;
    Ok(remember(&channel, thread.unwrap_or(message)))
}

fn decision_blocks(
    notifier: &SuspensionNotifier,
    at: Suspension<'_>,
    payload: &Object,
    plan: &str,
    decisions: &[Value],
) -> Value {
    let step = payload.get("step_id").and_then(Value::as_str).unwrap_or(at.step_id);
    let mut head = format!("*Decision needed* — step `{step}` of run `{}`", at.run_id);
    let request = at.state.get("request").map(as_text).unwrap_or_default();
    if !request.is_empty() {
        head.push_str(&format!("\n_{}_", truncate(&request, 300)));
    }
    let lines = decisions.iter().flat_map(decision_lines).collect::<Vec<_>>().join("\n");
    let body = [lines.as_str(), plan, "(no details)"].into_iter().find(|text| !text.is_empty()).unwrap_or_default();
    // Before it is split: half a secret would not be recognised.
    let body = as_text(&masker().mask_known(body.into()));
    let mut blocks = vec![section(&truncate(&head, BLOCK_TEXT_LIMIT))];
    blocks.extend(sections(&body));
    if let Some(link) = notifier.run_link(at.run_id) {
        blocks.push(
            json!({ "type": "context", "elements": [{ "type": "mrkdwn", "text": format!("<{link}|Open the run>") }] }),
        );
    }
    let about = format!("{}#{}", at.run_id, request_id(at.token, payload));
    blocks.push(json!({ "type": "actions", "elements": [
        button("approve", yes(payload, decisions), "primary", &about),
        button("reject", "Reject", "danger", &about),
    ] }));
    Value::Array(blocks)
}

fn section(text: &str) -> Value {
    json!({ "type": "section", "text": { "type": "mrkdwn", "text": text } })
}

/// All of `text`, in as many blocks as it takes, or a last one that says that
/// something is missing: nobody is to approve what they were not shown.
fn sections(text: &str) -> Vec<Value> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while !rest.trim().is_empty() {
        if blocks.len() == MAX_SECTIONS {
            blocks.push(section(IS_CUT));
            break;
        }
        let end = rest.char_indices().nth(BLOCK_TEXT_LIMIT).map_or(rest.len(), |(at, _)| at);
        // At the end of a line, unless that leaves most of the block empty.
        let line = rest[..end].rfind('\n').filter(|at| end < rest.len() && *at > end / 2);
        let (block, more) = rest.split_at(line.unwrap_or(end));
        blocks.push(section(block));
        rest = more.trim_start_matches('\n');
    }
    blocks
}

/// Names what a person is asked: the visit of the step, and all they are
/// shown. An answer that names another request is about something else.
pub fn request_id(token: u64, payload: &Object) -> String {
    let shown: BTreeMap<&String, &Value> = payload.iter().filter(|(key, _)| *key != NOT_SENT).collect();
    let digest = sha256(json!([token, sorted(&json!(shown))]).to_string());
    encode(&digest[..12])
}

/// The same for any order of keys: a store may change it.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let fields: BTreeMap<&String, Value> = fields.iter().map(|(key, value)| (key, sorted(value))).collect();
            fields.into_iter().map(|(key, value)| (key.clone(), value)).collect::<Object>().into()
        }
        Value::Array(all) => all.iter().map(sorted).collect(),
        other => other.clone(),
    }
}

/// What the button that agrees says; the same as in the UI.
fn yes(payload: &Object, decisions: &[Value]) -> &'static str {
    let card = Value::Object(payload.clone());
    let solutions: Vec<&Value> = match card["type"].as_str() {
        Some("stuck") => vec![&card["solution"]],
        _ if !decisions.is_empty() && decisions.iter().all(|open| open["kind"] == "stuck") => {
            decisions.iter().map(|open| &open["payload"]["solution"]["solution"]).collect()
        }
        _ => return "Approve",
    };
    if solutions.iter().all(|solution| !as_text(solution).is_empty()) {
        "Apply"
    } else {
        "Try again"
    }
}

/// A chat button; the callback route tells buttons apart by `action`.
pub fn button(action: &str, label: &str, style: &str, value: &str) -> Value {
    json!({
        "type": "button", "action_id": action, "value": value, "style": style,
        "text": { "type": "plain_text", "text": label },
    })
}

/// One line per decision and per action it proposes.
fn decision_lines(decision: &Value) -> Vec<String> {
    let kind = decision["kind"].as_str().unwrap_or("decision");
    let mut lines = vec![format!("*[{kind}]* {}", as_text(&decision["summary"])).trim_end().to_owned()];
    let body = &decision["payload"];
    let question = as_text(&body["question"]);
    if !question.is_empty() {
        lines.push(format!("> {question}"));
    }
    lines.extend(solution_lines(&body["solution"]));
    for action in body["actions"].as_array().into_iter().flatten() {
        let text = as_text(&action["text"]);
        match action["kind"].as_str().unwrap_or_default() {
            "add_jobs" => lines.extend(action["jobs"].as_array().into_iter().flatten().map(job_line)),
            kind @ ("rewind" | "remove") => {
                let line = format!("• {kind} {}: {text}", names(&action["job_ids"]));
                lines.push(line.trim_end_matches([':', ' ']).to_owned());
            }
            "update_job" => {
                let changes = action["changes"].as_object();
                let mut changed: Vec<&str> = changes.into_iter().flat_map(|c| c.keys().map(String::as_str)).collect();
                changed.sort_unstable();
                lines.push(format!("• update `{}`: {}", as_text(&action["job_id"]), changed.join(", ")));
            }
            kind @ ("ask_human" | "finish" | "fail") => lines.push(format!("• {kind}: {text}")),
            _ => {}
        }
    }
    lines
}

/// A request to agree to a solution, of a `human_approval` step.
fn stuck_text(payload: &Object) -> Option<String> {
    if payload.get("type")?.as_str()? != "stuck" {
        return None;
    }
    let question = payload.get("question").map(as_text).unwrap_or_default();
    let mut lines = Vec::new();
    // Shown in the UI: a diff cut short would look like all of it. First,
    // because the end of a long text can be missing.
    if payload.get("diff").is_some_and(|diff| !as_text(diff).is_empty()) {
        lines.push("_Open the run to see the exact change before you approve it._".into());
    }
    lines.push(truncate(&question, QUESTION_LIMIT));
    lines.extend(solution_lines(&Value::Object(payload.clone())));
    Some(lines.join("\n"))
}

fn solution_lines(solution: &Value) -> Vec<String> {
    let named = [("do_first", "Do this first"), ("solution", "Proposed solution"), ("then", "After you approve")];
    let line = |(key, label): (&str, &str)| {
        let text = as_text(&solution[key]);
        (!text.is_empty()).then(|| format!("*{label}:* {text}"))
    };
    named.into_iter().filter_map(line).collect()
}

fn job_line(job: &Value) -> String {
    let title = Some(as_text(&job["title"])).filter(|t| !t.is_empty());
    let title = title.unwrap_or_else(|| as_text(&job["prompt"]).chars().take(120).collect());
    let after = match names(&job["depends_on"]) {
        deps if deps.is_empty() => String::new(),
        deps => format!(" (after {deps})"),
    };
    let field = |name: &str| as_text(&job[name]);
    format!("• `{}` {} → *{}*: {title}{after}", field("id"), field("category"), field("agent_id"))
}

fn names(list: &Value) -> String {
    list.as_array().into_iter().flatten().map(as_text).collect::<Vec<_>>().join(", ")
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
