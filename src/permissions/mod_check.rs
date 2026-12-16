use serde_json::{json, Map, Value};

use super::{Denial, Verdict};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Approver {
    Host,
    Person,
    Nobody,
}

impl Approver {
    pub(crate) fn of(host: bool, interactive: bool, dont_ask: bool, deny_instead_of_prompting: bool) -> Self {
        let refused = dont_ask || deny_instead_of_prompting;
        if host && !refused {
            Approver::Host
        } else if refused || !interactive && !host {
            Approver::Nobody
        } else {
            Approver::Person
        }
    }

    fn name(self) -> Option<&'static str> {
        match self {
            Approver::Host => Some("host"),
            Approver::Person => Some("person"),
            Approver::Nobody => None,
        }
    }
}

impl super::PermissionPolicy {
    pub(crate) fn tool_check_ceiling(&self, tool: &str) -> Option<&'static str> {
        if !super::is_mcp(tool) {
            return None;
        }
        let limit = crate::mcp::effective_max_permission(tool);
        let managed = || {
            self.deny.iter()
                .filter(|rule| rule.source == "policySettings" || rule.source == "mcpServerPolicy" && limit.is_none())
                .any(|rule| rule.spec.is_none() && rule.matches_deny(tool, &Value::Null))
        };
        // A tool with no setting of its own takes its connector's block.
        if limit.is_none() && crate::mcp::connector_limit(tool) == Some("blocked") {
            return Some("deny");
        }
        match limit.as_deref() {
            Some("blocked") => Some("deny"),
            _ if managed() => Some("deny"),
            _ if crate::mcp::ceiling_asks(tool) => Some("ask"),
            _ => None,
        }
    }

    pub(crate) fn own_call_ceiling(
        &self,
        cwd: &std::path::Path,
        tool: &str,
        input: &Value,
        refused_input: impl FnOnce() -> bool,
        search_reached: impl FnOnce(&super::PermissionPolicy) -> bool,
    ) -> Option<OwnCeiling> {
        let managed: Vec<super::Rule> = self.deny.iter().filter(|rule| rule.source == "policySettings").cloned().collect();
        if managed.is_empty() {
            return None;
        }
        let view = |mode: super::Mode, keep_allow: bool| {
            let mut view = self.derived(if mode == super::Mode::DontAsk { super::Mode::Default } else { mode });
            view.deny = managed.clone();
            view.ask.clear();
            view.interactive = true;
            if !keep_allow {
                view.allow.clear();
                view.stripped_dangerous = None;
            }
            view
        };
        let as_it_stands = view(self.mode, true);
        let with_no_allow = view(super::Mode::Default, false);
        let covered = OwnCeiling { ceiling: Some("deny"), unread: false };
        let unread = OwnCeiling { ceiling: None, unread: true };
        let rule_decided = |view: &super::PermissionPolicy, tool: &str, input: &Value, denial: &Denial| {
            denial.code.starts_with("rule:") || {
                let file = super::file_rules::FileRulePath::new(cwd, &view.root, &view.additional_dirs, tool, input);
                super::file_rules::matching_restriction(&view.deny, tool, input, file.as_ref(), true).is_some()
            }
        };
        let mut unsure = false;
        for (view, stands) in [(&with_no_allow, false), (&as_it_stands, true)] {
            match view.judge_at_with_host(cwd, tool, input, false) {
                Verdict::Deny(denial) if rule_decided(view, tool, input, &denial) => return Some(covered),
                Verdict::Deny(_) => unsure |= stands,
                _ => {}
            }
        }
        let unsure = unsure || refused_input();
        let mut upload_unsure = false;
        for path in chrome_upload_paths(tool, input) {
            let read = json!({ "file_path": path });
            match as_it_stands.judge_at_with_host(cwd, "Read", &read, false) {
                Verdict::Deny(denial) if rule_decided(&as_it_stands, "Read", &read, &denial) => return Some(covered),
                Verdict::Deny(_) => upload_unsure = true,
                _ => {}
            }
        }
        if unsure || upload_unsure || matches!(tool, "Glob" | "Grep") && search_reached(&as_it_stands) {
            return Some(unread);
        }
        Some(OwnCeiling { ceiling: None, unread: false })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnCeiling {
    pub ceiling: Option<&'static str>,
    pub unread: bool,
}

fn chrome_upload_paths(tool: &str, input: &Value) -> Vec<String> {
    let Some(name) = tool.strip_prefix("mcp__").and_then(|rest| rest.strip_prefix(crate::chrome::SERVER_NAME)).and_then(|rest| rest.strip_prefix("__")) else {
        return Vec::new();
    };
    let paths = |input: &Value| -> Vec<String> {
        match input.get("paths") {
            Some(Value::Array(paths)) => paths.iter().map(|path| path.as_str().map_or_else(|| path.to_string(), str::to_string)).collect(),
            Some(Value::String(path)) => vec![path.clone()],
            Some(other) if !other.is_null() => vec![other.to_string()],
            _ => Vec::new(),
        }
    };
    match name {
        "file_upload" => paths(input),
        "browser_batch" => input
            .get("actions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|action| action.get("name").and_then(Value::as_str) == Some("file_upload"))
            .flat_map(|action| paths(action.get("input").unwrap_or(&Value::Null)))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn setting(asked: Option<&Denial>) -> Option<&'static str> {
    asked
        .filter(|denial| denial.code == "outsideReadsBlocked" && denial.reason_type == Some("safetyCheck"))
        .map(|_| "permissions.blockReadsOutsideWorkingDirectories")
}

pub(crate) struct Question<'a> {
    pub tool: &'a str,
    pub input: &'a Value,
    pub tool_use_id: &'a str,
    pub agent_id: Option<&'a str>,
    pub ceiling: Option<&'static str>,
    pub approver: Approver,
    pub is_read_only: bool,
}

impl Question<'_> {
    pub(crate) fn value(&self) -> Value {
        self.value_with(None)
    }

    pub(crate) fn value_with(&self, own: Option<OwnCeiling>) -> Value {
        let mut e = Map::new();
        e.insert("tool".into(), json!(self.tool));
        e.insert("input".into(), self.input.clone());
        e.insert("tool_use_id".into(), json!(self.tool_use_id));
        if let Some(agent) = self.agent_id {
            e.insert("agentId".into(), json!(agent));
        }
        if let Some(ceiling) = own.and_then(|own| own.ceiling).or(self.ceiling) {
            e.insert("ceiling".into(), json!(ceiling));
        }
        if own.is_some_and(|own| own.unread) {
            e.insert("isCeilingUnread".into(), json!(true));
        }
        if let Some(approver) = self.approver.name() {
            e.insert("approver".into(), json!(approver));
        }
        if self.is_read_only {
            e.insert("isReadOnly".into(), json!(true));
        }
        Value::Object(e)
    }
}

pub(crate) fn core_answer(decision: &str, reason: Option<&str>, rule: Option<&str>, hook: Option<&str>, setting: Option<&str>, ceiling: Option<&str>) -> Value {
    let mut made = Map::new();
    made.insert("decision".into(), json!(decision));
    for (key, value) in [("reason", reason), ("rule", rule), ("hook", hook), ("setting", setting), ("ceiling", ceiling)] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            made.insert(key.into(), json!(value));
        }
    }
    Value::Object(made)
}

