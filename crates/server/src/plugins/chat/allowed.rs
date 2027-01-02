//! Which tools the chat may use for somebody. A super admin names groups of
//! tools or single ones; see [`crate::sections::ChatSettings::tools_for`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use carrier_core::ports::{McpTools, ToolSpec};
use carrier_core::{json, Value};
use carrier_integrations::gbrain::reads_memory;

use super::tools::{ASK_USER, SOURCE_TOOLS};
use super::work;
use crate::plugins::management::group_of;

/// The operations of data sources.
const SOURCES: &str = "datasource_operations";
/// Reading the shared memory.
const MEMORY: &str = "gbrain";
/// Before the name of a program an agent is given.
const PROGRAM: &str = "cli:";
/// Before the name of an MCP server.
const SERVER: &str = "mcp:";

/// `None`: everything.
#[derive(Debug, Clone, Default)]
pub struct Allowed(Option<Arc<BTreeSet<String>>>);

/// The group `tool` belongs to.
fn group(tool: &str, mcp: &dyn McpTools) -> Option<String> {
    if let Some(group) = group_of(tool) {
        return Some(group.to_owned());
    }
    if work::is_tool(tool) {
        return group_of("run_workflow").map(str::to_owned);
    }
    if tool.starts_with(SOURCE_TOOLS) {
        return Some(SOURCES.to_owned());
    }
    if reads_memory(tool) {
        return Some(MEMORY.to_owned());
    }
    mcp.server_of(tool).map(|server| format!("{SERVER}{server}"))
}

impl Allowed {
    pub fn new(entries: Option<&[String]>) -> Self {
        let clean = |entries: &[String]| Arc::new(entries.iter().map(|entry| entry.trim().to_owned()).collect());
        Self(entries.map(clean))
    }

    /// Whether the chat may call `tool`. Asking the user is always possible.
    pub fn tool(&self, tool: &str, mcp: &dyn McpTools) -> bool {
        let Some(entries) = &self.0 else { return true };
        tool == ASK_USER || entries.contains(tool) || group(tool, mcp).is_some_and(|group| entries.contains(&group))
    }

    /// Whether an agent that answers may have the program `name`.
    pub fn program(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|entries| entries.contains(&format!("{PROGRAM}{name}")))
    }
}

/// Everything there is to choose from: `[{id, tools: [{name, description}]}]`.
/// Tools of no group can be named alone.
pub fn choices(specs: &[ToolSpec], mcp: &dyn McpTools, programs: impl Iterator<Item = String>) -> Value {
    let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for spec in specs.iter().filter(|spec| spec.name != ASK_USER) {
        let first = spec.description.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
        let tools = groups.entry(group(&spec.name, mcp).unwrap_or_else(|| spec.name.clone())).or_default();
        tools.push(json!({ "name": spec.name, "description": first }));
    }
    // There may be none now.
    groups.entry(SOURCES.into()).or_default();
    groups.extend(programs.map(|name| (format!("{PROGRAM}{name}"), Vec::new())));
    groups.into_iter().map(|(id, tools)| json!({ "id": id, "tools": tools })).collect()
}
