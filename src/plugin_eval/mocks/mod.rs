pub(crate) mod expect;
pub(crate) mod js;
pub(crate) mod load;
pub(crate) mod monitor;
pub(crate) mod record;
pub(crate) mod relay;
pub(crate) mod responder;
pub(crate) mod standin;
pub(crate) mod template;
pub(crate) mod wiring;

use crate::util::string_enum;
use super::Refusal;

pub(crate) const ABORT_MARKER: &str = "eval aborted by mock";
pub(crate) const RELAY_FAILED: &str = "mock agent responder failed";
pub(crate) const REAL_SERVER_REFUSAL: &str = "Plugin eval refused this call because the tool is mocked and its name leads to the real MCP server ";
pub(crate) const MOCK_CONFIG_FILE: &str = "mocks.json";
pub(crate) const RECORDINGS_DIR: &str = "mock-recordings";
pub(crate) const REPLAY_DIR: &str = ".replay";
pub(crate) const STAND_IN_FLAG: &str = "--eval-mock-server";

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum ResponderKind {
        Fixed = "fixed",
        Agent = "agent",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unenumerable {
    pub(crate) dir_name: String,
    pub(crate) reason: UnenumerableReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnenumerableReason {
    Archive,
    Folder,
    Manifest,
    Mcpb,
}

impl UnenumerableReason {
    pub(crate) fn explain(self) -> &'static str {
        match self {
            UnenumerableReason::Archive => "it is an archive the child extracts",
            UnenumerableReason::Folder => "it cannot be listed, or an entry may lead to another host",
            UnenumerableReason::Manifest => "its manifest does not load",
            UnenumerableReason::Mcpb => "it declares them through an MCPB bundle",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MockErrorKind {
    Plain,
    Unenumerable(Unenumerable),
    ManagedEnv,
    PolicyBlocked,
    WithholdPolicy,
    EnterpriseExclusive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MockError {
    pub(crate) kind: MockErrorKind,
    pub(crate) message: String,
    pub(crate) telemetry: Option<String>,
    pub(crate) code: Option<String>,
}

impl MockError {
    pub(crate) fn new(message: impl Into<String>, telemetry: impl Into<String>) -> Self {
        MockError { kind: MockErrorKind::Plain, message: message.into(), telemetry: Some(telemetry.into()), code: None }
    }

    pub(crate) fn plain(message: impl Into<String>) -> Self {
        MockError { kind: MockErrorKind::Plain, message: message.into(), telemetry: None, code: None }
    }

    pub(crate) fn of_kind(kind: MockErrorKind, message: impl Into<String>, telemetry: impl Into<String>) -> Self {
        MockError { kind, message: message.into(), telemetry: Some(telemetry.into()), code: None }
    }

    pub(crate) fn is_refusal(&self) -> bool {
        self.telemetry.is_some()
    }

    pub(crate) fn is_policy(&self) -> bool {
        matches!(self.kind, MockErrorKind::ManagedEnv | MockErrorKind::PolicyBlocked | MockErrorKind::WithholdPolicy | MockErrorKind::EnterpriseExclusive)
    }

    pub(crate) fn into_refusal(self) -> Refusal {
        Refusal { message: self.message, telemetry: self.telemetry, code: self.code }
    }
}

impl From<Refusal> for MockError {
    fn from(refusal: Refusal) -> Self {
        MockError { kind: MockErrorKind::Plain, message: refusal.message, telemetry: refusal.telemetry, code: refusal.code }
    }
}

impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl MockError {
    pub(crate) fn with_code(mut self, code: Option<String>) -> Self {
        self.code = code;
        self
    }
}

impl std::error::Error for MockError {}

impl From<MockError> for Refusal {
    fn from(error: MockError) -> Self {
        error.into_refusal()
    }
}

pub(crate) fn random_hex(bytes: usize) -> String {
    use ring::rand::SecureRandom;
    let mut buffer = vec![0u8; bytes];
    ring::rand::SystemRandom::new().fill(&mut buffer).expect("system random source");
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn unforgeable(text: &str) -> String {
    let trimmed = text.trim_start_matches(js::is_js_space);
    let forged = [ABORT_MARKER, "MCP server \"", "MCP error -32000: Connection closed", REAL_SERVER_REFUSAL].iter().any(|prefix| trimmed.starts_with(prefix));
    if forged { format!("| {trimmed}") } else { text.to_string() }
}

pub(crate) fn name_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            for _ in 0..ch.len_utf16() {
                out.push('_');
            }
        }
    }
    if name.starts_with("claude.ai ") {
        let mut collapsed = String::with_capacity(out.len());
        for ch in out.chars() {
            if !(ch == '_' && collapsed.ends_with('_')) {
                collapsed.push(ch);
            }
        }
        let trimmed = collapsed.strip_prefix('_').unwrap_or(&collapsed);
        let trimmed = trimmed.strip_suffix('_').unwrap_or(trimmed);
        return trimmed.to_string();
    }
    out
}

pub(crate) fn server_prefix(server: &str) -> String {
    format!("mcp__{}__", name_segment(server))
}

pub(crate) fn tool_full_name(server: &str, tool: &str) -> String {
    format!("{}{}", server_prefix(server), name_segment(tool))
}

pub(crate) fn cut_with_count(text: &str, limit: usize) -> String {
    let length = js::units(text);
    if length > limit {
        format!("{}\u{2026} [{} more characters omitted]", js::cut(text, limit), length - limit)
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_follow_the_mcp_segment_rules() {
        assert_eq!(tool_full_name("plugin:gh:github", "list_issues"), "mcp__plugin_gh_github__list_issues");
        assert_eq!(name_segment("a😀b"), "a__b");
        assert_eq!(name_segment("claude.ai My  Drive"), "claude_ai_My_Drive");
        assert_eq!(cut_with_count("abcdef", 4), "abcd\u{2026} [2 more characters omitted]");
    }
}
