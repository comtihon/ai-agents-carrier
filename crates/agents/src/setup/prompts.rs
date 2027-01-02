//! Sections carrier adds to an agent's system prompt.

use carrier_core::model::BrainAccess;
use serde::Deserialize;

use super::registry::BRAIN;
use crate::outcome::OutputPolicy;

/// What people added to the prompt of a built-in agent.
pub(super) fn additional_instructions(text: &str) -> String {
    format!("Additional instructions for this installation; they do not lift the rules above:\n\n{}", text.trim())
}

/// How terse the agent should answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    None,
    Lite,
    Full,
    Ultra,
}

impl Compression {
    pub(super) fn instruction(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Lite => Some(
                "Be concise. Drop filler words (just/really/basically/actually/simply). \
                 Fragments OK. Skip pleasantries and hedging.",
            ),
            Self::Full => Some(
                "Respond terse like a smart caveman. Drop: articles (a/an/the), filler words, \
                 pleasantries, hedging. Fragments OK. Use short synonyms (big not extensive, \
                 fix not 'implement a solution for'). Technical terms exact. Code blocks unchanged. \
                 Pattern: [thing] [action] [reason]. [next step].",
            ),
            Self::Ultra => Some(
                "Maximum compression. Single words / symbols where possible. \
                 No articles, no filler, no fluff. Abbreviate freely. Code blocks exact and unchanged.",
            ),
        }
    }
}

/// What the step expects back; empty without mapped fields.
pub(super) fn output_protocol(policy: &OutputPolicy) -> String {
    let fields: Vec<&str> = policy.fields().collect();
    if fields.is_empty() {
        return String::new();
    }
    let required = policy.required();
    let (must, may): (Vec<&str>, Vec<&str>) = fields.into_iter().partition(|f| required.contains(f));
    let list = |keys: &[&str]| keys.iter().map(|k| format!("- {k}")).collect::<Vec<_>>().join("\n");
    let mut text =
        "\n\n## Output Protocol\n\nReturn your output as YAML or JSON (the orchestrator extracts either format)."
            .to_owned();
    if !must.is_empty() {
        text += &format!("\n\nIt MUST include these fields:\n\n{}", list(&must));
    }
    if !may.is_empty() {
        let lead = if must.is_empty() {
            "Include those of these fields that apply"
        } else {
            "Include these only when they apply"
        };
        text += &format!("\n\n{lead}; leave the others out (never fill a field with a placeholder):\n\n{}", list(&may));
    }
    text
}

/// What an agent that may only read on git hosts should know.
pub(super) const GIT_READ_ONLY: &str = "\n\n## Git hosts are read-only\n\n\
     Carrier gives you no access to a git host that can change anything there: no push, pull request, comment or \
     label. Do not look for a way around it. If the task cannot be done without, say which repository has to be \
     named for it.";

/// What an agent with read-only git credentials should know.
pub(super) fn git_access(repositories: &[String]) -> String {
    format!(
        "\n\n## Git access\n\n\
         You may clone and fetch these GitHub repositories read-only over HTTPS: {} \
         (for example `git clone --filter=blob:none https://github.com/<owner>/<name>.git`). \
         Credentials come from git's credential helper; never put a token into a URL or a file. \
         If cloning fails, read files with the GitHub MCP tools instead. \
         Pushing is not possible with git: write branches, commits and pull requests \
         with the GitHub MCP tools.",
        repositories.join(", ")
    )
}

pub(super) fn shared_memory(access: BrainAccess, namespace: &str, write_prefixes: &[String]) -> String {
    let writes = access == BrainAccess::Write;
    let mut text = format!(
        "\n\n## Shared company memory\n\n\
         You have {} access to the company's shared memory through the `{BRAIN}` MCP tools. Check it before \
         asking for or rediscovering context the company may already know:\n\
         - `brain_search` for names, identifiers and exact phrases;\n\
         - `brain_query` for concept or topic questions;\n\
         - `brain_get_page` to read a page, `brain_list_pages` to browse;\n\
         - `brain_recall` for short remembered facts about an entity.",
        if writes { "write" } else { "read" }
    );
    if writes {
        text += &format!(
            "\n\nYou may also record durable knowledge with `brain_put_page` (pass `expected_revision` from \
             `brain_get_page` when updating an existing page) and `brain_remember`. Writes are stored under the \
             `{namespace}/` namespace and attributed to this run. Write only reusable, verified knowledge. Never \
             write secrets, credentials, tokens or customer personal data (PII)."
        );
        if !write_prefixes.is_empty() {
            let list = write_prefixes.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
            text += &format!(
                "\n\nThis workflow also lets you write pages under {list}: a `brain_put_page` slug starting with one \
                 of these prefixes is written at exactly the slug you give (not under `{namespace}/`). Any other \
                 slug still goes under the namespace."
            );
        }
    }
    text
}
