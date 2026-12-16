use std::collections::{HashMap, HashSet};

fn count(text: &str, needle: char) -> usize {
    text.chars().filter(|ch| *ch == needle).count()
}

fn escapes_before(chars: &[char], at: usize) -> usize {
    chars[..at].iter().rev().take_while(|ch| **ch == '\\').count()
}

fn unescaped(text: &str, target: char, last: bool) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut hits = (0..chars.len()).filter(|&at| chars[at] == target && escapes_before(&chars, at) % 2 == 0);
    if last { hits.next_back() } else { hits.next() }
}

enum Shape {
    Bare,
    Malformed,
    Call { tool: String, content: String },
}

fn shape(rule: &str) -> Shape {
    if !rule.contains('(') && !rule.contains(')') {
        return Shape::Bare;
    }
    let open = unescaped(rule, '(', false);
    let close = unescaped(rule, ')', true);
    if open.is_none() && close.is_none() {
        return Shape::Bare;
    }
    let chars: Vec<char> = rule.chars().collect();
    let (Some(open), Some(close)) = (open, close) else { return Shape::Malformed };
    let tool: String = chars[..open].iter().collect();
    if close <= open || close != chars.len() - 1 || tool.contains(['(', ')']) {
        return Shape::Malformed;
    }
    Shape::Call { tool, content: chars[open + 1..close].iter().collect() }
}

fn split(entries: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries {
        if entry.is_empty() {
            continue;
        }
        let mut current = String::new();
        let mut inside = false;
        for ch in entry.chars() {
            match ch {
                '(' => {
                    inside = true;
                    current.push(ch);
                }
                ')' => {
                    inside = false;
                    current.push(ch);
                }
                ',' | ' ' if inside => current.push(ch),
                ',' | ' ' => {
                    if !current.trim().is_empty() {
                        out.push(current.trim().to_string());
                    }
                    current.clear();
                }
                _ => {
                    if !current.is_empty() || !ch.is_whitespace() {
                        current.push(ch);
                    }
                }
            }
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_string());
        }
    }
    out
}

fn pieces(entry: &str) -> Vec<String> {
    let chars: Vec<char> = entry.chars().collect();
    let (mut out, mut start, mut depth, mut stray) = (Vec::new(), 0usize, 0usize, false);
    let mut at = 0;
    while at <= chars.len() {
        let ch = chars.get(at).copied();
        match ch {
            Some('\\') => at += 1,
            Some('(') => depth += 1,
            Some(')') => {
                stray |= depth == 0;
                depth = depth.saturating_sub(1);
            }
            _ if at == chars.len() || (depth == 0 && matches!(ch, Some(',' | ' '))) => {
                if depth == 0 && !stray {
                    out.push(chars[start..at.min(chars.len())].iter().collect::<String>().trim().to_string());
                }
                start = at + 1;
                stray = false;
            }
            _ => {}
        }
        at += 1;
    }
    out
}

fn rejoined(entries: &[String]) -> Vec<String> {
    let split_set: HashSet<String> = split(entries).into_iter().collect();
    let mut kept: Vec<String> = Vec::new();
    for piece in entries.iter().filter(|entry| !entry.is_empty()).flat_map(|entry| pieces(entry)) {
        let Shape::Call { tool, content } = shape(&piece) else { continue };
        let after_close = content.char_indices().any(|(at, ch)| ch == ')' && content[at + 1..].starts_with([' ', ',']));
        let negated = content.trim_start_matches(|ch: char| ch.is_whitespace() || "\u{feff}./~\\".contains(ch)).starts_with('!');
        if tool.is_empty() || !after_close || negated {
            continue;
        }
        let Some(first) = split(std::slice::from_ref(&piece)).into_iter().next() else { continue };
        if split_set.contains(&first) && matches!(shape(&first), Shape::Call { .. }) && !kept.contains(&piece) {
            kept.push(piece);
        }
    }
    kept
}

fn malformed(rule: &str) -> bool {
    match shape(rule) {
        Shape::Malformed => true,
        Shape::Call { tool, .. } if tool.is_empty() => true,
        _ => {
            let cleaned = strip_escapes(rule);
            rule.contains(',') && count(&cleaned, '(') != count(&cleaned, ')')
        }
    }
}

