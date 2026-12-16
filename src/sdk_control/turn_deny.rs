use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::Value;

use crate::tools::Runtime;
use crate::transcript::Queued;

const PREFIX: &str = "mcp__";
const COLLAPSED: &str = "mcp__remote-devices";
const REMOTE_DEVICES_TOOLS: &str = "mcp__remote-devices__";
const FRAME_CAP: usize = 64;
const MAX_NAME: usize = 128;
const GATE: &str = "tengu_jaunty_nebula";

#[derive(Default)]
struct State {
    pending: HashMap<String, Option<Vec<String>>>,
    client: Vec<String>,
    applied: Vec<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn frame_list(frame: &Value) -> Option<Vec<String>> {
    let entries = frame.get("disallowed_tools")?.as_array()?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let Some(name) = entry.as_str() else { continue };
        let read = if well_formed(name) {
            name
        } else if name.starts_with(PREFIX) || name.find('*').is_some_and(|star| PREFIX.starts_with(&name[..star])) {
            COLLAPSED
        } else {
            continue;
        };
        if !names.iter().any(|known| known == read) {
            names.push(read.to_string());
        }
    }
    let (remote, other): (Vec<String>, Vec<String>) = names.into_iter().partition(|name| names_remote_devices(name));
    let mut kept = if remote.len().max(other.len()) > FRAME_CAP { vec![COLLAPSED.to_string()] } else { remote };
    kept.extend(other.into_iter().take(FRAME_CAP));
    (!kept.is_empty() || entries.is_empty()).then_some(kept)
}

fn well_formed(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.strip_prefix(PREFIX).is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
}

fn names_remote_devices(name: &str) -> bool {
    format!("{name}__").starts_with(REMOTE_DEVICES_TOOLS)
}

fn names_server(name: &str) -> bool {
    name.get(PREFIX.len()..).is_none_or(|rest| !rest.contains("__"))
}

fn selects(name: &str, tool: &str) -> bool {
    tool == name || tool.strip_prefix(name).is_some_and(|rest| rest.starts_with("__"))
}

fn rule_covers(rule: &str, name: &str) -> bool {
    rule == name
        || (rule.starts_with(PREFIX) && name.strip_prefix(rule).is_some_and(|rest| rest.starts_with("__")))
        || rule.strip_suffix('*').is_some_and(|stem| stem.starts_with(PREFIX) && stem.ends_with("__") && name.starts_with(stem))
}

struct Judge<'a> {
    rules: &'a [String],
    tools: &'a [String],
    server_prefixes: &'a [String],
    deferred: &'a [String],
    tool_search: bool,
    new_conversation: bool,
    gate: bool,
}

impl Judge<'_> {
    fn keeps(&self, name: &str) -> bool {
        self.vpd(name) || (self.gate && self.yn(name))
    }

    fn vpd(&self, name: &str) -> bool {
        if self.rules.iter().any(|rule| rule == name) || names_remote_devices(name) {
            return true;
        }
        let matched: Vec<&String> = self.tools.iter().filter(|tool| selects(name, tool)).collect();
        if matched.is_empty() {
            return self.rules.iter().any(|rule| rule_covers(rule, name))
                || names_server(name)
                || (self.tool_search && self.new_conversation);
        }
        if matched.iter().any(|tool| tool.starts_with(REMOTE_DEVICES_TOOLS)) {
            return true;
        }
        let one_server = matched.iter().any(|tool| tool.as_str() == name);
        matched.iter().all(|tool| {
            let deferred = self.tool_search && self.deferred.iter().any(|known| known == *tool);
            if deferred {
                // Not declared yet: free before the first request, harmful after.
                self.new_conversation
            } else if !self.new_conversation {
                true
            } else {
                // Declared, nothing held yet: costly, which keeps a server-wide entry.
                self.tool_search && !one_server
            }
        })
    }

    fn yn(&self, name: &str) -> bool {
        if !name.starts_with(PREFIX) {
            return false;
        }
        if names_server(name) {
            return true;
        }
        let matched: Vec<&String> = self.tools.iter().filter(|tool| selects(name, tool)).collect();
        let full = format!("{name}__");
        if matched.iter().any(|tool| tool.starts_with(&full)) || self.server_prefixes.contains(&full) {
            return true;
        }
        matched.is_empty() && !self.server_prefixes.iter().any(|prefix| name.starts_with(prefix.as_str()))
    }

    fn judge(&self, candidates: &[String]) -> Vec<String> {
        let mut kept: Vec<String> = Vec::new();
        for name in candidates {
            if self.keeps(name) && !kept.contains(name) {
                kept.push(name.clone());
            }
        }
        kept
    }
}

