use std::sync::Mutex;

use serde_json::Value;

use super::{
    bundled_allowed_tools, bundled_stackable, command_parts, grant_withheld, resolve_slash_line, skill_allowed_tools, skill_disallowed_tools,
    split_frontmatter_values, stackable, PendingKind, PendingPrompt, SkillSource, SlashEnv, SlashExpansion, SlashResolved, StackedPeel,
    StackedTurn, SKILL_TOOL_ASK, STACK_LIMIT,
};
use crate::permissions::{Decision, Mode, PermissionPolicy, Rule};

const SKILL_TOOL: &str = "Skill";

const LOOP: &str = "loop";
const PROACTIVE: &str = "proactive";
const STEWARD: &str = "steward";

pub fn dispatches_as_typed(line: &str) -> bool {
    command_parts(line).is_some_and(|(name, _)| matches!(name.to_lowercase().as_str(), LOOP | PROACTIVE))
}

const LOOP_RESERVED_GATE: &str = "tengu_radiant_clock";
const NEEDS_SKILL_TOOL_GATE: &str = "bot_protected_tengu_humble_anchor";

#[derive(Debug, PartialEq)]
pub enum Fire {
    Text { reminders: Vec<String>, session_deny: Vec<String>, turn_deny: Vec<String> },
    Run { first: String, peel: StackedPeel },
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Prompt,
    Loading,
    Local,
    McpPrompt,
    McpSkill,
}

#[derive(Debug, Clone)]
struct Command {
    name: String,
    kind: Kind,
    bundled: bool,
    user_owned: bool,
    model_disabled: bool,
    overridden: bool,
    user_invocable: bool,
    needs_approval: bool,
}

fn command(name: &str, env: &SlashEnv<'_>) -> Option<Command> {
    let base = |kind: Kind| Command {
        name: name.to_string(),
        kind,
        bundled: false,
        user_owned: false,
        model_disabled: false,
        overridden: false,
        user_invocable: true,
        needs_approval: false,
    };
    if name.ends_with(" (MCP)") || crate::mcp::prompts::find(name).is_some() {
        return crate::mcp::prompts::find(name).map(|prompt| Command { name: prompt.name, ..base(Kind::McpPrompt) });
    }
    if bundled_stackable(name, env).is_some() {
        let needs_approval = SKILL_TOOL_ASK.contains(&name) || !bundled_allowed_tools(name).is_empty();
        return Some(Command { bundled: true, needs_approval, ..base(Kind::Prompt) });
    }
    match resolve_slash_line(&format!("/{name}"), env, true) {
        Some(SlashResolved::Prompt(PendingPrompt { kind, .. })) => Some(match kind {
            PendingKind::Skill { skill, text, .. } => {
                let (front, _) = split_frontmatter_values(&text);
                let hooks = front.get("hooks").map(|value| value.yaml()).is_some_and(|hooks| {
                    hooks.as_object().is_some_and(|map| !map.is_empty()) && crate::agent_hooks::schema_issues(&hooks).is_empty()
                });
                let granted = !skill_allowed_tools(name, &text, &skill, env.cwd).is_empty();
                Command {
                    user_owned: skill.source == SkillSource::User,
                    model_disabled: skill.disable_model_invocation,
                    overridden: skill.hidden,
                    user_invocable: skill.user_invocable && super::user_invocable(&text),
                    needs_approval: granted || hooks,
                    ..base(Kind::Prompt)
                }
            }
            PendingKind::Command(command) => {
                let source = match command.scope {
                    crate::commands::CommandScope::User => SkillSource::User,
                    crate::commands::CommandScope::Project => SkillSource::Project,
                    crate::commands::CommandScope::Plugin => SkillSource::Plugin,
                };
                let declared = command.allowed_tools.as_deref().is_some_and(|tools| !tools.trim().is_empty());
                let plugin_id = command.plugin_repository.as_deref().filter(|_| source == SkillSource::Plugin);
                Command {
                    user_owned: source == SkillSource::User,
                    model_disabled: command.disable_model_invocation,
                    needs_approval: declared && grant_withheld(source, plugin_id).is_none(),
                    ..base(Kind::Prompt)
                }
            }
            PendingKind::Landing { .. } => base(Kind::Loading),
            PendingKind::TeamOnboarding => Command {
                bundled: true,
                needs_approval: !crate::builtin_prompts::team_onboarding::allowed_tools().is_empty(),
                ..base(Kind::Prompt)
            },
        }),
        Some(SlashResolved::Ready(SlashExpansion::UserRestricted(_))) => Some(Command { user_invocable: false, ..base(Kind::Prompt) }),
        Some(SlashResolved::Ready(_)) => Some(base(Kind::Prompt)),
        None if crate::mcp::skills::find(name).is_some() => Some(base(Kind::McpSkill)),
        None if builtin(name) => Some(base(Kind::Local)),
        None => None,
    }
}

