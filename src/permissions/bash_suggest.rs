use super::{write_display, BashEffect, Mode};
use crate::bash_ast::paths;
use crate::bash_ast::suggest::{add_directory, directory_of, read_rule, rule_for_command, set_accept_edits};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Default, Clone)]
pub struct Facts {
    pub blocked_path: Option<String>,
    pub suggestions: Option<Vec<Value>>,
}

fn refused_operand(command: &str) -> Option<(String, &'static str)> {
    let crate::bash_ast::analyze::Outcome::Simple(simple) = crate::bash_ast::analyze::analyze(command) else { return None };
    let home = super::home_dir().display().to_string();
    simple.commands.iter().find_map(|c| paths::operand_refusal(&c.argv, &home).map(|(_, token, op)| (token, op)))
}

fn path_in(message: &str) -> Option<String> {
    let (_, rest) = message.split_once(" in '")?;
    let (path, _) = rest.rsplit_once("' was blocked")?;
    Some(path.to_string())
}

fn raw(command: &str, effect_of: &dyn Fn(&str) -> BashEffect, cwd: &Path, mode: Mode, depth: usize) -> (Option<Vec<Value>>, Option<String>) {
    match effect_of(command) {
        BashEffect::ReadOnly => (None, None),
        BashEffect::Unknown | BashEffect::Background => (Some(rule_for_command(command)), None),
        BashEffect::Write { path, redirect, .. } => {
            let blocked = write_display(cwd, &path);
            let mut out = vec![add_directory(&directory_of(&blocked))];
            if !redirect && matches!(mode, Mode::Default | Mode::Plan) {
                out.push(set_accept_edits());
            }
            (Some(out), Some(blocked))
        }
        BashEffect::ReadBlocked { message } => match path_in(&message) {
            Some(path) => {
                let dir = directory_of(&path);
                (read_rule(&dir).map(|r| vec![r]), Some(path))
            }
            None => (None, None),
        },
        BashEffect::Refuse { message, reason } => {
            let analyzer = reason.is_none() && matches!(&crate::bash_ast::v2_verdict(command), crate::bash_ast::V2::Ask(r) if r == message.as_ref());
            if analyzer || message.starts_with("Dangerous ") || message.as_ref() == super::RM_UNCHECKED_MSG {
                return (Some(vec![]), None);
            }
            let default_mode = matches!(mode, Mode::Default | Mode::Plan);
            let accept_edits = || if default_mode { vec![set_accept_edits()] } else { vec![] };
            match message.as_ref() {
                m if m == super::CD_ARGS_MSG => (Some(vec![]), None),
                m if m == super::CD_WRITE_MSG => (Some(accept_edits()), None),
                m if m.ends_with("can bypass path validation.") => (Some(accept_edits()), None),
                m if [paths::TILDE_MESSAGE, paths::SHELL_EXPANSION_MESSAGE, paths::BRACE_MESSAGE, paths::GLOB_MESSAGE].contains(&m) => {
                    match refused_operand(command) {
                        // A read command's refusal names the operand and offers nothing.
                        Some((token, "read")) => (None, Some(token)),
                        Some((token, _)) => {
                            let mut out = vec![add_directory(&directory_of(&write_display(cwd, &token)))];
                            out.extend(accept_edits());
                            (Some(out), Some(token))
                        }
                        None => (None, None),
                    }
                }
                _ => (None, None),
            }
        }
        // A part that reads as the same compound again is judged on its own text.
        BashEffect::Subcommands { labels } if depth > 2 || labels.iter().any(|label| label == command) => (Some(rule_for_command(command)), None),
        BashEffect::Subcommands { labels } => {
            let mut rules: Vec<Value> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for label in &labels {
                let (own, _) = raw(label, effect_of, cwd, mode, depth + 1);
                let list = match own {
                    Some(list) if list.iter().any(|s| s["type"] == "addRules" && s["destination"] != "session") => list,
                    _ => rule_for_command(label),
                };
                for entry in list {
                    if entry["type"] != "addRules" {
                        continue;
                    }
                    for r in entry["rules"].as_array().cloned().unwrap_or_default() {
                        let key = r.to_string();
                        if !seen.contains(&key) {
                            seen.push(key);
                            rules.push(r);
                        }
                    }
                }
            }
            rules.truncate(5);
            if rules.is_empty() {
                (None, None)
            } else {
                (Some(vec![json!({"type": "addRules", "rules": rules, "behavior": "allow", "destination": "localSettings"})]), None)
            }
        }
        BashEffect::MultipleCd | BashEffect::CdBlocked { .. } => (None, None),
    }
}

pub fn prompt_facts(command: &str, effect_of: &dyn Fn(&str) -> BashEffect, cwd: &Path, mode: Mode, safety_reason: bool) -> Facts {
    crate::bash_ast::jsre::checked(|| prompt_facts_inner(command, effect_of, cwd, mode, safety_reason))
        .unwrap_or_else(|_| Facts { blocked_path: None, suggestions: Some(Vec::new()) })
}

fn prompt_facts_inner(command: &str, effect_of: &dyn Fn(&str) -> BashEffect, cwd: &Path, mode: Mode, safety_reason: bool) -> Facts {
    let (suggestions, blocked_path) = raw(command, effect_of, cwd, mode, 0);
    let Some(list) = suggestions else { return Facts { blocked_path, suggestions: None } };
    let list = crate::bash_ast::suggest::with_command_rule(command, list, safety_reason);
    Facts { blocked_path, suggestions: Some(list) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::canonical_path;

    fn content(v: &[Value]) -> String {
        v[0]["rules"][0]["ruleContent"].as_str().unwrap().to_string()
    }

    #[test]
    fn rules_are_a_command_prefix_or_the_exact_text() {
        assert_eq!(content(&rule_for_command("install a b")), "install a *");
        assert_eq!(content(&rule_for_command("ls 2>&1 >out")), "ls 2>&1 >out");
        assert_eq!(content(&rule_for_command("sh script.sh")), "sh script.sh");
        assert_eq!(content(&rule_for_command("echo a | tee f")), "echo a *");
        assert_eq!(content(&rule_for_command("cat > out.txt <<'EOF'\nhi\nEOF")), "cat > *");
        assert_eq!(content(&rule_for_command("a\nb")), "a *");
    }

    #[test]
    fn unsafe_environment_prefixes_leave_the_exact_text() {
        assert_eq!(content(&rule_for_command("PATH=/tmp ls")), "PATH=/tmp ls");
        assert_eq!(content(&rule_for_command("LANG=C git status")), "git status *");
    }

    #[test]
    fn directory_rules_follow_the_blocked_path() {
        let _ = canonical_path(Path::new("/"));
        assert!(read_rule("/").is_none());
        assert_eq!(read_rule("/private/tmp").unwrap()["rules"][0]["ruleContent"], "//private/tmp/**");
    }
}
