use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use super::{managed_permission_rules_only, Decision, Mode, PermissionPolicy, Rule};
use crate::config;
use crate::editor_edits::Source;
use crate::editor_permissions::{current_tool_name, format_rule, parse_rule, rule_is_valid, RuleValue};
use crate::tools::Runtime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    File(Source),
    Session,
    Cli,
}

impl Destination {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "session" => Self::Session,
            "cliArg" => Self::Cli,
            _ => Self::File(Source::parse(value)?),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::File(source) => source.name(),
            Self::Session => "session",
            Self::Cli => "cliArg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edit {
    Add,
    Replace,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Change {
    Rules { edit: Edit, behavior: Decision, values: Vec<String> },
    Directories { remove: bool, paths: Vec<PathBuf> },
    Mode(Mode),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUpdate {
    destination: Destination,
    change: Change,
}

fn rule_key(behavior: &Decision) -> &'static str {
    match behavior {
        Decision::Allow => "allow",
        Decision::Ask => "ask",
        Decision::Deny => "deny",
    }
}

impl HostUpdate {
    pub(crate) fn parse(value: &Value) -> Option<Self> {
        let destination = Destination::parse(value.get("destination")?.as_str()?)?;
        let change = match value.get("type")?.as_str()? {
            op @ ("addRules" | "replaceRules" | "removeRules") => {
                let edit = match op {
                    "addRules" => Edit::Add,
                    "replaceRules" => Edit::Replace,
                    _ => Edit::Remove,
                };
                let behavior = match value.get("behavior")?.as_str()? {
                    "allow" => Decision::Allow,
                    "ask" => Decision::Ask,
                    "deny" => Decision::Deny,
                    _ => return None,
                };
                let values = value.get("rules")?.as_array()?.iter().map(|rule| {
                    let tool = rule.get("toolName")?.as_str()?;
                    if tool.is_empty() || tool.contains(['(', ')', '\0']) || tool.chars().any(char::is_whitespace) {
                        return None;
                    }
                    let content = match rule.get("ruleContent") {
                        None => None,
                        Some(content) => Some(content.as_str()?).filter(|content| !content.is_empty() && *content != "*").map(str::to_owned),
                    };
                    let rule = format_rule(&RuleValue { tool: current_tool_name(tool).to_owned(), content });
                    if rule.contains('\0') || (edit != Edit::Remove && !rule_is_valid(&rule, rule_key(&behavior))) {
                        return None;
                    }
                    Some(rule)
                }).collect::<Option<Vec<_>>>()?;
                Change::Rules { edit, behavior, values }
            }
            op @ ("addDirectories" | "removeDirectories") => {
                let paths = value.get("directories")?.as_array()?.iter().map(|dir| {
                    let path = dir.as_str()?;
                    (!path.trim().is_empty() && !path.contains('\0')).then(|| PathBuf::from(path))
                }).collect::<Option<Vec<_>>>()?;
                Change::Directories { remove: op == "removeDirectories", paths }
            }
            "setMode" => {
                let name = value.get("mode")?.as_str()?;
                let mode = Mode::parse(name)?;
                if mode.as_str() != name { return None; }
                Change::Mode(mode)
            }
            _ => return None,
        };
        Some(Self { destination, change })
    }

    pub(crate) fn persistent_grant(&self) -> bool {
        matches!(self.destination, Destination::File(_))
            && matches!(self.change, Change::Rules { edit: Edit::Add | Edit::Replace, .. } | Change::Directories { remove: false, .. })
    }

    pub(crate) fn not_saved_notice(&self, rt: &Runtime) -> Option<&'static str> {
        let Destination::File(file) = self.destination else { return None };
        let Change::Rules { edit: Edit::Add | Edit::Replace, behavior: Decision::Allow, values } = &self.change else { return None };
        let sources = config::settings_sources();
        let cwd = rt.cwd();
        values.iter().find_map(|rule| session_only_reason(rule, file, &sources, &cwd)).map(not_saved_text)
    }