fn refilter(list: &[String], server_prefixes: &[String]) -> Vec<String> {
    list.iter()
        .filter(|name| server_prefixes.contains(&format!("{name}__")) || !server_prefixes.iter().any(|prefix| name.starts_with(prefix.as_str())))
        .cloned()
        .collect()
}

pub fn note(queue_uuid: &str, list: Option<Vec<String>>) {
    state().pending.insert(queue_uuid.to_string(), list);
}

pub fn forget(queue_uuid: &str) {
    state().pending.remove(queue_uuid);
}

fn pool(model: &str) -> (Vec<String>, Vec<String>, Vec<String>, bool) {
    let tools = crate::mcp::tool_names();
    let server_prefixes = crate::mcp::resources::server_names()
        .iter()
        .map(|server| format!("{PREFIX}{}__", crate::mcp::sanitize(server)))
        .collect();
    let tool_search = crate::model::supports_tool_search(model) && !crate::tools::tool_search_standard() && !crate::coordinator::active();
    let deferred = if tool_search { tools.iter().filter(|tool| !crate::mcp::is_always_load(tool)).cloned().collect() } else { Vec::new() };
    (tools, server_prefixes, deferred, tool_search)
}

fn apply(rt: &Runtime, state: &mut State, kept: Vec<String>) {
    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let gone: Vec<&String> = state.applied.iter().filter(|name| !kept.contains(name)).collect();
    if !gone.is_empty() {
        let before = policy.deny.len();
        policy.deny.retain(|rule| !(rule.source == "command" && gone.contains(&&rule.raw)));
        if policy.deny.len() != before {
            policy.notify_schema_rules_changed();
        }
    }
    policy.add_turn_rules(&[], &kept);
    state.applied = kept;
}

fn command_rules(rt: &Runtime, applied: &[String]) -> Vec<String> {
    let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    let mut rules = applied.to_vec();
    rules.extend(policy.deny.iter().filter(|rule| rule.source == "command").map(|rule| rule.raw.clone()));
    rules
}

pub fn begin_turn(rt: &Runtime, queued: Option<&[Queued]>, messages: &[crate::api::Message], model: &str) {
    let mut state = state();
    if let Some(items) = queued {
        let mut replaced = false;
        let mut list: Vec<String> = Vec::new();
        for item in items {
            if let Some(entry) = state.pending.remove(&item.uuid) {
                replaced = true;
                for name in entry.into_iter().flatten() {
                    if !list.contains(&name) {
                        list.push(name);
                    }
                }
            }
        }
        if replaced {
            state.client = list;
        }
    }
    if state.client.is_empty() && state.applied.is_empty() {
        return;
    }
    let (tools, server_prefixes, deferred, tool_search) = pool(model);
    let rules = command_rules(rt, &state.applied);
    let judge = Judge {
        rules: &rules,
        tools: &tools,
        server_prefixes: &server_prefixes,
        deferred: &deferred,
        tool_search,
        new_conversation: !messages.iter().any(|message| message.role == "assistant"),
        gate: crate::config::growthbook_safe_gate(GATE, true),
    };
    let kept = judge.judge(&state.client);
    apply(rt, &mut state, kept);
}

