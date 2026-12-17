use super::jsre::lre;
use super::readonly::env_assignment_safe;
use serde_json::{json, Value};
use std::path::Path;

lre!(re_assignment, r"^[A-Za-z_]\w*=", "");
lre!(re_subcommand_word, r"^[a-z][a-z0-9]*(-[a-z0-9]+)*$", "");

const WRAPPERS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "csh", "tcsh", "ksh", "mksh", "dash", "ash", "hush", "rbash", "rsh", "busybox", "toybox", "wsl", "cmd",
    "powershell", "pwsh", "env", "xargs", "command", "builtin", "noglob", "nice", "stdbuf", "nohup", "timeout", "time", "watch", "ionice", "chrt",
    "setsid", "taskset", "strace", "ltrace", "script", "flock", "unshare", "nsenter", "sandbox-exec", "sudo", "doas", "pkexec", "su", "runuser",
];

fn is_wrapper(word: &str) -> bool {
    WRAPPERS.contains(&word.rsplit('/').next().unwrap_or(word))
}

fn words(e: &str) -> Vec<String> {
    e.split_whitespace().map(str::to_string).collect()
}

fn assignment_prefix(tokens: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < tokens.len() && re_assignment().is_match(&tokens[i]) {
        let name = tokens[i].split('=').next().unwrap_or("");
        if !env_assignment_safe(name, &tokens[i][name.len() + 1..]) {
            return None;
        }
        i += 1;
    }
    lre!(re_append, r"^[A-Za-z_]\w*\+=", "");
    if tokens.get(i).is_some_and(|t| re_append().is_match(t)) {
        return None;
    }
    Some(i)
}

fn command_prefix(e: &str) -> Option<String> {
    let o = words(e);
    if o.is_empty() {
        return None;
    }
    let s = assignment_prefix(&o)?;
    let g = &o[s..];
    if g.len() < 2 || is_wrapper(&g[0]) {
        return None;
    }
    if !re_subcommand_word().is_match(&g[1]) {
        return None;
    }
    Some(g[..2].join(" "))
}

fn heredoc_prefix(e: &str) -> Option<String> {
    let at = e.find("<<")?;
    if at == 0 {
        return None;
    }
    let s = e[..at].trim();
    if s.is_empty() {
        return None;
    }
    if let Some(g) = command_prefix(s) {
        return Some(g);
    }
    let h = words(s);
    let y = assignment_prefix(&h)?;
    if y >= h.len() || is_wrapper(&h[y]) {
        return None;
    }
    let out = h[y..(y + 2).min(h.len())].join(" ");
    (!out.is_empty()).then_some(out)
}

pub fn rule(content: String) -> Value {
    json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": content}], "behavior": "allow", "destination": "localSettings"})
}

pub fn rule_for_command(e: &str) -> Vec<Value> {
    super::jsre::checked(|| rule_for_command_inner(e)).unwrap_or_default()
}

fn rule_for_command_inner(e: &str) -> Vec<Value> {
    if let Some(o) = heredoc_prefix(e) {
        return vec![rule(format!("{o} *"))];
    }
    if e.contains('\n') {
        let g = e.split('\n').next().unwrap_or("").trim();
        if !g.is_empty() {
            let prefix = command_prefix(g).unwrap_or_else(|| g.to_string());
            return vec![rule(format!("{prefix} *"))];
        }
    }
    if let Some(s) = command_prefix(e) {
        return vec![rule(format!("{s} *"))];
    }
    vec![rule(e.to_string())]
}

pub fn add_directory(dir: &str) -> Value {
    json!({"type": "addDirectories", "directories": [dir], "destination": "session"})
}

pub fn set_accept_edits() -> Value {
    json!({"type": "setMode", "mode": "acceptEdits", "destination": "session"})
}

pub fn read_rule(dir: &str) -> Option<Value> {
    if dir == "/" {
        return None;
    }
    Some(json!({"type": "addRules", "rules": [{"toolName": "Read", "ruleContent": format!("/{dir}/**")}], "behavior": "allow", "destination": "session"}))
}

pub fn directory_of(path: &str) -> String {
    let p = Path::new(path);
    if p.is_dir() {
        return path.to_string();
    }
    p.parent().map(|d| d.display().to_string()).filter(|d| !d.is_empty()).unwrap_or_else(|| "/".to_string())
}

pub fn with_command_rule(command: &str, list: Vec<Value>, safety_reason: bool) -> Vec<Value> {
    let all_session = list.iter().all(|s| s["destination"] == "session");
    if !list.is_empty() && all_session && !safety_reason {
        let mut v = rule_for_command(command);
        v.extend(list);
        v
    } else {
        list
    }
}