fn strip_escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            chars.next();
        } else {
            out.push(ch);
        }
    }
    out
}

fn shorten(text: &str) -> String {
    if text.chars().count() <= 64 {
        text.to_string()
    } else {
        format!("{}\u{2026}", text.chars().take(63).collect::<String>())
    }
}

fn complete_rule(consequence: &str, setting: &str) -> String {
    format!(
        "doesn't look like a complete rule, so {consequence}. A rule looks like Bash or Bash(git *). Check for a missing \")\", a space before \"(\", or text after \")\". If a \")\" belongs inside your rule, the list may have split there and the quoted text is only part of it: move the whole rule to permissions.{setting} in settings this session reads."
    )
}

pub fn warnings(allowed: &[String], disallowed: &[String], tools: &[String]) -> Vec<String> {
    let mut denied: HashMap<String, i64> = HashMap::new();
    for entry in disallowed {
        for rule in rejoined(std::slice::from_ref(entry)) {
            if !rule.contains(',') && !rule.contains("\\)") {
                for name in split(std::slice::from_ref(&rule)) {
                    *denied.entry(name).or_insert(0) += 1;
                }
            }
        }
    }
    let seen: HashSet<String> = denied.keys().cloned().collect();
    let mut covered = |name: &str| {
        let held = denied.get(name).copied().unwrap_or(0);
        denied.insert(name.to_string(), held - 1);
        held > 0 || (seen.contains(name) && disallowed.iter().any(|entry| entry == name))
    };
    let lists: [(&str, &[String], String); 3] = [
        ("--allowedTools", allowed, complete_rule("this list may allow more or less than you meant", "allow")),
        ("--disallowedTools", disallowed, complete_rule("a tool you meant to block may still run", "deny")),
        (
            "--tools",
            tools,
            "doesn't look like a tool name, so this list may not give you the tools you meant. Use plain names such as Bash or Read, without parentheses."
                .to_string(),
        ),
    ];
    let mut out = Vec::new();
    for (flag, list, message) in lists {
        let bad: Vec<String> = split(list)
            .into_iter()
            .filter(|name| !(flag == "--disallowedTools" && covered(name)) && malformed(name))
            .collect();
        let Some(first) = bad.first() else { continue };
        let more = if bad.len() > 1 { format!(" This list has {} more like it.", bad.len() - 1) } else { String::new() };
        out.push(format!("{flag}: \"{}\" {message}{more}", shorten(first)));
    }
    out
}

const KNOWN_TOOLS: &[&str] = &[
    crate::tools::read_app_message::NAME,
    "Agent", "AgentOutput", "AgentOutputTool", "Artifact", "ArtifactCheck", "ArtifactComments",
    "ArtifactData", "AskUserQuestion", "AutofixPr", "Bash", "BashOutput", "BashOutputTool", "Brief",
    "CronCreate", "CronDelete", "CronList", "DesignSync", "Edit", "EndConversation", "EnterPlanMode",
    "EnterWorktree", "Eval", "ExitPlanMode", "ExitWorktree", "FetchInboxMessage", "Frame", "FrameRead",
    "Glob", "Grep", "KillBash", "KillShell", "LSP", "ListAgents", "ListMcpResources", "ListMcpResourcesTool",
    "ListPeers", "Monitor", "NotebookEdit", "OfferChromeSetup", "Poll", "PowerShell", "Projects",
    "ProposeGoal", "PushNotification", "REPL", "Read", "ReadMcpResource", "ReadMcpResourceDir",
    "ReadMcpResourceDirTool", "ReadMcpResourceTool", "ReadNotifications", "RemoteTrigger", "ReportFindings",
    "ScheduleWakeup", "SendFeedback", "SendMessage", "SendUserFile", "SendUserMessage", "SetGoal",
    "ShareOnboardingGuide", "ShowOnboardingRolePicker", "Skill", "SuggestBackgroundPR", "Task", "TaskCreate",
    "TaskGet", "TaskList", "TaskOutput", "TaskStop", "TaskUpdate", "TeamCreate", "TeamDelete", "TodoWrite",
    "ToolSearch", "WaitForMcpServers", "WebFetch", "WebSearch", "Workflow", "Write",
];