    pub(crate) fn apply(&self, rt: &Runtime) -> Result<()> {
        let sources = config::settings_sources();
        let managed = managed_permission_rules_only(&sources);
        let cwd = rt.cwd();
        let source = self.destination.name();
        match &self.change {
            Change::Rules { edit, behavior, values } => {
                if managed && (matches!(self.destination, Destination::File(_)) || (*behavior == Decision::Allow && *edit != Edit::Remove)) {
                    bail!("only managed permission rules may be changed");
                }
                if let Destination::File(file) = self.destination {
                    let (kept, session): (Vec<String>, Vec<String>) = if *behavior == Decision::Allow && *edit != Edit::Remove {
                        let (kept, held): (Vec<&String>, Vec<&String>) =
                            values.iter().partition(|rule| session_only_reason(rule, file, &sources, &cwd).is_none());
                        let session = held
                            .into_iter()
                            .filter(|rule| !parse_rule(rule).content.as_deref().is_some_and(claude_folder_grant))
                            .cloned()
                            .collect();
                        (kept.into_iter().cloned().collect(), session)
                    } else {
                        (values.clone(), Vec::new())
                    };
                    if !session.is_empty() {
                        rt.policy.lock().unwrap_or_else(|error| error.into_inner()).edit_host_rules(behavior, "session", Edit::Add, &session);
                    }
                    if kept.is_empty() && *edit == Edit::Add {
                        return Ok(());
                    }
                    let key = rule_key(behavior);
                    if config::edit_permission_setting(&cwd, file, key, |old| edit_list(old, *edit, &kept, canonical_rule))? {
                        config::reload_settings();
                    }
                    if *behavior == Decision::Allow && *edit == Edit::Remove {
                        rt.policy.lock().unwrap_or_else(|error| error.into_inner()).edit_host_rules(behavior, "session", *edit, values);
                    }
                } else {
                    rt.policy.lock().unwrap_or_else(|error| error.into_inner()).edit_host_rules(behavior, source, *edit, values);
                }
            }
            Change::Directories { remove, paths } => {
                // Resolve both operations the same way so a relative grant can be revoked.
                let paths: Vec<_> = paths.iter().map(|dir| config::normalize_lexically(&cwd.join(dir))).collect();
                if let Destination::File(file) = self.destination {
                    if managed { bail!("only managed working directories may be changed"); }
                    let names: Vec<_> = paths.iter().map(|path| path.to_string_lossy().into_owned()).collect();
                    if config::edit_permission_setting(&cwd, file, "additionalDirectories", |old| {
                        edit_list(old, if *remove { Edit::Remove } else { Edit::Add }, &names, |path| {
                            config::normalize_lexically(&cwd.join(path)).to_string_lossy().into_owned()
                        })
                    })? {
                        config::reload_settings();
                    }
                } else {
                    if managed && !*remove { bail!("only managed working directories may be changed"); }
                    let configured = |path: &Path| sources.iter().any(|(_, settings)| {
                        settings.pointer("/permissions/additionalDirectories").and_then(Value::as_array).into_iter().flatten()
                            .filter_map(Value::as_str).any(|dir| config::normalize_lexically(&cwd.join(dir)) == path)
                    });
                    let (added, removed, all) = {
                        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                        let (mut added, mut removed) = (Vec::new(), Vec::new());
                        for path in paths {
                            if *remove {
                                let held = policy.host_directory_sources.get(&path).copied();
                                if held == Some(source) {
                                    policy.host_directory_sources.remove(&path);
                                    if !configured(&path) {
                                        policy.additional_dirs.retain(|dir| dir != &path);
                                        removed.push(path);
                                    }
                                }
                            } else if !policy.additional_dirs.contains(&path) {
                                policy.host_directory_sources.insert(path.clone(), source);
                                policy.additional_dirs.push(path.clone());
                                added.push(path);
                            }
                        }
                        if added.is_empty() && removed.is_empty() { return Ok(()); }
                        (added, removed, policy.additional_dirs.clone())
                    };
                    crate::agent::announce_directories(rt, &added, &removed, &all);
                }
            }
            Change::Mode(mode) => {
                let bypass_disabled = sources.iter().rev().find_map(|(_, settings)| {
                    settings.pointer("/permissions/disableBypassPermissionsMode")
                }).and_then(Value::as_str) == Some("disable");
                {
                    let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                    if *mode == Mode::BypassPermissions && (!policy.bypass_available || bypass_disabled) {
                        bail!("bypass permissions mode is unavailable");
                    }
                    if *mode == Mode::Auto && crate::tui::auto_gate::entry_refusal(
                        &rt.model.lock().unwrap_or_else(|error| error.into_inner())
                    ).is_some() {
                        bail!("auto permissions mode is unavailable");
                    }
                }
                if let Destination::File(file) = self.destination {
                    if *mode != Mode::BypassPermissions {
                        config::edit_permission_setting(&cwd, file, "defaultMode", |_| Ok(Some(json!(mode.as_str()))))?;
                    }
                }
                let plan_file = {
                    let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                    let previous = policy.mode;
                    if previous == *mode { return Ok(()); }
                    policy.plan_return = (*mode == Mode::Plan).then_some(previous);
                    policy.mode = *mode;
                    policy.settle_auto_strip();
                    crate::turn_reminders::note_mode(previous, *mode);
                    *mode == Mode::Plan && policy.plan_file.is_none()
                };
                if let Ok(mut session) = rt.session.lock() {
                    if let Some(session) = session.as_mut() {
                        if plan_file {
                            let path = session.ensure_plan_path(None);
                            let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                            if policy.plan_file.is_none() {
                                policy.plan_file = Some(path);
                            }
                        }
                        session.set_permission_mode(mode.as_str());
                    }
                }
            }
        }
        Ok(())
    }
}

