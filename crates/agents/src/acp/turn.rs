//! Follows the updates of a prompt turn: what the agent said, which tools it
//! runs, what it used.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Object, Value};

use super::summary;
use crate::progress::Notes;
use crate::text::clip;
use crate::tokens::Tokens;

#[derive(Default)]
struct Call {
    title: String,
    /// The progress line with its input was written (it may come later than
    /// the call).
    detailed: bool,
    label: String,
}

/// The state of the turn in progress.
#[derive(Default)]
pub struct Turn {
    /// Said since the last tool call: the answer, when the turn ends here.
    tail: String,
    text: String,
    calls: BTreeMap<String, Call>,
    /// The last `_claude/rateLimit` the adapter reported.
    pub rate_limit: Option<Value>,
}

/// What a finished turn produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Said {
    pub text: String,
    pub stop_reason: String,
    pub usage: Option<Value>,
    pub meta_usage: Option<Value>,
    pub workspace_path: Option<String>,
}

fn tool_line(title: &str, input: Option<String>) -> String {
    input.map_or_else(|| format!("🔧 {title}"), |input| format!("🔧 {title}: {input}"))
}

impl Turn {
    /// A `session/update`.
    pub async fn update(&mut self, update: &Value, notes: &Notes) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" if update["content"]["type"] == "text" => {
                let text = update["content"]["text"].as_str().unwrap_or_default();
                self.tail.push_str(text);
                self.text.push_str(text);
            }
            "tool_call" => {
                self.flush_text(notes).await;
                self.begin_call(update, notes).await;
            }
            "tool_call_update" => self.update_call(update, notes).await,
            "plan" => {
                let entries = update["entries"].as_array().into_iter().flatten();
                let line = |e: &Value| {
                    let field = |k: &str| e[k].as_str().unwrap_or_default().to_owned();
                    format!("- [{}] {}", field("status"), field("content"))
                };
                let lines: Vec<String> = entries.map(line).collect();
                if !lines.is_empty() {
                    notes.add(format!("plan:\n{}", lines.join("\n"))).await;
                }
            }
            "usage_update" => {
                let usage = json!({ "used": update["used"], "size": update["size"], "cost": update["cost"] });
                notes.show(carrier_core::live::LIVE_CONTEXT_USAGE, true, usage).await;
                let limit = &update["_meta"]["_claude/rateLimit"];
                if limit.is_object() {
                    self.rate_limit = Some(limit.clone());
                }
            }
            _ => return,
        }
        notes.flush_soon().await;
    }

    async fn begin_call(&mut self, update: &Value, notes: &Notes) {
        let text = |key: &str| update[key].as_str().filter(|s| !s.is_empty());
        let raw_title = text("title").or(text("kind")).unwrap_or("tool");
        let title = summary::title(raw_title);
        let input = summary::input(text("kind"), &update["rawInput"], raw_title);
        notes.add(tool_line(&title, input.clone())).await;
        let server = update["_meta"]["carrier"]["mcp_server"].as_str();
        let label = server.or(title.split(' ').next()).unwrap_or_default().to_owned();
        let id = text("toolCallId").unwrap_or_default().to_owned();
        self.calls.insert(id, Call { title, detailed: input.is_some(), label });
        self.show_active(notes).await;
    }

    async fn update_call(&mut self, update: &Value, notes: &Notes) {
        let id = update["toolCallId"].as_str().unwrap_or_default();
        let known = self.calls.contains_key(id);
        let mut call = self.calls.remove(id).unwrap_or_else(|| Call { title: "tool".into(), ..Call::default() });
        let renamed =
            update["title"].as_str().filter(|t| !t.is_empty()).map(summary::title).filter(|t| *t != call.title);
        if let Some(title) = &renamed {
            call.title.clone_from(title);
        }
        if !call.detailed {
            let input = summary::input(update["kind"].as_str(), &update["rawInput"], &call.title);
            if input.is_some() || (known && renamed.is_some()) {
                call.detailed = true;
                notes.add(tool_line(&call.title, input)).await;
            }
        }
        match update["status"].as_str() {
            Some("completed") => {}
            Some("failed") => {
                let error = summary::failure(&update["content"]);
                let error = if error.is_empty() { error } else { format!(" — {error}") };
                notes.add(format!("⚠️ tool failed: {}{error}", call.title)).await;
            }
            _ if known => {
                self.calls.insert(id.to_owned(), call);
            }
            _ => {}
        }
        self.show_active(notes).await;
    }

    async fn show_active(&self, notes: &Notes) {
        let active: BTreeSet<&str> = self.calls.values().map(|c| c.label.as_str()).collect();
        notes.show("_active_tools", false, json!(active)).await;
    }

    /// Text before a tool call, or before an interruption, is progress and not
    /// the answer.
    pub async fn flush_text(&mut self, notes: &Notes) {
        let text = std::mem::take(&mut self.tail);
        let text = text.trim();
        let short = clip(text, 500);
        notes.add(if short.len() < text.len() { format!("{short}…") } else { text.to_owned() }).await;
    }

    /// Forget the turn that was interrupted.
    pub async fn interrupted(&mut self, notes: &Notes) {
        self.flush_text(notes).await;
        self.text.clear();
    }

    /// End the turn with the result of `session/prompt`.
    pub fn finish(&mut self, result: &Value) -> Said {
        let meta = &result["_meta"]["carrier"];
        let tail = std::mem::take(&mut self.tail);
        let whole = std::mem::take(&mut self.text);
        self.calls.clear();
        let own = meta["final_text"].as_str().filter(|t| !t.is_empty());
        // A turn that ended on a tool call: everything it said.
        let spoken = Some(tail.trim()).filter(|t| !t.is_empty()).unwrap_or(whole.trim());
        Said {
            text: own.unwrap_or(spoken).to_owned(),
            stop_reason: result["stopReason"].as_str().unwrap_or_default().to_owned(),
            usage: used(result),
            meta_usage: used_by_meta(result),
            workspace_path: meta["workspace_path"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
        }
    }
}

