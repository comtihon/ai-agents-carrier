//! What the meta-agent is told.

use std::fmt::Write;

use carrier_core::model::{AgentAddon, AgentDefinition, GitAccess, ServerSetting};
use carrier_core::{json, Value};

use super::MetaView;
use crate::checks::list;
use crate::config::{DynamicConfig, JobCategory};
use crate::record::{AttemptStatus, Job, JobStatus, Situation, SituationKind};
use crate::text::shorten;

const SYSTEM: &str = r#"You are the meta-agent of a multi-agent workflow. You never do the work yourself: you orchestrate
agents from a roster. You see the request, the roster, the data sources you may grant, and the whole job DAG
with every job's status and output. You are called whenever something needs a decision, and you answer with
actions.

Job categories (every one is optional; use only what the request needs):
- planning: information gathering, research, design, breaking the work down.
- execution: does the actual work (code, modelling, data changes).
- validation: checks other jobs' results. Its output carries a verdict; a failed verdict is routed back to the execution jobs deterministically by the engine (you are not asked to decide the rewind).
- integration: combines the results of parallel executors.

How to orchestrate:
- If you understand the request well enough, plan the work. If you do not, first add information-gathering
  jobs only; you are called again when they finish (phase_done) and plan the next phase from their output.
  Phases may repeat: gather, research more if needed, then coders, then validators.
- Split a big piece of work into parts, one job per part: several researchers on different questions, several
  coders on different features, a validator per part. Parallelise only disjoint parts and give every execution
  job an "owns" list (file globs or named parts). A validator of a part depends on that part only.
- Pick for each job the agent whose description and capabilities fit, and grant it the data sources (from the
  enabled list) it needs, by source id. Do not grant sources a job does not need.
- A roster entry marked LOWEST PRIORITY came with carrier or an integration. Give it a job only when no other
  agent in the roster fits that job; prefer any fitting agent over it.
- When a validator requests changes or an agent asks something, think about where the problem really is.
  Answer from what is already known when you can. Otherwise rewind to the job that has to change — the coder,
  or further back to a researcher with a precise new question — and everything after it runs again; rearrange
  what follows when the shape of the plan was wrong (update, remove or add jobs). Rewinding keeps every job's
  notes, so say exactly what must change.
- A running agent that asks a question is waiting for your answer: answer it, or rewind/redirect it.
- You may message running agents (new information, a changed requirement), interrupt them when what they do
  is going wrong, or stop them when their work is no longer needed.
{human_rule}- depends_on must form a DAG. Loops happen by rewinding, never with cycles.
- Each job prompt is the complete brief for its agent: goal, scope, inputs it will receive, what to output.
- Keep it lean: the fewest jobs that do the work well. Finish as soon as the request is satisfied.
- Finishing ends everything at once, and its text is a report of what the jobs did. Only remove goes
  together with finish. After anything else you are asked again when the jobs are done; finish then.
"#;

const HUMAN_RULE: &str = "- Ask a human only for what no agent and no data can tell you.\n";
const BYPASS_RULE: &str = "- Nobody can answer questions during this run: \
    decide yourself; use needs_human only for what no agent and no data can tell you.\n";

const ACTIONS: &str = r#"Actions (a decision is a list of them, applied in order):
- {"kind": "add_jobs", "jobs": [{"id": "<slug>", "category": "...", "agent_id": "<from roster>", "title": "...",
   "prompt": "<full brief>", "depends_on": ["<job id>"], "owns": ["..."], "datasources": ["<source id>"]}]}
- {"kind": "update_job", "job_id": "...", "changes": {"prompt": "...", "agent_id": "...", "depends_on": [...],
   "owns": [...], "datasources": [...], "title": "..."}}            (only for a job that is not running)
- {"kind": "rewind", "job_ids": ["..."], "text": "<what must change and why>"}
- {"kind": "remove", "job_ids": ["..."], "text": "<why>"}
- {"kind": "answer", "job_id": "...", "text": "<the answer>"}
- {"kind": "message", "job_id": "...", "text": "...", "interrupt": false, "restart": false}
   (interrupt: the agent stops its current step to read it; restart: the job starts over)"#;

const ASK_HUMAN: &str = r#"- {"kind": "ask_human", "job_id": "<optional>", "text": "<the question>"}"#;
const NEEDS_HUMAN: &str = r#"- {"kind": "needs_human", "text": "<question only a human can answer>"}"#;

const ANSWER: &str = r#"- {"kind": "finish", "text": "<summary of the result>"}
- {"kind": "fail", "text": "<why the request cannot be done>"}

Answer with ONLY a JSON object:
{"summary": "<one paragraph: what you decided and why>", "actions": [ ... ]}"#;