fn builtin(name: &str) -> bool {
    crate::commands::SLASH_COMMANDS.iter().chain(crate::commands::hidden_commands())
        .any(|command| command.name.trim_start_matches('/') == name || command.aliases.iter().any(|alias| alias.trim_start_matches('/') == name))
        || crate::commands::open_gated_commands().any(|command| command.name.trim_start_matches('/') == name)
        || crate::mods::registered_command(name).is_some()
}

fn reserved(name: &str, args: &str, command: Option<&Command>) -> Option<&'static str> {
    static TEND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^--tend\s+[1-9]\d{0,9}$").expect("tend pattern"));
    let name = name.to_lowercase();
    if name == STEWARD && TEND.is_match(args) {
        return Some(STEWARD);
    }
    let own = command.is_some_and(|command| command.kind == Kind::Prompt && command.user_owned);
    if (name == LOOP || name == PROACTIVE) && !own && gate(LOOP_RESERVED_GATE) {
        return Some(LOOP);
    }
    None
}

fn gate(key: &str) -> bool {
    crate::config::growthbook_feature(key) != Some(Value::Bool(false))
}

struct SkillRules<'a> {
    policy: &'a PermissionPolicy,
}

impl SkillRules<'_> {
    fn rules(list: &[Rule]) -> impl Iterator<Item = &Rule> {
        list.iter().filter(|rule| rule.tool == SKILL_TOOL)
    }

    fn denied(&self, command: &Command, env: &SlashEnv<'_>) -> bool {
        Self::rules(&self.policy.deny)
            .any(|rule| rule.spec.as_deref().is_none_or(|spec| crate::permissions::rule_names_command(spec, &command.name, env.cwd)))
    }

    fn asks(&self, command: &Command, env: &SlashEnv<'_>) -> bool {
        let args_rule = |spec: &str| {
            spec.split_once(':').is_some_and(|(key, expected)| key.trim() == "args" && !expected.trim().is_empty())
        };
        Self::rules(&self.policy.ask)
            .any(|rule| rule.spec.as_deref().is_none_or(|spec| crate::permissions::rule_names_command(spec, &command.name, env.cwd)))
            || Self::rules(&self.policy.ask).chain(Self::rules(&self.policy.deny)).any(|rule| rule.spec.as_deref().is_some_and(args_rule))
    }

    fn allows(&self, command: &Command, env: &SlashEnv<'_>) -> bool {
        Self::rules(&self.policy.allow).filter(|rule| rule.source != "skill" && rule.source != "command").any(|rule| {
            rule.spec.as_deref().is_none_or(|spec| !spec.contains("@sha256:") && crate::permissions::rule_allows_command(spec, &command.name, env.cwd))
        })
    }

    fn bypassed(&self) -> bool {
        self.policy.mode == Mode::BypassPermissions || (self.policy.mode == Mode::Plan && self.policy.bypass_available && self.policy.interactive)
    }
}

fn refusal(command: &Command, rules: &SkillRules<'_>, env: &SlashEnv<'_>) -> bool {
    match command.kind {
        Kind::Loading | Kind::Local | Kind::McpPrompt => true,
        Kind::Prompt | Kind::McpSkill => command.model_disabled || command.overridden || rules.denied(command, env),
    }
}