/// What a turn used, from the result of `session/prompt` or the `data` of its
/// error.
pub(super) fn used(result: &Value) -> Option<Value> {
    let own = [&result["_meta"]["carrier"]["usage"], &result["usage"]];
    let own = own.into_iter().find(|u| u.as_object().is_some_and(|o| !o.is_empty()));
    // claude-agent-acp counts its subagents only here.
    let models = result["_meta"]["quota"]["model_usage"].as_array().into_iter().flatten();
    let models = Tokens::sum(models.map(|model| &model["token_count"]));
    let read = own.and_then(Tokens::read);
    match models.filter(|models| models.total() > read.map_or(0, |own| own.total())) {
        Some(models) => Some(models.plain()),
        None => own.map(plain_usage),
    }
}

/// Of the agent's own meta-LLM.
pub(super) fn used_by_meta(result: &Value) -> Option<Value> {
    Some(result["_meta"]["carrier"]["meta_usage"].clone()).filter(carrier_expr::truthy)
}

/// `{input_tokens, output_tokens, total_tokens}` whatever the adapter's names.
fn plain_usage(usage: &Value) -> Value {
    match Tokens::read(usage).filter(|_| usage.get("total_tokens").is_none()) {
        Some(tokens) => tokens.plain(),
        None => usage.clone(),
    }
}

pub(super) fn add_counts(a: Option<Value>, b: Option<Value>) -> Option<Value> {
    let (Some(Value::Object(a)), Some(Value::Object(b))) = (&a, &b) else { return b.or(a) };
    let mut sum: Object = a.clone();
    for (key, value) in b {
        let total = match (a.get(key).and_then(Value::as_u64), value.as_u64()) {
            (Some(x), Some(y)) => json!(x + y),
            (Some(x), None) => json!(x),
            _ => value.clone(),
        };
        sum.insert(key.clone(), total);
    }
    Some(Value::Object(sum))
}