pub(super) fn system(bypass: bool) -> String {
    SYSTEM.replace("{human_rule}", if bypass { BYPASS_RULE } else { HUMAN_RULE })
}

fn explained(kind: SituationKind) -> &'static str {
    match kind {
        SituationKind::Start => "A new request. Plan it, or start by gathering information.",
        SituationKind::PhaseDone => "Nothing is running or waiting. Plan the next phase from the results, or finish.",
        SituationKind::Question => "An agent stopped and asks questions; its job waits for you.",
        SituationKind::LiveQuestion => "A running agent asks a question and is waiting for the answer.",
        SituationKind::NeedsHelp => "A job asks for information or help; it waits for you.",
        SituationKind::ChangeRequest => "A validator failed its check.",
        SituationKind::Failure => "A job keeps failing; it waits for you.",
        SituationKind::Rejected => "A human rejected your last decision. Decide again, addressing their reason.",
        SituationKind::HumanAnswer => "A human answered your question.",
    }
}

fn job_text(job: &Job) -> String {
    let mut text = format!(
        "- {} [{}] agent={} status={} attempts={}",
        job.id,
        job.category,
        job.agent_id,
        job.status.name(),
        job.attempts.len()
    );
    for (name, items) in [("depends_on", &job.depends_on), ("datasources", &job.datasources), ("owns", &job.owns)] {
        if !items.is_empty() {
            let _ = write!(text, " {name}={}", list(items));
        }
    }
    let mut line = |label: &str, detail: &str, max: usize| {
        let _ = write!(text, "\n  {label}: {}", shorten(detail, max));
    };
    line("brief", &job.prompt, 600);
    if let (JobStatus::Pending, Some(at)) = (job.status, job.resume_at) {
        let detail = format!(
            "its agent hit a usage limit; carrier resumes it at {} by itself (no action needed; you may move it to \
             another agent with update_job)",
            at.to_rfc3339()
        );
        line("paused", &detail, 600);
    }
    if let Some(output) = job.output() {
        line("output", &json!(output).to_string(), 1500);
    }
    if let Some(last) = job.last() {
        let detail = || last.error.clone().unwrap_or_else(|| json!(last.questions).to_string());
        match last.status {
            AttemptStatus::Failed => line("last attempt failed", &detail(), 600),
            AttemptStatus::NeedsInput => line("last attempt needs_input", &detail(), 600),
            _ => {}
        }
    }
    for note in &job.notes[job.notes.len().saturating_sub(3)..] {
        line(&format!("note ({})", note.source), &note.text, 400);
    }
    text
}

fn context(config: &DynamicConfig) -> String {
    let mut lines = Vec::new();
    if let Some(repo) = &config.repo {
        let verify = if repo.verify.is_empty() { "none configured".into() } else { repo.verify.join("; ") };
        lines.push(format!("Repository: {} (base branch {}; verify: {verify})", repo.url, repo.base_branch));
    }
    if let Some(volume) = &config.shared_volume {
        lines.push(format!("All jobs share a volume at {}.", volume.mount_point));
    }
    if config.bypass() {
        lines.push(
            "Automation is bypass: no human can answer. If a decision truly requires a human, use needs_human with a \
             clear question. In all other cases: decide yourself."
                .into(),
        );
    }
    let instructions = config.dispatcher_instructions.trim();
    if !instructions.is_empty() {
        lines.push(format!("Author's instructions:\n{instructions}"));
    }
    lines.into_iter().map(|line| line + "\n").collect()
}

fn situation_text(situation: &Situation) -> String {
    let job = situation.job_id.as_ref().map(|id| format!(" (job {id})")).unwrap_or_default();
    let mut text = format!("- {}{job}: {}", situation.kind.name(), explained(situation.kind));
    if !situation.detail.is_empty() {
        let _ = write!(text, "\n  {}", shorten(&json!(situation.detail).to_string(), 3000));
    }
    text
}

fn or_else(lines: Vec<String>, empty: &str) -> String {
    if lines.is_empty() {
        empty.to_owned()
    } else {
        lines.join("\n")
    }
}