pub(crate) fn decision_of(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Allow(_) => "allow",
        Verdict::Deny(_) => "deny",
        Verdict::Ask | Verdict::Classify => "ask",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    decision: String,
    reason: Option<String>,
    plugin: Option<String>,
}

impl Answer {
    fn of(made: &Value) -> Option<Self> {
        let decision = made.get("decision").and_then(Value::as_str).filter(|decision| matches!(*decision, "allow" | "ask" | "deny"))?;
        Some(Answer {
            decision: decision.to_string(),
            reason: made.get("reason").and_then(Value::as_str).map(str::to_string),
            plugin: made.get("plugin").and_then(Value::as_str).filter(|plugin| !plugin.is_empty()).map(str::to_string),
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Settled {
    Keep,
    Reworded(String),
    Allow,
    Deny(Denial),
    Ask { reason: Option<String>, source: String, person_only: bool, refusal: Option<Denial> },
}

fn refusal(tool: &str, plugins: &[String], reason: Option<&str>) -> Denial {
    Denial {
        message: format!("Permission to use {tool} denied by {}{}", named(plugins), said(reason)),
        code: "hook:tool.check",
        kind: "permission-rule",
        reason_type: Some("hook"),
        reason: reason.map(str::to_string),
        transcript_reason_type: None,
        stream_reason_type: None,
        hook_source: Some(source(plugins)),
    }
}

fn named(plugins: &[String]) -> String {
    format!("{} {}", if plugins.len() == 1 { "plugin" } else { "plugins" }, plugins.join(", "))
}

fn said(reason: Option<&str>) -> String {
    reason.map_or(String::new(), |reason| format!(": {reason}"))
}

fn source(plugins: &[String]) -> String {
    format!("plugin:{}", plugins.join("+"))
}

fn merge(answer: &Answer, decided: &str, decided_message: Option<&str>, tool: &str, hooked: &[String]) -> Settled {
    let asked_by_plugin = answer.decision == "ask" && answer.plugin.is_some();
    let plugins: Vec<String> = match &answer.plugin {
        Some(plugin) => vec![plugin.clone()],
        None => hooked.to_vec(),
    };
    if answer.decision == decided {
        return match decided {
            "allow" => Settled::Keep,
            "ask" if asked_by_plugin => Settled::Ask { reason: answer.reason.clone(), source: source(&plugins), person_only: true, refusal: None },
            // An ask naming no plugin is core's own, passed through
            // (the chain names the plugin of any ask it changed).
            "ask" => Settled::Keep,
            _ => match answer.reason.as_deref() {
                Some(reason) if Some(reason) != decided_message => Settled::Reworded(reason.to_string()),
                _ => Settled::Keep,
            },
        };
    }
    crate::skills::debug_log_line(&format!(
        "tool.check {tool}: {decided} -> {} by {}{}",
        answer.decision,
        named(&plugins),
        said(answer.reason.as_deref())
    ));
    match answer.decision.as_str() {
        "allow" => Settled::Allow,
        "deny" => Settled::Deny(refusal(tool, &plugins, answer.reason.as_deref())),
        _ => Settled::Ask { reason: answer.reason.clone(), source: source(&plugins), person_only: asked_by_plugin, refusal: None },
    }
}

pub(crate) fn settle(made: &Value, decided: &str, decided_message: Option<&str>, tool: &str, approver: Approver, hooked: &[String]) -> Settled {
    let Some(answer) = Answer::of(made) else { return Settled::Keep };
    let refused = answer.decision == "ask" && answer.plugin.is_some() && approver == Approver::Nobody;
    if !refused {
        return merge(&answer, decided, decided_message, tool, hooked);
    }
    let denied = Answer { decision: "deny".into(), ..answer.clone() };
    let refusal = match merge(&denied, decided, decided_message, tool, hooked) {
        Settled::Deny(denial) => denial,
        other => return other,
    };
    match merge(&answer, decided, decided_message, tool, hooked) {
        Settled::Ask { reason, source, person_only, .. } => Settled::Ask { reason, source, person_only, refusal: Some(refusal) },
        _ => Settled::Deny(refusal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooked() -> Vec<String> {
        vec!["guard".to_string()]
    }

    #[test]
    fn the_question_names_who_could_approve_and_the_organizations_ceiling() {
        let input = json!({ "command": "ls" });
        let question = Question {
            tool: "Bash",
            input: &input,
            tool_use_id: "toolu_1",
            agent_id: Some("a1"),
            ceiling: Some("ask"),
            approver: Approver::of(false, true, false, false),
            is_read_only: true,
        };
        assert_eq!(
            question.value(),
            json!({ "tool": "Bash", "input": { "command": "ls" }, "tool_use_id": "toolu_1", "agentId": "a1", "ceiling": "ask", "approver": "person", "isReadOnly": true })
        );
        assert_eq!(question.value_with(Some(OwnCeiling { ceiling: None, unread: true }))["isCeilingUnread"], json!(true));
        assert_eq!(question.value_with(Some(OwnCeiling { ceiling: Some("deny"), unread: false }))["ceiling"], json!("deny"));
        assert_eq!(Approver::of(true, false, false, false), Approver::Host);
        assert_eq!(Approver::of(true, true, true, false), Approver::Nobody, "dontAsk asks no one, a host included");
        assert_eq!(Approver::of(false, false, false, false), Approver::Nobody, "print mode with no prompt tool");
        let nobody = Question { approver: Approver::Nobody, ceiling: None, agent_id: None, is_read_only: false, ..question };
        assert_eq!(nobody.value(), json!({ "tool": "Bash", "input": { "command": "ls" }, "tool_use_id": "toolu_1" }));
    }

    #[test]
    fn a_plugins_ask_nobody_can_approve_is_refused_with_its_reason() {
        let made = json!({ "decision": "ask", "reason": "needs review", "plugin": "guard" });
        let settled = settle(&made, "allow", None, "Bash", Approver::Nobody, &hooked());
        let Settled::Ask { refusal: Some(refusal), person_only: true, .. } = settled else { panic!("{settled:?}") };
        assert_eq!(refusal.message, "Permission to use Bash denied by plugin guard: needs review");
        assert_eq!(refusal.hook_source.as_deref(), Some("plugin:guard"));
        let asked = settle(&made, "allow", None, "Bash", Approver::Person, &hooked());
        assert!(
            matches!(&asked, Settled::Ask { reason: Some(reason), source, person_only: true, refusal: None } if reason == "needs review" && source == "plugin:guard"),
            "{asked:?}"
        );
    }

    #[test]
    fn core_s_own_ask_passed_through_leaves_the_verdict_and_a_deny_names_the_hooked_plugins() {
        assert!(matches!(settle(&json!({ "decision": "ask" }), "ask", None, "Bash", Approver::Nobody, &hooked()), Settled::Keep));
        let both = vec!["a".to_string(), "b".to_string()];
        let Settled::Deny(denial) = settle(&json!({ "decision": "deny" }), "allow", None, "Write", Approver::Person, &both) else { panic!() };
        assert_eq!(denial.message, "Permission to use Write denied by plugins a, b");
        assert_eq!(denial.hook_source.as_deref(), Some("plugin:a+b"));
        assert!(matches!(
            settle(&json!({ "decision": "deny", "reason": "no" }), "deny", Some("Permission denied"), "Write", Approver::Person, &both),
            Settled::Reworded(message) if message == "no"
        ));
        assert!(matches!(settle(&json!({ "decision": "allow" }), "ask", None, "Write", Approver::Person, &both), Settled::Allow));
    }

    #[test]
    fn a_managed_deny_rule_covering_an_mcp_tool_is_the_organizations_deny_ceiling() {
        let dir = std::env::temp_dir();
        let deny = ["mcp__vault__*".to_string(), "mcp__notes".to_string()];
        let mut policy = super::super::PermissionPolicy::new(super::super::Mode::Default, &[], &deny, &[], dir, Vec::new(), true);
        policy.deny[0].source = "policySettings";
        policy.deny[1].source = "userSettings";
        assert_eq!(policy.tool_check_ceiling("mcp__vault__read"), Some("deny"));
        assert_eq!(policy.tool_check_ceiling("mcp__notes__list"), None);
        assert_eq!(policy.tool_check_ceiling("Bash"), None);
        policy.deny[1].source = "mcpServerPolicy";
        assert_eq!(policy.tool_check_ceiling("mcp__notes__list"), Some("deny"));
    }

    #[test]
    fn a_mods_own_call_reads_the_managed_deny_rules_its_own_check_leaves_out() {
        use super::super::{Mode, PermissionPolicy};
        let dir = crate::platform::canonicalize(&std::env::temp_dir()).unwrap();
        let deny = ["Bash(rm:*)".to_string(), "WebFetch".to_string(), "Read(**/key.pem)".to_string(), "WebSearch".to_string()];
        let mut policy = PermissionPolicy::new(Mode::Default, &["Bash(rm:*)".to_string()], &deny, &[], dir.clone(), Vec::new(), true);
        policy.deny[0].source = "policySettings";
        policy.deny[1].source = "userSettings";
        policy.deny[2].source = "policySettings";
        policy.deny[3].source = "policySettings";
        let covered = Some(OwnCeiling { ceiling: Some("deny"), unread: false });
        let unread = Some(OwnCeiling { ceiling: None, unread: true });
        let clear = Some(OwnCeiling { ceiling: None, unread: false });
        let rm = json!({ "command": "rm -rf build" });
        assert_eq!(policy.own_call_ceiling(&dir, "Bash", &rm, || false, |_| false), covered);
        let fetch = json!({ "url": "https://example.com", "prompt": "x" });
        assert_eq!(policy.own_call_ceiling(&dir, "WebFetch", &fetch, || false, |_| false), clear);
        assert_eq!(policy.own_call_ceiling(&dir, "WebSearch", &json!({ "query": "x" }), || false, |_| false), covered);
        assert_eq!(policy.own_call_ceiling(&dir, "Bash", &json!({ "command": "ls" }), || true, |_| false), unread);
        let reached = policy.own_call_ceiling(&dir, "Glob", &json!({ "pattern": "*" }), || false, |view| {
            assert!(view.deny.iter().all(|rule| rule.source == "policySettings"));
            true
        });
        assert_eq!(reached, unread);
        let upload = json!({ "paths": [dir.join("secrets/key.pem").display().to_string()] });
        assert_eq!(policy.own_call_ceiling(&dir, "mcp__claude-in-chrome__file_upload", &upload, || false, |_| false), covered);
        let batch = json!({ "actions": [{ "name": "file_upload", "input": upload }] });
        assert_eq!(policy.own_call_ceiling(&dir, "mcp__claude-in-chrome__browser_batch", &batch, || false, |_| false), covered);
        for rule in &mut policy.deny {
            rule.source = "userSettings";
        }
        assert_eq!(policy.own_call_ceiling(&dir, "Bash", &rm, || false, |_| false), None);
    }

    #[test]
    fn core_s_answer_names_the_read_fence_that_asked_and_the_ceiling() {
        let fenced = Denial {
            message: "blocked".into(),
            code: "outsideReadsBlocked",
            kind: "user-rejected",
            reason_type: Some("safetyCheck"),
            reason: None,
            transcript_reason_type: None,
            stream_reason_type: None,
            hook_source: None,
        };
        let asked = setting(Some(&fenced));
        assert_eq!(asked, Some("permissions.blockReadsOutsideWorkingDirectories"));
        assert_eq!(setting(Some(&Denial { reason_type: Some("other"), ..fenced.clone() })), None);
        assert_eq!(
            core_answer("ask", Some("blocked"), None, None, asked, Some("deny")),
            json!({ "decision": "ask", "reason": "blocked", "setting": "permissions.blockReadsOutsideWorkingDirectories", "ceiling": "deny" })
        );
        assert_eq!(core_answer("allow", None, None, Some("PreToolUse"), None, None), json!({ "decision": "allow", "hook": "PreToolUse" }));
    }
}