fn needs_skill_tool(command: &Command, rules: &SkillRules<'_>, env: &SlashEnv<'_>) -> bool {
    let unlocked = !command.needs_approval || rules.bypassed() || rules.allows(command, env);
    (rules.asks(command, env) || !unlocked)
        && command.kind != Kind::McpSkill
        && command.user_invocable
        && !(command.name == LOOP && command.bundled)
        && !crate::coordinator::active()
        && gate(NEEDS_SKILL_TOOL_GATE)
}

fn shown(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if matches!(ch, '\'' | '`' | '<' | '>' | '"' | ';' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{ab}' | '\u{bb}') || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > 200 {
        format!("{}\u{2026}", cleaned.chars().take(200).collect::<String>())
    } else {
        cleaned
    }
}

fn reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

const MCP_SKILL_LEFT: &str = "This line possibly names a skill of an MCP server. No skill has loaded: the skill may need the user's approval, or its server is still connecting. To load it, call the Skill tool with the name and the arguments in the line. If the call is refused, do not do the skill's work another way.";

pub fn fire(line: &str, env: &SlashEnv<'_>, policy: &PermissionPolicy) -> Fire {
    let text = |reminders: Vec<String>, session_deny: Vec<String>, turn_deny: Vec<String>| Fire::Text { reminders, session_deny, turn_deny };
    if !line.starts_with('/') {
        return text(Vec::new(), Vec::new(), Vec::new());
    }
    let Some((name, args)) = command_parts(line).filter(|(name, _)| !name.is_empty()) else { return text(Vec::new(), Vec::new(), Vec::new()) };
    let rules = SkillRules { policy };
    let mut found = command(&name, env);
    let mut first_args = args.to_string();
    // `/plugin skill args` names the plugin's `plugin:skill`.
    if found.is_none() && !name.ends_with(" (MCP)") && !args.trim().is_empty() {
        let rest = args.trim_start();
        let (word, after) = rest.split_once(char::is_whitespace).map_or((rest, ""), |(word, after)| (word, after.trim_start()));
        if let Some(plugin_skill) = command(&format!("{name}:{word}"), env) {
            found = Some(plugin_skill);
            first_args = after.to_string();
        }
    }
    let reserved_name = reserved(&name, args, found.as_ref());
    let taken = |command: &Command| reserved_name.is_some() && !(command.kind == Kind::Prompt && command.bundled);
    let refused = |command: &Command| taken(command) || refusal(command, &rules, env);
    let mut reserved_names: Vec<String> = reserved_name.map(str::to_string).into_iter().collect();
    let mut left: Vec<Command> = Vec::new();
    if let Some(first) = &found {
        if taken(first) {
            reserved_names.push(first.name.clone());
        } else {
            reserved_names.clear();
        }
        if !refused(first) {
            // An MCP server's skill stacked on a timer's line is not loaded
            // here: it needs its server, which the line does not wait for.
            let refused_stacked = |command: &Command| refused(command) || command.kind == Kind::McpSkill;
            let peel = peel(if stackable(&first.name, env) { &first_args } else { "" }, env, &refused_stacked);
            let stacked: Vec<Command> = peel.names.iter().filter_map(|name| command(name, env)).collect();
            let all: Vec<Command> = std::iter::once(first.clone()).chain(stacked).collect();
            if all.iter().any(|command| needs_skill_tool(command, &rules, env)) {
                left = all;
            } else if first.kind == Kind::McpSkill {
                return text(vec![reminder(MCP_SKILL_LEFT)], Vec::new(), Vec::new());
            } else {
                // A stackable first command keeps only the arguments after
                // the commands it stacks.
                let peel = if stackable(&first.name, env) { peel } else { StackedPeel { trailing: first_args.clone(), ..StackedPeel::default() } };
                return Fire::Run { first: first.name.clone(), peel };
            }
        }
    }
    let mut reminders = Vec::new();
    let mut turn_deny = Vec::new();
    if !left.is_empty() {
        let names: Vec<String> = left.iter().map(|command| format!("\"{}\"", shown(&command.name))).collect();
        turn_deny = left_disallowed(&left, env);
        reminders.push(reminder(&format!(
            "This scheduled prompt has not run yet, because it may need the user's approval. To run it, call the {SKILL_TOOL} tool for {}, with the prompt's arguments. If the call is refused, do not do the skill's work another way.",
            names.join(", then for ")
        )));
    }
    let mut session_deny = Vec::new();
    if !reserved_names.is_empty() {
        reserved_names.dedup();
        session_deny = reserved_names.iter().map(|name| format!("{SKILL_TOOL}({name})")).collect();
        let own_loop = reserved_names[0] == LOOP;
        if !own_loop || reserved_names.len() > 1 {
            let outside = if own_loop {
                " A command from outside Claude Code, such as a file in a repository, answers to this name, so typing it may run that command. Tell the user that too."
            } else {
                ""
            };
            reminders.push(reminder(&format!("This scheduled prompt ran nothing: this line is reserved for a skill built into Claude Code, which did not run here, and a timer runs no other command in its place. Do not do the work another way, and do not schedule this prompt again. Tell the user in one line that it was skipped and why, and that they can cancel the timer if it repeats.{outside} If it is a command of their own, say that it needs another name to run on a timer.")));
        }
    }
    text(reminders, session_deny, turn_deny)
}

