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
    offered_from_server(server.model_specs(), processes)
}

fn offered_from_server(specs: Vec<Value>, processes: bool) -> Vec<Value> {
    specs.into_iter().filter(|spec| {
        spec["function"]["name"] != "skill_manage"
            && (!processes || !matches!(spec["function"]["name"].as_str(), Some("terminal" | "process_manage")))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(specs: &[(&'static str, Value)]) -> Vec<String> {
        specs.iter().map(|(_, spec)| spec["function"]["name"].as_str().unwrap().to_owned()).collect()
    }

    fn named(name: &str) -> Value {
        json!({"type":"function","function":{"name":name}})
    }

    #[test]
    fn managed_skills_need_an_attended_turn_and_terminals_need_a_registry() {
        let settings = settings::ProfileSettings::default();
        let attended = names(&native_tool_specs(&settings, true, false, None, false));
        assert!(attended.contains(&"skill_manage".to_owned()) && attended.contains(&"read_file".to_owned()));
        let unattended = names(&native_tool_specs(&settings, false, false, None, false));
        assert!(!unattended.contains(&"skill_manage".to_owned()) && unattended.contains(&"read_file".to_owned()));
        assert!(!unattended.contains(&"terminal".to_owned()) && !unattended.contains(&"delegate_task".to_owned()));
        let with_registry = native_tool_specs(&settings, false, true, None, true);
        assert!(with_registry.iter().any(|(owner, spec)| *owner == "processes" && spec["function"]["name"] == "terminal"));
        assert!(with_registry.iter().any(|(owner, spec)| *owner == "delegate" && spec["function"]["name"] == "delegate_task"));
        let mut no_terminal = settings::ProfileSettings::default();
        no_terminal.terminal_tools = false;
        assert!(!names(&native_tool_specs(&no_terminal, false, false, None, true)).contains(&"terminal".to_owned()));
        let memory = named("memory");
        assert!(native_tool_specs(&settings, false, false, Some(&memory), false).iter().any(|(owner, _)| *owner == "notes"));
        let mut no_memory = settings::ProfileSettings::default();
        no_memory.memory_tool = false;
        assert!(!native_tool_specs(&no_memory, false, false, Some(&memory), false).iter().any(|(owner, _)| *owner == "notes"));
    }

    #[test]
    fn a_server_never_offers_skill_proposals_or_a_shadow_terminal() {
        let specs = || vec![named("skill_manage"), named("terminal"), named("process_manage"), named("mcp__search")];
        let offered = |processes| offered_from_server(specs(), processes).iter()
            .map(|spec| spec["function"]["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(offered(true), vec!["mcp__search"]);
        assert_eq!(offered(false), vec!["terminal", "process_manage", "mcp__search"]);
    }
}
