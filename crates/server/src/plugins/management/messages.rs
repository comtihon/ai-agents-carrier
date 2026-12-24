//! Messages to and from people, through the provider workflow steps use. No
//! tool takes a credential.

use std::sync::Arc;

use carrier_core::model::Permission;
use carrier_core::ports::Messaging;
use carrier_core::{json, Error, Result, Value};
use serde::Deserialize;

use super::resolve::{or, text};
use super::tool::{Ctx, Outcome, Stop, Tool};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("post_message", Permission::Write, post),
        Tool::new("read_messages", Permission::Read, read),
        Tool::new("read_thread", Permission::Read, read_thread),
        Tool::new("send_direct_message", Permission::Write, send),
        Tool::new("delete_message", Permission::Delete, delete),
    ]
}

const PREVIEW_CHARS: usize = 300;
/// Messages of a thread.
const THREAD_LIMIT: u32 = 100;

fn provider(ctx: &Ctx, name: &str) -> Result<Arc<dyn Messaging>> {
    let name = or(name, "slack");
    let found = ctx.app.chats.iter().find(|chat| chat.name() == name).cloned();
    found.ok_or_else(|| Error::Unavailable(format!("messaging provider '{name}' is not configured")))
}

/// Whatever went wrong is told to the model: it can choose another channel.
fn told<T>(result: Result<T>, what: &str) -> Outcome<T> {
    result.map_err(|error| Stop::Say(format!("Could not {what}: {error}")))
}

fn rendered(messages: &[Value]) -> String {
    if messages.is_empty() {
        return "No messages.".into();
    }
    let line = |message: &Value| {
        let flat = text(message, "text").replace('\n', " ⏎ ");
        let mut shown: String = flat.chars().take(PREVIEW_CHARS).collect();
        if shown.len() < flat.len() {
            shown.push('…');
        }
        let thread = match text(message, "thread_id") {
            "" => String::new(),
            thread => format!(" [thread {thread}]"),
        };
        format!("- {} {}{thread}: {shown}", text(message, "id"), or(text(message, "author"), "unknown"))
    };
    messages.iter().map(line).collect::<Vec<_>>().join("\n")
}

#[derive(Deserialize)]
struct Post {
    channel: String,
    text: String,
    thread_id: String,
    provider: String,
}

async fn post(ctx: Ctx, args: Post) -> Outcome {
    let (channel, thread) = (&args.channel, args.thread_id.as_str());
    let within = Some(thread).filter(|thread| !thread.is_empty());
    let posted = async { provider(&ctx, &args.provider)?.post(channel, within, json!({ "text": args.text })).await };
    let id = told(posted.await, "post the message")?;
    let place = if thread.is_empty() { String::new() } else { format!(" in thread {thread}") };
    Ok(format!("Posted to {channel}{place} as message {id}."))
}

#[derive(Deserialize)]
struct Read {
    channel: String,
    limit: u32,
    oldest: String,
    provider: String,
}

async fn read(ctx: Ctx, args: Read) -> Outcome {
    let oldest = Some(args.oldest.as_str()).filter(|oldest| !oldest.is_empty());
    let read = async { provider(&ctx, &args.provider)?.history(&args.channel, None, oldest, args.limit).await };
    Ok(rendered(&told(read.await, "read the channel")?))
}

#[derive(Deserialize)]
struct Thread {
    channel: String,
    thread_id: String,
    provider: String,
}

async fn read_thread(ctx: Ctx, args: Thread) -> Outcome {
    let thread = Some(args.thread_id.as_str());
    let read = async { provider(&ctx, &args.provider)?.history(&args.channel, thread, None, THREAD_LIMIT).await };
    Ok(rendered(&told(read.await, "read the thread")?))
}

#[derive(Deserialize)]
struct Send {
    user_id: String,
    text: String,
    provider: String,
}

async fn send(ctx: Ctx, args: Send) -> Outcome {
    let sent = async {
        let provider = provider(&ctx, &args.provider)?;
        let channel = provider.open_dm(&args.user_id).await?;
        let id = provider.post(&channel, None, json!({ "text": args.text })).await?;
        Ok((channel, id))
    };
    let (channel, id) = told(sent.await, "send the direct message")?;
    Ok(format!("Direct message sent to {} (channel {channel}, message {id}).", args.user_id))
}

#[derive(Deserialize)]
struct Delete {
    channel: String,
    message_id: String,
    provider: String,
}

async fn delete(ctx: Ctx, args: Delete) -> Outcome {
    let deleted = async { provider(&ctx, &args.provider)?.delete(&args.channel, &args.message_id).await };
    told(deleted.await, "delete the message")?;
    Ok(format!("Message {} deleted from {}.", args.message_id, args.channel))
}
