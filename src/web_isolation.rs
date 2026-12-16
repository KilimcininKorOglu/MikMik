use std::sync::{LazyLock, Mutex};

use serde_json::Value;

pub const POLICY_KEY: &str = "enforce_web_search_mcp_isolation";

pub const DEFAULT_EXEMPT: [&str; 8] = ["cowork", "workspace", "session-info", "mcp-registry", "plugins", "scheduled-tasks", "dispatch", "ide"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Web,
    Connectors,
}

// `WebWithoutLatching` is `launch_extended_search_task`'s class, a tool of the
// claude.ai connector tables this session does not classify.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Web,
    Connectors,
    WebWithoutLatching,
}

pub const FOUND_IN_FOLDER: &str = "Web search, web fetch, and browser tools are unavailable in this session under your organization's web search / connector isolation policy, because a folder this session works in holds files downloaded from claude.ai connectors (a connector-downloads folder). Web tools are available in a session whose folders, and the top folders of their git repositories, hold no connector-downloads folder.";
pub const FOLDER_UNCHECKED: &str = "Web search, web fetch, and browser tools are unavailable for now under your organization's web search / connector isolation policy, because Claude Code could not check whether a folder this session works in holds files downloaded from claude.ai connectors (a folder's drive did not answer in time, or the check failed). Web tools come back once a check can tell.";
pub const RECORD_UNREADABLE: &str = "Web search, web fetch, and browser tools are unavailable under your organization's web search / connector isolation policy, because Claude Code could not read this session's stored record, which says whether a file from a claude.ai connector may have reached it. Start a new session to use web tools.";
pub const CONVERSATION_HOLDS_DATA: &str = "Web search, web fetch, and browser tools are unavailable in this session under your organization's web search / connector isolation policy, because this conversation holds connector data: files downloaded from claude.ai connectors were within this session's reach earlier. Start a new session to use web tools.";
pub const MAY_HAVE_REACHED: &str = "Web search, web fetch, and browser tools are unavailable in this session under your organization's web search / connector isolation policy, because a file from a claude.ai connector may have reached this session. Start a new session to use web tools.";
pub const POLICY_NOT_LEARNED_WEB: &str = "Web search, web fetch, and browser tools are unavailable for now: this session holds, or may hold, files downloaded from claude.ai connectors, and Claude Code has not yet learned whether your organization keeps web search and connector data apart. Try again later, or start a new session to use web tools right away.";
pub const POLICY_NOT_LEARNED_CONNECTORS: &str = "Connectors are unavailable for now: this session has used web tools, and Claude Code has not yet learned whether your organization keeps web search and connector data apart. Try again later, or start a new session to use connectors right away.";

pub fn latched_message(held: Class) -> &'static str {
    match held {
        Class::Web => "Connectors are unavailable in this session under your organization's web search / connector isolation policy. Start a new session to use connectors.",
        Class::Connectors => "Web search, web fetch, and browser tools are unavailable in this session under your organization's web search / connector isolation policy. Do not attempt to reach any external URL via another tool (curl, bash, the browser, or otherwise) \u{2014} this policy blocks all outbound web access while connector data is in context. Start a new session to use web tools.",
    }
}

#[derive(Debug, Default, Clone)]
pub struct Latch {
    pub current: Option<Class>,
    pub exempt_servers: Option<Vec<String>>,
}

pub fn add_exempt_servers(latch: &mut Latch, names: &[String]) {
    if names.is_empty() {
        return;
    }
    let mut list = latch.exempt_servers.clone().unwrap_or_else(|| DEFAULT_EXEMPT.iter().map(|name| name.to_string()).collect());
    for name in names {
        let name = crate::mcp::sanitize(name);
        if !list.contains(&name) {
            list.push(name);
        }
    }
    latch.exempt_servers = Some(list);
}

static SESSION: LazyLock<Mutex<Latch>> = LazyLock::new(Default::default);

pub fn note_exempt_servers(request_value: &Value) {
    let names: Vec<String> = request_value.as_array().map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    add_exempt_servers(&mut SESSION.lock().unwrap_or_else(|error| error.into_inner()), &names);
}

fn rollout_off() -> bool {
    crate::config::growthbook_feature("tengu_doorbell_agave") == Some(Value::Bool(false))
}

pub fn enforcing() -> bool {
    !rollout_off() && crate::policy_limits::enforced(POLICY_KEY)
}

// A session that tracks no downloads never reads `Found` or `Unknown`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Found,
    Unknown,
    None,
}

#[derive(Clone, Copy, Debug)]
pub struct Downloads {
    pub in_reach: Reach,
    pub held: bool,
    pub unread: bool,
    pub from_earlier_download: bool,
}

pub fn judge(latch: &mut Latch, enforcing: bool, kind: Option<Kind>, downloads: Downloads, assumed: Option<Reach>) -> Option<&'static str> {
    let kind = kind?;
    let class = if kind == Kind::Connectors { Class::Connectors } else { Class::Web };
    let takes_latch = kind != Kind::WebWithoutLatching;
    if class == Class::Web {
        let reach = if downloads.in_reach == Reach::Found { Reach::Found } else { assumed.unwrap_or(downloads.in_reach) };
        if reach == Reach::Found || downloads.from_earlier_download || downloads.held {
            if latch.current.is_none() && takes_latch {
                latch.current = Some(Class::Connectors);
            }
            return Some(if !enforcing {
                POLICY_NOT_LEARNED_WEB
            } else if reach == Reach::Found {
                FOUND_IN_FOLDER
            } else if downloads.held {
                MAY_HAVE_REACHED
            } else {
                CONVERSATION_HOLDS_DATA
            });
        }
        if reach == Reach::Unknown && latch.current != Some(Class::Connectors) {
            return Some(if downloads.unread { RECORD_UNREADABLE } else { FOLDER_UNCHECKED });
        }
    }
    if let Some(held) = latch.current {
        if held != class {
            return Some(if enforcing { latched_message(held) } else { POLICY_NOT_LEARNED_CONNECTORS });
        }
    }
    if latch.current.is_none() && takes_latch {
        latch.current = Some(class);
    }
    None
}

