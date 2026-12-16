pub mod deliver;
pub mod digest;
pub mod hub;
pub mod report;
pub mod tap;

pub const STEWARD_REFUSAL: &str = "observer agents are switched on in this session (CLAUDE_CODE_EXPERIMENTAL_OBSERVER_AGENTS), and Claude Code starts them with no tool call, out of reach of the checks that limit a watch. To watch, unset that variable, in your shell or in a settings file, and start Claude Code again";
pub const STATUS_REASON: &str = "observer agents are switched on";

pub fn steward_refusal() -> Option<&'static str> {
    crate::config::observer_agents_enabled().then_some(STEWARD_REFUSAL)
}