fn canonical_rule(rule: &str) -> String {
    format_rule(&parse_rule(rule))
}

fn edit_list(old: Option<&Value>, edit: Edit, values: &[String], canonical: impl Fn(&str) -> String) -> Result<Option<Value>> {
    let mut entries = match old {
        None => Vec::new(),
        Some(Value::Array(entries)) if entries.iter().all(Value::is_string) => entries.clone(),
        _ => bail!("the permission list in settings is not an array of strings"),
    };
    match edit {
        Edit::Replace => entries = values.iter().map(|value| json!(value)).collect(),
        Edit::Remove => entries.retain(|entry| !values.contains(&canonical(entry.as_str().unwrap()))),
        Edit::Add => {
            for value in values {
                if !entries.iter().any(|entry| canonical(entry.as_str().unwrap()) == *value) {
                    entries.push(json!(value));
                }
            }
        }
    }
    let next = Value::Array(entries);
    Ok((old != Some(&next) && (old.is_some() || next.as_array().is_some_and(|entries| !entries.is_empty()))).then_some(next))
}

pub(crate) fn not_saved_text(reason: &str) -> &'static str {
    match reason {
        "holds_secret" => "Allowed for this session only. The rule looks like it contains a secret, so it isn\u{2019}t saved to settings.",
        "scan_failed" => "Allowed for this session only. The rule couldn\u{2019}t be checked for secrets, so it isn\u{2019}t saved to settings.",
        _ => "Allowed for this session only. Git tracks .claude/settings.local.json, so the rule isn\u{2019}t saved there.",
    }
}

pub(crate) fn session_only_reason(rule: &str, destination: Source, sources: &[(String, Value)], cwd: &Path) -> Option<&'static str> {
    let reason = match crate::bash_ast::jsre::checked(|| holds_secret(rule)) {
        Err(()) => "scan_failed",
        Ok(true) => "holds_secret",
        Ok(false) if destination == Source::Local && config::local_settings_tracked(cwd) => "tracked_by_git",
        Ok(false) => return None,
    };
    let saved = sources
        .iter()
        .find(|(name, _)| name == destination.name())
        .and_then(|(_, settings)| settings.pointer("/permissions/allow"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|entry| entry.as_str() == Some(rule)));
    (!saved).then_some(reason)
}