fn rule_tool(rule: &str) -> String {
    match shape(rule) {
        Shape::Call { tool, .. } => tool,
        _ => rule.to_string(),
    }
}

pub struct RuleAdvisory {
    pub line: String,
    pub notice: Option<SecurityNotice>,
}

pub struct SecurityNotice {
    pub text: String,
    seen_key: Option<String>,
}

fn capitalized(behavior: &str) -> String {
    let mut chars = behavior.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn advisory(source: &str, line: String, notice: Option<String>) -> RuleAdvisory {
    let notice = notice.map(|text| {
        let seen_key = matches!(source, "userSettings" | "projectSettings" | "localSettings" | "policySettings")
            .then(|| source_file(source))
            .flatten()
            .map(|file| {
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(format!("{source}\n{}\n{text}", file.display()).as_bytes());
                digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>()
            });
        SecurityNotice { text, seen_key }
    });
    RuleAdvisory { line, notice }
}

pub fn rule_advisories(per_source: &[(String, serde_json::Value)], allowed: &[String], disallowed: &[String]) -> Vec<RuleAdvisory> {
    let rules = |behavior: &'static str| -> Vec<(String, String)> {
        let from_settings = per_source.iter().flat_map(move |(source, settings)| {
            settings
                .pointer(&format!("/permissions/{behavior}"))
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(move |rule| (source.clone(), rule.to_string()))
        });
        let flag = match behavior {
            "allow" => allowed,
            "deny" => disallowed,
            _ => &[],
        };
        from_settings.chain(split(flag).into_iter().map(|rule| ("cliArg".to_string(), rule))).collect()
    };
    let mut out = Vec::new();
    for behavior in ["deny", "ask"] {
        let named = capitalized(behavior);
        for (source, rule) in rules(behavior) {
            let tool = rule_tool(&rule);
            let value = crate::editor_permissions::parse_rule(&rule);
            let shown = crate::editor_permissions::format_rule(&value);
            if tool.starts_with("mcp__") || tool.contains(['_', '*']) || KNOWN_TOOLS.contains(&tool.as_str()) {
                let field = match value.tool.as_str() {
                    "Bash" | "PowerShell" => Some("command"),
                    "Glob" | "Grep" => Some("path"),
                    other => crate::permissions::rule_content_field(other),
                };
                let raw = value.content.as_deref().and_then(|content| content.find(':').filter(|colon| *colon > 0).map(|colon| content[..colon].trim()));
                if let (Some(field), Some(raw)) = (field, raw) {
                    if raw == field {
                        let tool = value.tool.as_str();
                        let advice = match tool {
                            "Grep" => ".".to_string(),
                            "Glob" => " \u{2014} use Read(\u{2026}) to match file-read paths.".to_string(),
                            "Write" | "NotebookEdit" => " \u{2014} use Edit(\u{2026}) to match file-write paths.".to_string(),
                            _ => format!(" \u{2014} use {tool}(\u{2026}) for {tool}'s own matcher."),
                        };
                        let instead = match tool {
                            "Grep" => String::new(),
                            "Glob" => " \u{b7} use Read(\u{2026})".to_string(),
                            "Write" | "NotebookEdit" => " \u{b7} use Edit(\u{2026})".to_string(),
                            _ => format!(" \u{b7} use {tool}(\u{2026})"),
                        };
                        out.push(advisory(
                            &source,
                            format!("Permission {behavior} rule \"{shown}\" targets {field} as a raw string and will not match{advice}"),
                            Some(format!("{named} rule {shown} never matches{instead}")),
                        ));
                    }
                }
                continue;
            }
            out.push(advisory(
                &source,
                format!("Permission {behavior} rule \"{shown}\" matches no known tool \u{2014} check for typos."),
                Some(format!("{named} rule {shown} matches no tool \u{b7} check for typos")),
            ));
        }
    }
    static PARAM_KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("static regex"));
    static DRIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z]:[\\/]").expect("static regex"));
    for behavior in ["allow", "deny", "ask"] {
        for (source, rule) in rules(behavior) {
            let value = crate::editor_permissions::parse_rule(&rule);
            if source == "cliArg" && behavior == "allow" && value.tool == "Glob" {
                continue;
            }
            if let Some(content) = value.content.as_deref() {
                let param = content.find(':').filter(|colon| *colon > 0).is_some_and(|colon| PARAM_KEY.is_match(content[..colon].trim()));
                if param && !DRIVE.is_match(content.trim()) {
                    continue;
                }
            }
            let Some(warning) = crate::editor_permissions::rule_warning(&crate::editor_permissions::format_rule(&value), behavior) else { continue };
            let notice = warning.notice.map(|notice| format!("{} rule {notice}", capitalized(behavior)));
            out.push(advisory(&source, format!("Permission {behavior} rule ({}): {}", source_label(&source, behavior), warning.text), notice));
        }
    }
    out
}