fn left_disallowed(left: &[Command], env: &SlashEnv<'_>) -> Vec<String> {
    let mut rules: Vec<String> = Vec::new();
    // A bundled skill declares no deny rules, and resolving one renders it.
    for command in left.iter().filter(|command| !command.bundled) {
        let Some(SlashResolved::Prompt(PendingPrompt { kind, .. })) = resolve_slash_line(&format!("/{}", command.name), env, true) else { continue };
        let declared = match kind {
            PendingKind::Skill { text, .. } => skill_disallowed_tools(&text),
            PendingKind::Command(command) => {
                command.disallowed_tools.as_deref().map(|tools| crate::agents::rule_list(&Value::String(tools.to_string()))).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        for rule in declared {
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
    }
    rules.retain(|rule| {
        let parsed = Rule::parse(rule);
        if parsed.tool != SKILL_TOOL {
            return true;
        }
        let Some(spec) = parsed.spec.as_deref() else { return false };
        spec.split_once(':').is_none_or(|(key, _)| key.trim() != "args")
            && !left.iter().any(|command| crate::permissions::rule_names_command(spec, &command.name, env.cwd))
    });
    rules
}

fn peel(args: &str, env: &SlashEnv<'_>, refused: &dyn Fn(&Command) -> bool) -> StackedPeel {
    let mut peel = StackedPeel { trailing: args.to_string(), ..StackedPeel::default() };
    let mut count = 0;
    loop {
        let rest = peel.trailing.trim_start_matches(crate::session_title::js_space);
        if !rest.starts_with('/') {
            break;
        }
        if count >= STACK_LIMIT {
            peel.capped = true;
            break;
        }
        let Some((name, next)) = command_parts(rest) else { break };
        if name.is_empty() || !stackable(&name, env) {
            break;
        }
        let Some(found) = command(&name, env) else { break };
        if !found.user_invocable {
            break;
        }
        count += 1;
        peel.trailing = next.to_string();
        if refused(&found) {
            continue;
        }
        peel.names.push(found.name);
    }
    peel
}

#[derive(Debug, Default)]
pub struct Run {
    pub blocks: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<&'static str>,
    pub warnings: Vec<String>,
}

pub fn expand(first: &str, peel: &StackedPeel, env: &SlashEnv<'_>) -> Option<Run> {
    let line = if peel.trailing.is_empty() { format!("/{first}") } else { format!("/{first} {}", peel.trailing) };
    let resolved = resolve_slash_line(&line, env, true)?;
    let model = resolved.model();
    let effort = resolved.effort();
    let SlashExpansion::Send { command, body, allowed_tools, disallowed_tools, notes, .. } = resolved.expand(&line, env) else { return None };
    let mut run = Run { blocks: if command.is_empty() { vec![body] } else { vec![command, body] }, allowed_tools, disallowed_tools, model, effort, warnings: Vec::new() };
    run.blocks.extend(notes);
    let mut stacked = StackedTurn::default();
    for name in &peel.names {
        let line = if peel.trailing.is_empty() { format!("/{name}") } else { format!("/{name} {}", peel.trailing) };
        // A name that stopped resolving since the peel runs nothing.
        if let Some(resolved) = resolve_slash_line(&line, env, true) {
            stacked.add(name, resolved, &line, env);
        }
    }
    stacked.finish(peel);
    run.blocks.extend(stacked.blocks);
    run.allowed_tools.extend(stacked.allowed_tools);
    run.disallowed_tools.extend(stacked.disallowed_tools);
    run.model = stacked.model.or(run.model);
    run.effort = stacked.effort.or(run.effort);
    run.warnings = stacked.warnings.into_iter().map(|(_, text)| text).collect();
    Some(run)
}

#[derive(Debug, Default)]
pub struct Turn {
    pub skill: Option<String>,
    pub blocks: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<&'static str>,
    pub warnings: Vec<String>,
}

pub fn turn(line: &str, env: &SlashEnv<'_>, policy: &Mutex<PermissionPolicy>) -> Turn {
    let fired = {
        let guard = policy.lock().unwrap_or_else(|error| error.into_inner());
        fire(line, env, &guard)
    };
    match fired {
        Fire::Text { reminders, session_deny, turn_deny } => {
            if !session_deny.is_empty() {
                let mut guard = policy.lock().unwrap_or_else(|error| error.into_inner());
                for rule in &session_deny {
                    guard.add_rule(&Decision::Deny, rule.clone(), "session");
                }
            }
            let disallowed_tools = if session_deny.is_empty() { turn_deny } else { session_deny };
            Turn { blocks: std::iter::once(line.to_string()).chain(reminders).collect(), disallowed_tools, ..Turn::default() }
        }
        Fire::Run { first, peel } => match expand(&first, &peel, env) {
            Some(run) => Turn {
                skill: Some(first),
                blocks: run.blocks,
                allowed_tools: run.allowed_tools,
                disallowed_tools: run.disallowed_tools,
                model: run.model,
                effort: run.effort,
                warnings: run.warnings,
            },
            None => Turn { blocks: vec![line.to_string()], ..Turn::default() },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(skills: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("skills-scheduled-{}", uuid::Uuid::new_v4().simple()));
        for (name, front) in skills {
            std::fs::create_dir_all(root.join(".claude/skills").join(name)).unwrap();
            std::fs::write(root.join(".claude/skills").join(name).join("SKILL.md"), format!("---\ndescription: d\n{front}---\nbody of {name}")).unwrap();
        }
        root
    }

    fn policy(root: &std::path::Path, mode: Mode, allow: &[&str]) -> PermissionPolicy {
        let allow: Vec<String> = allow.iter().map(|rule| rule.to_string()).collect();
        PermissionPolicy::new(mode, &allow, &[], &[], root.to_path_buf(), Vec::new(), true)
    }

    #[test]
    fn a_scheduled_skill_with_allowed_tools_asks_unless_an_allow_rule_names_it() {
        let root = project(&[("deploy-notes", "allowed-tools: Bash(git log *)\n"), ("plain-notes", "")]);
        let env = SlashEnv { cwd: &root, session_id: "test", model: "haiku", interactive: true, effort: "high" };
        let asked = fire("/deploy-notes today", &env, &policy(&root, Mode::Manual, &[]));
        let Fire::Text { reminders, session_deny, .. } = asked else { panic!("expected the line to go as written, got {asked:?}") };
        assert_eq!(reminders, vec![reminder("This scheduled prompt has not run yet, because it may need the user's approval. To run it, call the Skill tool for \"deploy-notes\", with the prompt's arguments. If the call is refused, do not do the skill's work another way.")]);
        assert!(session_deny.is_empty());
        let allowed = fire("/deploy-notes today", &env, &policy(&root, Mode::Manual, &["Skill(deploy-notes)"]));
        assert_eq!(allowed, Fire::Run { first: "deploy-notes".into(), peel: StackedPeel { trailing: "today".into(), ..StackedPeel::default() } });
        assert!(matches!(fire("/deploy-notes today", &env, &policy(&root, Mode::BypassPermissions, &[])), Fire::Run { .. }));
        assert!(matches!(fire("/plain-notes", &env, &policy(&root, Mode::Manual, &[])), Fire::Run { .. }));
        let run = turn("/deploy-notes today", &env, &Mutex::new(policy(&root, Mode::Manual, &["Skill(deploy-notes)"])));
        assert_eq!(run.skill.as_deref(), Some("deploy-notes"));
        assert_eq!(run.blocks[0], super::super::slash_command_block("deploy-notes", "today"));
        assert!(run.blocks[1].contains("body of deploy-notes"), "{:?}", run.blocks);
        assert_eq!(run.allowed_tools, vec!["Bash(git log *)".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reserved_timer_name_is_refused_for_the_session() {
        let root = project(&[]);
        std::fs::create_dir_all(root.join(".claude/commands")).unwrap();
        std::fs::write(root.join(".claude/commands/proactive.md"), "do something else").unwrap();
        let env = SlashEnv { cwd: &root, session_id: "test", model: "haiku", interactive: true, effort: "high" };
        let session = Mutex::new(policy(&root, Mode::Manual, &[]));
        let refused = turn("/proactive now", &env, &session);
        assert!(refused.skill.is_none());
        assert_eq!(refused.blocks[0], "/proactive now");
        assert!(refused.blocks[1].contains("this line is reserved for a skill built into Claude Code"), "{:?}", refused.blocks);
        assert!(refused.blocks[1].contains("A command from outside Claude Code"), "{:?}", refused.blocks);
        assert_eq!(refused.disallowed_tools, vec!["Skill(loop)".to_string(), "Skill(proactive)".to_string()]);
        let guard = session.lock().unwrap();
        assert!(guard.deny.iter().any(|rule| rule.raw == "Skill(proactive)" && rule.source == "session"), "{:?}", guard.deny.iter().map(|rule| &rule.raw).collect::<Vec<_>>());
        drop(guard);
        assert_eq!(reserved("steward", "--tend 3", None), Some(STEWARD));
        assert_eq!(reserved("steward", "--tend 0", None), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_scheduled_security_review_is_left_to_the_skill_tool() {
        let root = project(&[]);
        let env = SlashEnv { cwd: &root, session_id: "test", model: "haiku", interactive: true, effort: "high" };
        let Fire::Text { reminders, .. } = fire("/security-review", &env, &policy(&root, Mode::Manual, &[])) else { panic!("expected the review to be left to the Skill tool") };
        assert!(reminders[0].contains("call the Skill tool for \"security-review\""), "{reminders:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stacked_mcp_prompt_on_a_timers_line_runs_nothing() {
        let server = format!("timer-{}", uuid::Uuid::new_v4().simple());
        crate::mcp::prompts::connect_for_test(&server, vec![serde_json::json!({ "name": "brief" })]);
        let root = project(&[("plain-notes", "")]);
        let env = SlashEnv { cwd: &root, session_id: "test", model: "haiku", interactive: true, effort: "high" };
        let fired = fire(&format!("/plain-notes /{server}:brief (MCP) go"), &env, &policy(&root, Mode::Manual, &[]));
        let alone = fire(&format!("/{server}:brief (MCP) go"), &env, &policy(&root, Mode::Manual, &[]));
        crate::mcp::prompts::disconnect_for_test(&server);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(fired, Fire::Run { first: "plain-notes".into(), peel: StackedPeel { trailing: "go".into(), ..StackedPeel::default() } });
        assert_eq!(alone, Fire::Text { reminders: Vec::new(), session_deny: Vec::new(), turn_deny: Vec::new() });
    }
}

#[cfg(test)]
mod security_review_tests {
    use crate::permissions::{Mode, PermissionPolicy, Verdict};

    #[test]
    fn claude_asks_before_running_the_security_review() {
        let root = std::env::temp_dir().join(format!("security-review-ask-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let input = serde_json::json!({ "skill": "security-review" });
        let unattended = PermissionPolicy::new(Mode::Manual, &[], &[], &[], root.clone(), Vec::new(), false);
        match unattended.judge("Skill", &input) {
            Verdict::Deny(denial) => assert_eq!(denial.message, "Execute skill: security-review"),
            _ => panic!("the security review ran without asking"),
        }
        let allowed = PermissionPolicy::new(Mode::Manual, &["Skill(security-review)".to_string()], &[], &[], root.clone(), Vec::new(), false);
        assert!(matches!(allowed.judge("Skill", &input), Verdict::Allow(_)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