impl Said {
    /// A further turn of the same session: its answer replaces this one unless
    /// it has none, what it used is added.
    pub fn followed_by(self, next: Self) -> Self {
        Self {
            text: if next.text.is_empty() { self.text } else { next.text },
            stop_reason: next.stop_reason,
            usage: add_counts(self.usage, next.usage),
            meta_usage: add_counts(self.meta_usage, next.meta_usage),
            workspace_path: next.workspace_path.or(self.workspace_path),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use carrier_core::model::Run;
    use carrier_core::ports::RunStore;
    use carrier_store::memory::MemoryStore;

    use super::*;

    async fn follow(updates: &[Value]) -> (Turn, Object) {
        let runs = Arc::new(MemoryStore::new().runs());
        runs.create(&Run::new("r", "w", "")).await.unwrap();
        let notes = Notes::new(runs.clone(), "r", "s");
        let mut turn = Turn::default();
        for update in updates {
            turn.update(update, &notes).await;
        }
        notes.flush().await;
        (turn, runs.get("r").await.unwrap().unwrap().state)
    }

    fn say(text: &str) -> Value {
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
    }

    #[tokio::test]
    async fn the_answer_is_what_follows_the_last_tool_call() {
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "1", "title": "Bash", "kind": "execute"});
        let detail = json!({"sessionUpdate": "tool_call_update", "toolCallId": "1", "rawInput": {"command": "make"}, "kind": "execute"});
        let failed = json!({"sessionUpdate": "tool_call_update", "toolCallId": "1", "status": "failed", "content": [{"type": "text", "text": "no rule"}]});
        let plan = json!({"sessionUpdate": "plan", "entries": [{"status": "pending", "content": "x"}]});
        let (mut turn, state) = follow(&[say("Let me "), say("look."), call, detail, failed, plan, say("Done")]).await;
        assert_eq!(
            state["_agent_progress_s"],
            json!([
                "Let me look.",
                "🔧 Bash",
                "🔧 Bash: make",
                "⚠️ tool failed: Bash — no rule",
                "plan:\n- [pending] x"
            ])
        );
        assert_eq!(state["_active_tools"], json!([]));
        let said = turn.finish(&json!({"stopReason": "end_turn", "usage": {"inputTokens": 3, "outputTokens": 4}}));
        assert_eq!((said.text.as_str(), said.stop_reason.as_str()), ("Done", "end_turn"));
        assert_eq!(said.usage, Some(json!({"input_tokens": 3, "output_tokens": 4, "total_tokens": 7})));
    }

    #[tokio::test]
    async fn a_turn_that_ends_on_a_tool_call_answers_with_all_it_said() {
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "1", "title": "Read", "_meta": {"carrier": {"mcp_server": "github"}}});
        let (mut turn, state) = follow(&[say("The answer is 42."), call]).await;
        assert_eq!(state["_active_tools"], json!(["github"]));
        assert_eq!(turn.finish(&json!({})).text, "The answer is 42.");
    }

    #[tokio::test]
    async fn context_usage_and_rate_limit() {
        let update = json!({"sessionUpdate": "usage_update", "used": 5, "size": 10, "_meta": {"_claude/rateLimit": {"status": "rejected"}}});
        let (turn, state) = follow(&[update]).await;
        assert_eq!(state["_live_context_usage_s"], json!({"used": 5, "size": 10, "cost": null}));
        assert_eq!(turn.rate_limit, Some(json!({"status": "rejected"})));
    }

    #[test]
    fn cached_input_and_subagents_are_counted() {
        let usage = json!({"inputTokens": 3, "outputTokens": 4, "cachedReadTokens": 90, "cachedWriteTokens": 10, "totalTokens": 107});
        let said = Turn::default().finish(&json!({ "usage": usage }));
        let own = json!({"input_tokens": 13, "output_tokens": 4, "total_tokens": 107, "cache_read_tokens": 90});
        assert_eq!(said.usage, Some(own));
        let model = |input: u64| json!({"model": "m", "token_count": {"inputTokens": input, "outputTokens": 4, "totalTokens": input + 4}});
        let result = json!({"usage": usage, "_meta": {"quota": {"model_usage": [model(200), model(50)]}}});
        let all = json!({"input_tokens": 250, "output_tokens": 8, "total_tokens": 258});
        assert_eq!(Turn::default().finish(&result).usage, Some(all));
        assert_eq!(Turn::default().finish(&json!({"stopReason": "end_turn"})).usage, None);
    }

    #[test]
    fn further_turns_add_up() {
        let first = Said { text: "a".into(), usage: Some(json!({"total_tokens": 3})), ..Said::default() };
        let next = Said { usage: Some(json!({"total_tokens": 4})), stop_reason: "end_turn".into(), ..Said::default() };
        let both = first.followed_by(next);
        assert_eq!(
            (both.text.as_str(), both.usage, both.stop_reason.as_str()),
            ("a", Some(json!({"total_tokens": 7})), "end_turn")
        );
    }
}