pub fn classify(tool: &str, exempt: &[String]) -> Option<Kind> {
    if matches!(tool, "WebSearch" | "WebFetch") {
        return Some(Kind::Web);
    }
    let rest = tool.strip_prefix("mcp__")?;
    let (server, name) = rest.split_once("__")?;
    static CHROME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)^claude[-_](?:for|in)[-_]chrome$").expect("valid pattern"));
    let chrome = CHROME.is_match(server);
    if chrome || matches!(server, "Claude_Preview" | "Claude_Browser") {
        return Some(Kind::Web);
    }
    if exempt.iter().any(|exempt| exempt == server) {
        return matches!(name, "web_fetch" | "web_search").then_some(Kind::Web);
    }
    Some(Kind::Connectors)
}

const UNTRACKED: Downloads = Downloads { in_reach: Reach::None, held: false, unread: false, from_earlier_download: false };

pub fn guard(name: &str) -> Option<crate::tools::ToolOutput> {
    if !enforcing() {
        return None;
    }
    let mut latch = SESSION.lock().unwrap_or_else(|error| error.into_inner());
    let exempt = latch.exempt_servers.clone().unwrap_or_else(|| DEFAULT_EXEMPT.iter().map(|name| name.to_string()).collect());
    let message = judge(&mut latch, true, classify(name, &exempt), UNTRACKED, None)?;
    let mut output = crate::tools::ToolOutput::err(message);
    output.result = Some(Value::String(message.to_string()));
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Downloads = UNTRACKED;

    #[test]
    fn host_names_join_the_default_exempt_list_once_each() {
        let mut latch = Latch::default();
        add_exempt_servers(&mut latch, &["extra".into(), "extra".into(), "ide".into()]);
        let list = latch.exempt_servers.unwrap();
        assert_eq!(list.len(), DEFAULT_EXEMPT.len() + 1);
        assert_eq!(list.last().map(String::as_str), Some("extra"));
        let mut empty = Latch::default();
        add_exempt_servers(&mut empty, &[]);
        assert!(empty.exempt_servers.is_none());
    }

    #[test]
    fn the_first_class_used_takes_the_latch_and_the_other_is_refused() {
        let mut latch = Latch::default();
        assert_eq!(judge(&mut latch, true, Some(Kind::Web), NONE, None), None);
        assert_eq!(latch.current, Some(Class::Web));
        let refused = judge(&mut latch, true, Some(Kind::Connectors), NONE, None);
        assert_eq!(refused, Some(latched_message(Class::Web)));
        assert!(refused.unwrap().starts_with("Connectors are unavailable in this session"));
        assert_eq!(judge(&mut latch, false, Some(Kind::Connectors), NONE, None), Some(POLICY_NOT_LEARNED_CONNECTORS));
    }

    #[test]
    fn web_is_refused_where_connector_files_may_have_reached_the_session() {
        let found = Downloads { in_reach: Reach::Found, ..NONE };
        let mut latch = Latch::default();
        assert_eq!(judge(&mut latch, true, Some(Kind::Web), found, None), Some(FOUND_IN_FOLDER));
        assert_eq!(latch.current, Some(Class::Connectors));
        assert_eq!(judge(&mut Latch::default(), true, Some(Kind::Web), Downloads { held: true, ..NONE }, None), Some(MAY_HAVE_REACHED));
        assert_eq!(judge(&mut Latch::default(), true, Some(Kind::Web), Downloads { from_earlier_download: true, ..NONE }, None), Some(CONVERSATION_HOLDS_DATA));
        assert_eq!(judge(&mut Latch::default(), false, Some(Kind::Web), found, None), Some(POLICY_NOT_LEARNED_WEB));
        let mut kept = Latch::default();
        judge(&mut kept, true, Some(Kind::WebWithoutLatching), found, None);
        assert_eq!(kept.current, None);
    }

    #[test]
    fn an_unchecked_folder_holds_web_back_unless_connectors_already_latched() {
        let unknown = Downloads { in_reach: Reach::Unknown, ..NONE };
        assert_eq!(judge(&mut Latch::default(), true, Some(Kind::Web), unknown, None), Some(FOLDER_UNCHECKED));
        let unread = Downloads { unread: true, ..unknown };
        assert_eq!(judge(&mut Latch::default(), true, Some(Kind::Web), unread, None), Some(RECORD_UNREADABLE));
        let mut connectors = Latch { current: Some(Class::Connectors), exempt_servers: None };
        assert_eq!(judge(&mut connectors, true, Some(Kind::Web), unknown, None), Some(latched_message(Class::Connectors)));
    }

    #[test]
    fn exempt_servers_are_outside_the_classification() {
        let exempt: Vec<String> = DEFAULT_EXEMPT.iter().map(|name| name.to_string()).chain(["extra".to_string()]).collect();
        assert_eq!(classify("WebSearch", &exempt), Some(Kind::Web));
        assert_eq!(classify("mcp__claude-in-chrome__navigate", &exempt), Some(Kind::Web));
        assert_eq!(classify("mcp__extra__lookup", &exempt), None);
        assert_eq!(classify("mcp__extra__web_fetch", &exempt), Some(Kind::Web));
        assert_eq!(classify("mcp__github__issues", &exempt), Some(Kind::Connectors));
        assert_eq!(classify("Read", &exempt), None);
    }
}
