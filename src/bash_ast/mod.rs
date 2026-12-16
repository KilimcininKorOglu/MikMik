pub mod jsre;
pub mod parser;
pub mod analyze;
pub mod paths;
pub mod readonly;
pub mod readonly_table;
pub mod sed;
pub mod strip;
pub mod suggest;
pub mod wtf;
pub mod perm;
mod inline_shell;
pub mod perm_flow;
pub mod perm_kvn;
pub mod prompt;
pub mod rm;
pub mod rules;
pub mod bare_git;
pub mod untrusted_checkout;

use std::rc::Rc;

#[derive(Debug)]
pub struct Node {
    pub ty: String,
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub children: Vec<N>,
    pub misreading: Option<&'static str>,
    pub keyword_after_prefix: bool,
}

pub type N = Rc<Node>;

pub enum V2 {
    Clear,
    Ask(String),
}

pub fn v2_verdict(command: &str) -> V2 {
    match analyze::analyze(command) {
        analyze::Outcome::Complex(tc) if tc.reason == "Parse error" && tc.divergent_shape && unclosed_substitution(command) => V2::Ask(UNSURE_READ.to_string()),
        analyze::Outcome::Complex(tc) => V2::Ask(tc.reason),
        analyze::Outcome::Simple(s) => {
            let check = analyze::check_argv(&s.commands, true, Some(s.has_loop));
            if check.ok { V2::Clear } else { V2::Ask(check.reason) }
        }
    }
}

pub const CD_GIT_REASON: &str = "This command changes directory before running a version-control command, which can pick up untrusted hooks or repository configuration from the target directory. Approve only if you trust it.";

pub fn cd_before_git(command: &str) -> bool {
    let analyze::Outcome::Simple(s) = analyze::analyze(command) else { return false };
    let mut moved = false;
    for c in &s.commands {
        match c.argv.first().map(|a| analyze::base_name(a)).as_deref() {
            Some("cd") if c.argv.get(1).is_some_and(|t| t != "." && t != "./") => moved = true,
            Some("git") if moved => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(c: &str) -> Option<String> {
        match v2_verdict(c) {
            V2::Ask(r) => Some(r),
            V2::Clear => None,
        }
    }

    #[test]
    fn parse_differential_reasons_are_the_references() {
        assert_eq!(reason("echo =ls").as_deref(), Some("Contains zsh =cmd equals expansion"));
        assert_eq!(reason("echo $(ls)").as_deref(), Some("A nested command in this command can't be checked before it runs"));
        assert_eq!(reason("cat <<EOF\nhi $X\nEOF").as_deref(), Some("Heredoc with unquoted delimiter undergoes shell expansion"));
        assert_eq!(reason("echo x > a b").as_deref(), Some("Redirect has multiple targets \u{2014} post-redirect args swallowed"));
        assert_eq!(reason("jq -f x .").as_deref(), Some("jq command contains dangerous flags that could execute code or read arbitrary files"));
        assert_eq!(reason("setopt x").as_deref(), Some("Zsh builtin 'setopt' can bypass security checks"));
    }

    #[test]
    fn plain_commands_and_dollar_data_redirects_pass() {
        assert_eq!(reason("ls -la && git status"), None);
        assert_eq!(reason("echo x > notes.txt::$DATA").as_deref(), Some("A variable in this command can't be checked before it runs"));
        assert!(cd_before_git("cd d && git status"));
        assert!(!cd_before_git("git status"));
    }
}

pub const UNSURE_READ: &str = "Claude Code can't be sure it read this command the way the shell will, so it can't rule out a dangerous removal. Read the command, and don't go ahead if you can't tell what it does.";

fn unclosed_substitution(command: &str) -> bool {
    fn walk(n: &Node) -> bool {
        (n.ty == "ERROR" && n.text.starts_with("$(")) || n.children.iter().any(|c| walk(c))
    }
    parser::parse(command).root.is_some_and(|r| walk(&r))
}