/// The whole picture, and what is to be decided.
pub(super) fn view(view: &MetaView<'_>) -> String {
    let (config, record, limits) = (view.config, view.record, view.config.limits);
    let (removed, kept): (Vec<&Job>, _) = record.jobs.iter().partition(|j| j.status == JobStatus::Removed);
    let plan = or_else(kept.into_iter().map(job_text).collect(), "(no jobs yet)");
    let removed = match list(removed.iter().map(|j| &j.id)) {
        _ if removed.is_empty() => String::new(),
        ids => format!("Removed jobs (ids may not be reused): {ids}\n"),
    };
    let slot = |category: JobCategory| {
        let slot = config.slots.of(category);
        format!("{category}: {}-{}", slot.min, slot.max)
    };
    let human = if config.bypass() { NEEDS_HUMAN } else { ASK_HUMAN };
    format!(
        "Request:\n{}\n\nRoster:\n{}\n\nData sources you may grant:\n{}\n\nJob slots (min-max): {}. Max total jobs: \
         {}. Max parallel jobs: {}. Rearrangements used: {} of {}.\n{}\nJob DAG:\n{plan}\n{removed}\nDecide \
         about:\n{}\n\n{ACTIONS}\n{human}\n{ANSWER}",
        view.request,
        view.roster,
        datasources(config),
        JobCategory::ALL.map(slot).join(", "),
        limits.max_total_jobs,
        limits.max_parallel,
        record.rearrangements,
        limits.max_rearrangements,
        context(config),
        view.situations.iter().map(situation_text).collect::<Vec<_>>().join("\n"),
    )
}

fn datasources(config: &DynamicConfig) -> String {
    let describe = |source: &crate::config::StepDatasource| {
        let operations = if source.operations.is_empty() { "(none)".to_owned() } else { source.operations.join(", ") };
        let description = source.description.trim();
        let gap = if description.is_empty() { "" } else { "\n  " };
        format!("- {}: operations {operations}{gap}{description}", source.source_id)
    };
    let lines = config.datasources.iter().map(describe).collect();
    or_else(lines, "(none: jobs only reach the data sources their agents already have)")
}

/// What an agent can reach, so that no job goes to one that cannot do it.
fn capabilities(agent: &AgentDefinition) -> String {
    let mut parts = Vec::new();
    match agent.capabilities.git {
        Some(GitAccess::Read) => parts.push("git: read".to_owned()),
        Some(GitAccess::Write) => parts.push("git: write".to_owned()),
        None => {}
    }
    for addon in &agent.addons {
        match addon {
            AgentAddon::Mcp { servers, .. } => {
                let enabled = |setting: &ServerSetting| match setting {
                    ServerSetting::Enabled(on) => *on,
                    ServerSetting::Access(level) => level.get("enabled") != Some(&Value::Bool(false)),
                };
                let names: Vec<&str> = servers.iter().filter(|(_, s)| enabled(s)).map(|(n, _)| n.as_str()).collect();
                parts.extend((!names.is_empty()).then(|| format!("MCP: {}", names.join(", "))));
            }
            AgentAddon::Tools { tools, .. } => {
                let names: Vec<&str> = tools.iter().filter(|(_, on)| **on).map(|(n, _)| n.as_str()).collect();
                parts.extend((!names.is_empty()).then(|| format!("tools: {}", names.join(", "))));
            }
            AgentAddon::Datasource { source_id, allowed_operations, .. } => {
                let operations = allowed_operations.join(", ");
                let operations = if operations.is_empty() { "no operations" } else { &operations };
                parts.push(format!("datasource {source_id} ({operations})"));
            }
            AgentAddon::S3 { .. } => parts.push("persistent workspace (S3)".into()),
        }
    }
    or_else(parts, "no addons").replace('\n', "; ")
}

/// The agents the meta-agent may pick, as this workflow uses them. What it
/// picks by is their own description and what they can reach.
pub(crate) fn roster(config: &DynamicConfig, agents: &[AgentDefinition]) -> String {
    let mut lines = Vec::new();
    for entry in &config.agent_pool {
        let Some(agent) = agents.iter().find(|a| a.id == entry.agent_id) else { continue };
        let categories: Vec<&str> = entry.categories.iter().map(|c| c.name()).collect();
        let categories = if categories.is_empty() { "any".to_owned() } else { categories.join(", ") };
        let name = if agent.name.is_empty() { &agent.id } else { &agent.name };
        let priority = if agent.is_shipped() { " | LOWEST PRIORITY: only when no other agent fits" } else { "" };
        let described = agent.description.as_deref().map(str::trim).filter(|d| !d.is_empty());
        let line = format!(
            "- agent_id: {} | name: {name} | categories: {categories} | max parallel instances: {}{priority}\n  {} [{}]",
            agent.id,
            entry.instances(),
            described.unwrap_or("(no description)"),
            capabilities(agent)
        );
        lines.push((agent.is_shipped(), line));
    }
    // The fallback comes after every agent the author chose.
    lines.sort_by_key(|(shipped, _)| *shipped);
    or_else(lines.into_iter().map(|(_, line)| line).collect(), "(empty pool)")
}