pub fn join(rt: &Runtime, absorbed: &[Queued], model: &str) {
    let mut state = state();
    let mut lists: Option<Vec<String>> = None;
    for item in absorbed {
        if let Some(Some(list)) = state.pending.remove(&item.uuid) {
            let joined = lists.get_or_insert_with(Vec::new);
            for name in list {
                if !joined.contains(&name) {
                    joined.push(name);
                }
            }
        }
    }
    let Some(joined) = lists else { return };
    let (tools, server_prefixes, deferred, tool_search) = pool(model);
    let held = if joined.is_empty() { refilter(&state.applied, &server_prefixes) } else { state.applied.clone() };
    let rules = command_rules(rt, &state.applied);
    let judge = Judge {
        rules: &rules,
        tools: &tools,
        server_prefixes: &server_prefixes,
        deferred: &deferred,
        tool_search,
        new_conversation: false,
        gate: crate::config::growthbook_safe_gate(GATE, true),
    };
    let mut kept = held;
    for name in judge.judge(&joined) {
        if !kept.contains(&name) {
            kept.push(name);
        }
    }
    let mut client = if joined.is_empty() { refilter(&state.client, &server_prefixes) } else { state.client.clone() };
    for name in joined {
        if !client.contains(&name) {
            client.push(name);
        }
    }
    state.client = client;
    apply(rt, &mut state, kept);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(list: Value) -> Option<Vec<String>> {
        frame_list(&json!({"type": "user", "disallowed_tools": list}))
    }

    #[test]
    fn a_frame_keeps_only_mcp_names_and_collapses_unreadable_ones() {
        assert_eq!(frame_list(&json!({"type": "user"})), None);
        assert_eq!(read(json!(null)), None);
        assert_eq!(read(json!([])), Some(vec![]));
        assert_eq!(read(json!(["Bash", 7])), None);
        assert_eq!(
            read(json!(["mcp__srv__run", "Bash", "mcp__srv__run", "mcp__srv", "mcp__srv__x.y", "mcp*", "*"])),
            Some(vec![COLLAPSED.to_string(), "mcp__srv__run".to_string(), "mcp__srv".to_string()])
        );
        let long = format!("mcp__{}", "a".repeat(124));
        assert_eq!(read(json!([long])), Some(vec![COLLAPSED.to_string()]));
        let fits = format!("mcp__{}", "a".repeat(123));
        assert_eq!(read(json!([fits.clone()])), Some(vec![fits]));
        assert_eq!(read(json!(["mcp__"])), Some(vec![COLLAPSED.to_string()]));
    }

    #[test]
    fn more_than_sixty_four_of_a_kind_collapse_the_remote_devices_names() {
        let mut many: Vec<String> = (0..70).map(|index| format!("mcp__s{index}")).collect();
        many.push("mcp__remote-devices__list".to_string());
        let list = read(json!(many)).unwrap();
        assert_eq!(list.len(), 65);
        assert_eq!(list[0], COLLAPSED);
        assert_eq!(list[1], "mcp__s0");
        assert_eq!(list[64], "mcp__s63");
        let few = read(json!(["mcp__a", "mcp__remote-devices__list"])).unwrap();
        assert_eq!(few, ["mcp__remote-devices__list", "mcp__a"]);
    }

    fn judge<'a>(rules: &'a [String], tools: &'a [String], prefixes: &'a [String], deferred: &'a [String], new_conversation: bool, gate: bool) -> Judge<'a> {
        Judge { rules, tools, server_prefixes: prefixes, deferred, tool_search: true, new_conversation, gate }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn before_the_first_request_every_entry_holds() {
        let tools = names(&["mcp__srv__run", "mcp__srv__read"]);
        let prefixes = names(&["mcp__srv__"]);
        let deferred = tools.clone();
        let candidates = names(&["mcp__srv__run", "mcp__srv__gone", "mcp__other__x", "mcp__srv"]);
        let kept = judge(&[], &tools, &prefixes, &deferred, true, false).judge(&candidates);
        assert_eq!(kept, candidates);
    }

    #[test]
    fn later_the_gate_keeps_servers_and_unconnected_tools_only() {
        let tools = names(&["mcp__srv__run", "mcp__srv__read"]);
        let prefixes = names(&["mcp__srv__", "mcp__idle__"]);
        let deferred = tools.clone();
        let candidates = names(&["mcp__srv__run", "mcp__srv__gone", "mcp__other__x", "mcp__srv", "mcp__idle__tool"]);
        let on = judge(&[], &tools, &prefixes, &deferred, false, true).judge(&candidates);
        assert_eq!(on, names(&["mcp__other__x", "mcp__srv"]));
        let off = judge(&[], &tools, &prefixes, &deferred, false, false).judge(&candidates);
        assert!(off.is_empty());
        let rules = names(&["mcp__srv__run"]);
        let declared: Vec<String> = Vec::new();
        let held = judge(&rules, &tools, &prefixes, &declared, false, false).judge(&names(&["mcp__srv__run", "mcp__srv__read"]));
        assert_eq!(held, names(&["mcp__srv__run", "mcp__srv__read"]));
    }

    #[test]
    fn remote_devices_entries_always_hold() {
        let tools = names(&["mcp__remote-devices__list"]);
        let kept = judge(&[], &tools, &[], &tools, false, false).judge(&names(&["mcp__remote-devices__list", COLLAPSED]));
        assert_eq!(kept, names(&["mcp__remote-devices__list", COLLAPSED]));
    }

    #[test]
    fn an_empty_join_drops_held_tools_of_configured_servers() {
        let prefixes = names(&["mcp__srv__"]);
        let held = names(&["mcp__srv", "mcp__srv__run", "mcp__other__x"]);
        assert_eq!(refilter(&held, &prefixes), names(&["mcp__srv", "mcp__other__x"]));
    }
}
