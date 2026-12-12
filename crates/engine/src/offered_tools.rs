//! The tool definitions a native turn offers, shared with policy inventory resolution.
use crate::{mcp, processes, settings, subagents, tools};
use serde_json::Value;

/// The native tool definitions a turn offers before MCP servers, with their owners.
/// Inventory resolution uses the same list, so a bound schema digest matches the turn's.
pub(crate) fn native_tool_specs(
    settings: &settings::ProfileSettings, managed_skill_available: bool, delegates: bool,
    memory_spec: Option<&Value>, processes: bool,
) -> Vec<(&'static str, Value)> {
    let mut specs: Vec<(&'static str, Value)> = tools::tool_specs().into_iter().filter(|spec| {
        spec["function"]["name"].as_str().is_some_and(|name| {
            settings.tool_enabled(name) && (name != "skill_manage" || managed_skill_available)
        })
    }).map(|spec| ("stock", spec)).collect();
    if delegates {
        specs.push(("delegate", subagents::spec()));
    }
    if settings.memory_tool {
        specs.extend(memory_spec.cloned().map(|spec| ("notes", spec)));
    }
    if processes && settings.terminal_tools {
        specs.extend(processes::specs().into_iter().map(|spec| ("processes", spec)));
    }
    specs
}

/// The definitions one MCP server may offer a turn: never a managed skill
/// proposal, and never a terminal that would shadow the local process registry.
pub(crate) fn mcp_offered_specs(server: &mcp::Mcp, processes: bool) -> Vec<Value> {
    server.model_specs().into_iter().filter(|spec| {
        spec["function"]["name"] != "skill_manage"
            && (!processes || !matches!(spec["function"]["name"].as_str(), Some("terminal" | "process_manage")))
    }).collect()
}