static HELD_NOTICES: std::sync::Mutex<Vec<SecurityNotice>> = std::sync::Mutex::new(Vec::new());

pub fn hold_security_notices(advisories: Vec<RuleAdvisory>) {
    let mut notices = Vec::new();
    for advisory in advisories {
        crate::skills::debug_log_at("WARN", &advisory.line);
        notices.extend(advisory.notice);
    }
    *HELD_NOTICES.lock().unwrap_or_else(|error| error.into_inner()) = notices;
}

pub fn take_security_notices() -> Vec<String> {
    let held = std::mem::take(&mut *HELD_NOTICES.lock().unwrap_or_else(|error| error.into_inner()));
    if held.is_empty() {
        return Vec::new();
    }
    let seen = seen_keys(&crate::config::read_global_root());
    let (lines, keys) = unseen(held, &seen);
    if !keys.is_empty() {
        let _ = crate::config::transact_global(|root| {
            record_seen(root, &keys);
            Ok(())
        });
    }
    lines
}

fn seen_keys(root: &serde_json::Value) -> HashSet<String> {
    root.get("seenSecurityWarnings")
        .and_then(serde_json::Value::as_array)
        .map(|keys| keys.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn unseen(held: Vec<SecurityNotice>, seen: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let shown: Vec<SecurityNotice> = held.into_iter().filter(|notice| notice.seen_key.as_ref().is_none_or(|key| !seen.contains(key))).collect();
    let mut keys: Vec<String> = Vec::new();
    for key in shown.iter().filter_map(|notice| notice.seen_key.clone()) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for notice in shown {
        let text = notice.text.trim().to_string();
        if !lines.contains(&text) {
            lines.push(text);
        }
    }
    (lines, keys)
}

fn record_seen(root: &mut serde_json::Value, keys: &[String]) {
    let Some(object) = root.as_object_mut() else { return };
    let mut recorded: Vec<serde_json::Value> = object
        .get("seenSecurityWarnings")
        .and_then(serde_json::Value::as_array)
        .map(|keys| keys.iter().filter(|key| key.is_string()).cloned().collect())
        .unwrap_or_default();
    let fresh: Vec<serde_json::Value> = keys.iter().filter(|key| !recorded.iter().any(|old| old.as_str() == Some(key.as_str()))).map(|key| serde_json::Value::from(key.as_str())).collect();
    if fresh.is_empty() {
        return;
    }
    recorded.extend(fresh);
    let skip = recorded.len().saturating_sub(256);
    object.insert("seenSecurityWarnings".into(), serde_json::Value::Array(recorded.split_off(skip)));
}

fn source_file(source: &str) -> Option<std::path::PathBuf> {
    if source == "policySettings" {
        return Some(crate::config::managed_settings_path());
    }
    let base = crate::config::settings_base(source)?;
    match source {
        "userSettings" => Some(base.join("settings.json")),
        "projectSettings" => Some(crate::config::project_config_root().unwrap_or(&base).join(".claude/settings.json")),
        "localSettings" => Some(crate::config::local_settings_file(&base)),
        _ => None,
    }
}

fn source_label(source: &str, behavior: &str) -> String {
    match source {
        "cliArg" if behavior == "allow" => "--allowed-tools".to_string(),
        "cliArg" => "--disallowed-tools".to_string(),
        "flagSettings" => "--settings".to_string(),
        "policySettings" => "managed policy settings".to_string(),
        _ => {
            let Some(file) = source_file(source) else { return source.to_string() };
            let absolute = file.display().to_string();
            let relative = std::env::current_dir().ok().and_then(|cwd| pathdiff_relative(&file, &cwd)).unwrap_or_else(|| absolute.clone());
            if relative.len() < absolute.len() { relative } else { absolute }
        }
    }
}

fn pathdiff_relative(file: &std::path::Path, cwd: &std::path::Path) -> Option<String> {
    let file: Vec<_> = file.components().collect();
    let cwd: Vec<_> = cwd.components().collect();
    let shared = file.iter().zip(&cwd).take_while(|(a, b)| a == b).count();
    if shared == 0 {
        return None;
    }
    let mut parts: Vec<String> = std::iter::repeat_n("..".to_string(), cwd.len() - shared).collect();
    parts.extend(file[shared..].iter().map(|part| part.as_os_str().to_string_lossy().into_owned()));
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn an_unclosed_rule_is_named() {
        let found = warnings(&list(&["Bash(("]), &[], &[]);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("--allowedTools: \"Bash((\" doesn't look like a complete rule"));
    }

    fn lines(advisories: Vec<RuleAdvisory>) -> Vec<String> {
        advisories.into_iter().map(|advisory| advisory.line).collect()
    }

    #[test]
    fn unknown_deny_and_ask_rules_are_named_settings_first() {
        let settings = vec![("userSettings".to_string(), serde_json::json!({"permissions": {"deny": ["Bbb", "Bash(rm *)"], "ask": ["Ccc", "mcp__x__y", "A_b"]}}))];
        assert_eq!(
            lines(rule_advisories(&settings, &[], &list(&["Aaa"]))),
            vec![
                "Permission deny rule \"Bbb\" matches no known tool \u{2014} check for typos.",
                "Permission deny rule \"Aaa\" matches no known tool \u{2014} check for typos.",
                "Permission ask rule \"Ccc\" matches no known tool \u{2014} check for typos.",
            ]
        );
    }

    #[test]
    fn well_formed_rules_pass() {
        assert!(warnings(&list(&["Bash(git *)", "Edit", "Read(./x y)"]), &[], &list(&["Bash", "Read"])).is_empty());
    }

    #[test]
    fn a_tool_list_with_parentheses_is_named() {
        let found = warnings(&[], &[], &list(&["Bash(("]));
        assert!(found[0].starts_with("--tools: \"Bash((\" doesn't look like a tool name"));
    }

    #[test]
    fn a_second_bad_entry_is_counted() {
        let found = warnings(&list(&["Bash((", "Edit(("]), &[], &[]);
        assert!(found[0].ends_with("This list has 1 more like it."));
    }

    #[test]
    fn rules_the_validator_warns_about_and_raw_field_rules_are_named_at_start() {
        let settings = vec![(
            "policySettings".to_string(),
            serde_json::json!({"permissions": {"allow": ["Bash(git * main)", "Agent(model:opus)"], "deny": ["Write(/etc/**)", "Bash(command:rm)"]}}),
        )];
        let found = lines(rule_advisories(&settings, &[], &[]));
        assert_eq!(found[0], "Permission deny rule \"Bash(command:rm)\" targets command as a raw string and will not match \u{2014} use Bash(\u{2026}) for Bash's own matcher.");
        assert!(found[1].starts_with("Permission allow rule (managed policy settings): Bash(git * main) has a wildcard before the rest of the command"), "{found:?}");
        assert!(found[2].starts_with("Permission deny rule (managed policy settings): Write(/etc/**) is not matched by file permission checks"), "{found:?}");
        assert_eq!(found.len(), 3, "a param rule is not validated as a pattern: {found:?}");
    }

    #[test]
    fn interactive_notices_are_the_short_forms_and_command_line_rules_are_never_marked_seen() {
        let advisories = rule_advisories(&[], &list(&["Bash(git * main)", "Glob(/etc/**)", "Bash(FOO=* make)"]), &list(&["Write(/etc/**)", "Grep(path:x)"]));
        let shown: Vec<(&str, Option<&str>, bool)> = advisories
            .iter()
            .map(|advisory| (advisory.line.as_str(), advisory.notice.as_ref().map(|notice| notice.text.as_str()), advisory.notice.as_ref().is_some_and(|notice| notice.seen_key.is_some())))
            .collect();
        assert_eq!(shown[0].1, Some("Deny rule Grep(path:x) never matches"));
        assert!(shown[1].0.starts_with("Permission allow rule (--allowed-tools): Bash(git * main) has a wildcard"), "{shown:?}");
        assert_eq!(shown[1].1, Some("Allow rule Bash(git * main) allows any option at its * \u{b7} use an exact value"));
        assert_eq!(shown[2].1, Some("Allow rule Bash(FOO=* make) allows any command at the * in its value \u{b7} use an exact value"));
        assert!(shown[3].0.starts_with("Permission deny rule (--disallowed-tools): Write(/etc/**) is not matched"), "{shown:?}");
        assert_eq!(shown[3].1, Some("Deny rule Write(/etc/**) never matches \u{b7} use Edit(/etc/**)"));
        assert_eq!(shown.len(), 4, "an --allowedTools Glob rule is left out: {shown:?}");
        assert!(shown.iter().all(|(_, _, keyed)| !keyed));
    }

    #[test]
    fn a_settings_rule_notice_shows_once_until_the_rule_changes() {
        let notices = |deny: &str| -> Vec<SecurityNotice> {
            let settings = vec![("policySettings".to_string(), serde_json::json!({"permissions": {"deny": [deny]}}))];
            rule_advisories(&settings, &[], &[]).into_iter().filter_map(|advisory| advisory.notice).collect()
        };
        let mut root = serde_json::json!({});
        let (lines, keys) = unseen(notices("Bbb"), &seen_keys(&root));
        assert_eq!(lines, vec!["Deny rule Bbb matches no tool \u{b7} check for typos".to_string()]);
        assert_eq!(keys.len(), 1);
        record_seen(&mut root, &keys);
        assert_eq!(unseen(notices("Bbb"), &seen_keys(&root)), (Vec::new(), Vec::new()));
        let (lines, keys) = unseen(notices("Bbc"), &seen_keys(&root));
        assert_eq!(lines, vec!["Deny rule Bbc matches no tool \u{b7} check for typos".to_string()]);
        record_seen(&mut root, &keys);
        assert_eq!(root["seenSecurityWarnings"].as_array().map(Vec::len), Some(2));
        let many: Vec<String> = (0..300).map(|n| format!("k{n}")).collect();
        record_seen(&mut root, &many);
        let recorded = root["seenSecurityWarnings"].as_array().unwrap();
        assert_eq!(recorded.len(), 256);
        assert_eq!(recorded.last().and_then(serde_json::Value::as_str), Some("k299"));
    }

    #[test]
    fn an_allow_rule_with_a_star_in_a_variables_value_is_warned_at_start_up() {
        let settings = vec![(
            "flagSettings".to_string(),
            serde_json::json!({"permissions": {
                "allow": ["Bash(PORT=* npm run dev)", "Bash(PORT=3000 npm run dev)", "Bash(A=1 B+=x* ./run*.sh go)"],
                "deny": ["Bash(PORT=* rm -rf)"],
            }}),
        )];
        let advisories = rule_advisories(&settings, &[], &[]);
        let shown: Vec<(&str, Option<&str>)> = advisories.iter().map(|advisory| (advisory.line.as_str(), advisory.notice.as_ref().map(|notice| notice.text.as_str()))).collect();
        assert_eq!(
            shown,
            vec![
                (
                    "Permission allow rule (--settings): Bash(PORT=* npm run dev) has a * in a variable's value. A * also matches spaces, so this rule can also approve a different command that has npm later in the line, without a prompt. Give the variable an exact value instead.",
                    Some("Allow rule Bash(PORT=* npm run dev) allows any command at the * in its value \u{b7} use an exact value"),
                ),
                (
                    "Permission allow rule (--settings): Bash(A=1 B+=x* ./run*.sh go) has a * in a variable's value. A * also matches spaces, so this rule can also approve a different command that has ./run later in the line, without a prompt. Give the variable an exact value instead.",
                    Some("Allow rule Bash(A=1 B+=x* ./run*.sh go) allows any command at the * in its value \u{b7} use an exact value"),
                ),
            ]
        );
    }
}