fn claude_folder_grant(content: &str) -> bool {
    (content.starts_with("/.claude/") || content.starts_with("~/.claude/")) && !content.contains("..") && content.ends_with("/**")
}

fn holds_secret(rule: &str) -> bool {
    use crate::bash_ast::jsre::{re, Re};
    use std::sync::LazyLock;
    static QUOTED: LazyLock<Re> = LazyLock::new(|| re(r#"'([^'\s]*[^'\s:])'(?!:\s)|'(?=-)"#, ""));
    static SPELLINGS: LazyLock<Vec<Re>> = LazyLock::new(|| {
        let names = "(?:password|passwd|passphrase|_pass|(?<![a-z])(?<!--)secret(?:[_-]?key(?:_base)?)?|(?<!max[_-])(?<!min[_-])(?<!next[_-])(?<!starting[_-])(?<!page[_-])(?<!continuation[_-])token|api[_-]?key|access[_-]?key|private[_-]?key)";
        let flag_names = names.replace("|private[_-]?key", "");
        let value = r#"(?:\$?["'])*(?!\d+:\d|op://)[^\s"'$`%*<({|;&~./=-]"#;
        vec![
            re(&format!("{names}={value}"), "i"),
            re(&format!(r"\$env:\w{{0,40}}?{names}\s*=\s*{value}"), "i"),
            re(&format!(r#"{names}["']\s*:\s*{value}"#), "i"),
            re(&format!(r"--(?!no-)[\w-]{{0,40}}{flag_names}\s+{value}"), "i"),
            re(&format!(r#"--[\w-]{{0,40}}private[_-]?key\s+(?!(?=\S{{1,39}}(?:\s|$))\S*[/.]|\S{{0,300}}\.(?:pem|key|p8|p12|pfx|der)(?:["')\s]|$)){value}"#), "i"),
            re(&format!(r"(?:authorization:\s*(?:(?:bearer|basic|token|apikey)\s+|(?!(?:bearer|basic|token|apikey)\b))|api-key:\s*|token:\s+){value}"), "i"),
            re(&format!(r"\bsshpass\s+-p\s*{value}"), ""),
            re(&format!(r"\b(?:mysql|mysqldump|mysqladmin|mariadb)\b[^|;&]{{0,400}}?\s-p{value}"), ""),
            re(&format!(r"\bredis-cli\b[^|;&]{{0,400}}?\s(?:-a|--pass)\s+{value}"), ""),
            re(&format!(r"\bdocker\s+login\b[^|;&]{{0,400}}?\s-p\s*{value}"), ""),
            re(&format!(r#"\bcurl\b[^|;]{{0,400}}?\s(?:-u|--user)[\s=]*["']?[^\s:"'$]{{1,100}}:{value}"#), ""),
        ]
    });
    let parsed = parse_rule(rule);
    let text = format!("{} {}", parsed.tool, parsed.content.as_deref().unwrap_or(""));
    let unquoted = QUOTED.replace_all(&text, "$1");
    [text.as_str(), unquoted.as_str()]
        .iter()
        .any(|text| crate::agentview::contains_secret(text) || text.contains('\0') && crate::agentview::contains_secret(&text.replace('\0', "")) || SPELLINGS.iter().any(|pattern| pattern.is_match(text)))
}

impl PermissionPolicy {
    /// Allow rules set aside in plan or auto mode follow the edit too: a
    /// removed or replaced one is not given back on leaving, and an added one
    /// that skips the classifier is set aside with them (2.1.337 `Ca` in
    /// `replaceRules`/`removeRules`, chunk@331768537 `[337-flow]`; paired
    /// `sdk10`–`sdk15`).
    fn edit_host_rules(&mut self, behavior: &Decision, source: &'static str, edit: Edit, values: &[String]) {
        let (list, mut stripped) = match behavior {
            Decision::Allow => (&mut self.allow, self.stripped_dangerous.as_mut()),
            Decision::Ask => (&mut self.ask, None),
            Decision::Deny => (&mut self.deny, None),
        };
        let kept = |rule: &Rule| match edit {
            Edit::Replace => rule.source != source,
            Edit::Remove => rule.source != source || !values.contains(&canonical_rule(&rule.raw)),
            Edit::Add => true,
        };
        let count = list.len();
        list.retain(|rule| kept(rule));
        let held = stripped.as_ref().map_or(0, |stripped| stripped.len());
        if let Some(stripped) = stripped.as_mut() {
            stripped.retain(|rule| kept(rule));
        }
        let removed = count != list.len() || held != stripped.as_ref().map_or(0, |stripped| stripped.len());
        if edit != Edit::Remove {
            for value in values {
                let present = |rule: &Rule| rule.source == source && canonical_rule(&rule.raw) == *value;
                if list.iter().any(present) || stripped.as_ref().is_some_and(|stripped| stripped.iter().any(present)) {
                    continue;
                }
                let rule = Rule { source, ..Rule::parse(value) };
                match stripped.as_mut() {
                    Some(stripped) if super::dangerous_allow_rule(&rule) => super::set_aside(stripped, rule),
                    _ => list.push(rule),
                }
            }
        }
        let changed = removed || count != list.len();
        if changed {
            self.settle_rule_bases();
            if *behavior == Decision::Deny {
                self.notify_schema_rules_changed();
                crate::mcp::replace_tool_denials(&self.deny);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{claude_folder_grant, holds_secret, Decision, Edit};
    use crate::permissions::{Mode, PermissionPolicy, Verdict};
    use serde_json::json;

    const PYTHON_RULE: &str = "Bash(python3:*)";

    struct Held {
        cwd: std::path::PathBuf,
    }

    impl Held {
        fn new() -> Self {
            let cwd = std::env::temp_dir().join(format!("held-grant-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&cwd).unwrap();
            Self { cwd: crate::platform::canonicalize(&cwd).unwrap() }
        }

        fn policy(&self, mode: Mode) -> PermissionPolicy {
            let mut policy = PermissionPolicy::new(mode, &[], &[], &[], self.cwd.clone(), vec![], false);
            policy.shell_ready = true;
            policy.model = "claude-opus-4-8".into();
            policy.settle_auto_strip();
            policy
        }

        fn runs(&self, policy: &PermissionPolicy, command: &str) -> bool {
            matches!(policy.judge_at(&self.cwd, "Bash", &json!({"command": command})), Verdict::Allow(_))
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.cwd);
        }
    }

    fn switch(policy: &mut PermissionPolicy, mode: Mode) {
        policy.plan_return = (mode == Mode::Plan).then_some(policy.mode);
        policy.mode = mode;
        policy.settle_auto_strip();
    }

    // 2.1.346 (paired `sdk1`, `sdk10`–`sdk14`): a session `Bash(python3:*)`
    // rule a host adds while plan or auto mode sets such rules aside, or just
    // before `set_permission_mode` switches there, does not run python3, and
    // runs it once the session leaves for default mode.
    #[test]
    fn a_dangerous_rule_granted_in_plan_or_auto_mode_is_set_aside_until_leaving() {
        let held = Held::new();
        let python = "python3 -c 'print(2)'";
        for mode in [Mode::Plan, Mode::Auto] {
            for host_first in [true, false] {
                let mut policy = held.policy(Mode::Default);
                if host_first {
                    policy.edit_host_rules(&Decision::Allow, "session", Edit::Add, &[PYTHON_RULE.into()]);
                    switch(&mut policy, mode);
                } else {
                    switch(&mut policy, mode);
                    policy.edit_host_rules(&Decision::Allow, "session", Edit::Add, &[PYTHON_RULE.into()]);
                }
                assert!(matches!(policy.judge_at(&held.cwd, "Bash", &json!({"command": python})), Verdict::Classify), "{mode:?} {host_first}");
                switch(&mut policy, Mode::Default);
                assert!(held.runs(&policy, python), "{mode:?} {host_first}");
            }
            let mut policy = held.policy(mode);
            policy.add_rule(&Decision::Allow, PYTHON_RULE.into(), "session");
            policy.add_rule(&Decision::Allow, "Bash(rm:*)".into(), "session");
            assert!(!held.runs(&policy, python), "{mode:?}");
            assert!(held.runs(&policy, "rm -f gone"), "{mode:?}");
            switch(&mut policy, Mode::Default);
            assert!(held.runs(&policy, python), "{mode:?}");
        }
    }

    // 2.1.346 (paired `sdk15`, `sdk16`): a set-aside session rule the host
    // removes, or replaces with another, is not given back on leaving.
    #[test]
    fn a_set_aside_rule_the_host_removes_or_replaces_stays_gone() {
        let held = Held::new();
        for mode in [Mode::Plan, Mode::Auto] {
            let mut policy = held.policy(Mode::Default);
            policy.edit_host_rules(&Decision::Allow, "session", Edit::Add, &[PYTHON_RULE.into()]);
            switch(&mut policy, mode);
            policy.edit_host_rules(&Decision::Allow, "session", Edit::Remove, &[PYTHON_RULE.into()]);
            switch(&mut policy, Mode::Default);
            assert!(!held.runs(&policy, "python3 -c 'print(3)'"), "{mode:?}");
            let mut policy = held.policy(Mode::Default);
            policy.edit_host_rules(&Decision::Allow, "session", Edit::Add, &[PYTHON_RULE.into()]);
            switch(&mut policy, mode);
            policy.edit_host_rules(&Decision::Allow, "session", Edit::Replace, &["Bash(perl:*)".into()]);
            switch(&mut policy, Mode::Default);
            assert!(!held.runs(&policy, "python3 -c 'print(3)'"), "{mode:?}");
            assert!(held.runs(&policy, "perl -e 1"), "{mode:?}");
        }
    }

    // A skill's allowed tools set aside on entering auto mode end with the
    // turn (2.1.337 `dxe`, chunk@328922700 `[337-flow]`).
    #[test]
    fn a_set_aside_turn_rule_is_not_given_back_after_its_turn() {
        let held = Held::new();
        let mut policy = held.policy(Mode::Default);
        policy.add_turn_rules(&[PYTHON_RULE.into()], &[]);
        switch(&mut policy, Mode::Auto);
        policy.drop_turn_rules();
        switch(&mut policy, Mode::Default);
        assert!(!held.runs(&policy, "python3 -c 'print(1)'"));
    }

    #[test]
    fn regex_failure_keeps_unscanned_rules_out_of_settings() {
        let reason = crate::bash_ast::jsre::fail_next(|| {
            super::session_only_reason("Bash(npm test)", super::Source::User, &[], std::path::Path::new("/fixture"))
        });
        assert_eq!(reason, Some("scan_failed"));
    }

    #[test]
    fn allow_rules_holding_a_secret_are_kept_out_of_settings() {
        assert!(holds_secret("Bash(export API_KEY=abc123)"));
        assert!(holds_secret("Bash(curl -H 'Authorization: Bearer abc123' https://x.test)"));
        assert!(holds_secret("Bash(mysql -u root -phunter2 db)"));
        assert!(holds_secret("Bash(deploy --api-key abc123)"));
        assert!(!holds_secret("Bash(npm test)"));
        assert!(!holds_secret("Bash(ssh --private-key ~/.ssh/id_ed25519)"));
        assert!(claude_folder_grant("~/.claude/skills/**"));
        assert!(!claude_folder_grant("~/.claude/../x/**"));
    }
}
