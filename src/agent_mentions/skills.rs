use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::session_title::js_space;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Invocation {
    Refused,
    UserOnly,
    Model,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SkillMention {
    pub skill_name: String,
}

impl SkillMention {
    pub fn record(&self) -> Value {
        json!({"type": "skill_mention", "skillName": self.skill_name})
    }

    pub fn block(&self) -> String {
        format!(
            "<system-reminder>\nThe user's message contains /{name}, which is the name of a skill. If they are asking you to run it, call the Skill tool with skill: \"{name}\", passing any arguments they gave as args. If they only mention it, do not run it.\n</system-reminder>",
            name = self.skill_name
        )
    }
}

fn space(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(js_space)
}

fn cjk_mark(unit: u16) -> bool {
    matches!(unit, 0x3002 | 0x3001 | 0xFF1F | 0xFF01)
}

fn masked(text: &str) -> Vec<u16> {
    let mut units: Vec<u16> = crate::file_mentions::without_markup(text).encode_utf16().collect();
    if crate::config::growthbook_feature("bot_protected_tengu_snazzy_sedgewick") == Some(Value::Bool(false)) {
        return units;
    }
    let original: Vec<u16> = text.encode_utf16().collect();
    let find = |from: usize, needle: &[u16]| {
        original.get(from..).and_then(|rest| rest.windows(needle.len()).position(|window| window == needle)).map(|at| from + at)
    };
    let (at, quote, newline) = (u16::from(b'@'), u16::from(b'"'), u16::from(b'\n'));
    let mut open = find(0, &[at, quote]);
    while let Some(start) = open {
        let Some(close) = find(start + 2, &[quote]) else { break };
        for index in start + 2..close {
            if original[index] != newline {
                units[index] = u16::from(b' ');
            }
        }
        open = find(start + 2, &[at, quote]);
    }
    units
}

fn commands(units: &[u16]) -> Vec<(usize, usize)> {
    let slash = u16::from(b'/');
    let name_unit = |unit: u16| u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b':' | b'-' | b'_'));
    let mut out = Vec::new();
    let mut index = 0;
    while index < units.len() {
        let opens = units[index] == slash
            && (index == 0 || space(units[index - 1]) || cjk_mark(units[index - 1]))
            && units.get(index + 1).is_some_and(|&unit| u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_alphabetic()));
        if !opens {
            index += 1;
            continue;
        }
        let mut end = index + 2;
        while end < units.len() && name_unit(units[end]) {
            end += 1;
        }
        let mut trimmed = end;
        while units[trimmed - 1] == u16::from(b'.') {
            trimmed -= 1;
        }
        out.push((index, trimmed));
        index = end;
    }
    out
}

fn mentioned(text: &str, typed: bool, mut resolve: impl FnMut(&str) -> Option<(usize, Invocation)>) -> Vec<SkillMention> {
    let units = masked(text);
    if !units.contains(&u16::from(b'/')) {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut known = std::collections::HashSet::new();
    // The prompt's own leading commands, and those right after them, are what
    // it runs, not what it mentions.
    let mut leading = units.first() == Some(&u16::from(b'/'));
    let mut after = 0;
    for (start, end) in commands(&units) {
        if leading && units[after..start].iter().all(|&unit| space(unit)) {
            after = end;
            continue;
        }
        leading = false;
        if !(start == 0 || space(units[start - 1])) || !(end == units.len() || space(units[end])) {
            continue;
        }
        let token = &units[start + 1..end];
        if !known.insert(token) {
            continue;
        }
        let name = String::from_utf16_lossy(token);
        let Some((id, invocation)) = resolve(&name) else { continue };
        if (invocation == Invocation::Model || (typed && invocation == Invocation::UserOnly)) && seen.insert(id) {
            found.push(SkillMention { skill_name: name });
        }
    }
    found
}

struct PromptCommand {
    name: String,
    aliases: Vec<String>,
    user_only: bool,
}

fn prompt_commands(cwd: &Path) -> Vec<PromptCommand> {
    let settings = crate::config::skills_settings(cwd);
    let mode = |name: &str| settings.get("skillOverrides").and_then(|overrides| overrides.get(name)).and_then(Value::as_str).map(str::to_string);
    let mut out: Vec<PromptCommand> = Vec::new();
    let visible = crate::skills::discover(cwd);
    let kept_to_person = crate::skills::discover_all(cwd)
        .into_iter()
        .filter(|skill| skill.hidden && mode(&skill.name).as_deref() == Some("user-invocable-only"));
    for skill in visible.into_iter().chain(kept_to_person) {
        let aliases = skill.front_name.iter().chain(&skill.display_name).cloned().collect();
        let user_only = skill.disable_model_invocation || skill.hidden || crate::skills::SKILL_TOOL_BLOCKED.contains(&skill.name.as_str());
        out.push(PromptCommand { name: skill.name, aliases, user_only });
    }
    for command in crate::commands::dispatchable_commands(cwd) {
        out.push(PromptCommand {
            name: command.name.trim_start_matches('/').to_string(),
            aliases: Vec::new(),
            user_only: command.disable_model_invocation,
        });
    }
    for skill in crate::mcp::skills::commands() {
        out.push(PromptCommand { name: skill.name, aliases: Vec::new(), user_only: skill.disable_model_invocation });
    }
    let announced = crate::commands::announced_slash(cwd);
    for name in crate::skills::SKILL_TOOL_BLOCKED {
        if announced.iter().any(|known| known == name) && !out.iter().any(|command| command.name == name) {
            out.push(PromptCommand { name: name.to_string(), aliases: Vec::new(), user_only: true });
        }
    }
    out
}

fn command_index(mut commands: Vec<PromptCommand>) -> HashMap<String, (usize, bool)> {
    let mut names = HashMap::with_capacity(commands.len());
    for (id, command) in commands.iter_mut().enumerate() {
        names.entry(std::mem::take(&mut command.name)).or_insert((id, command.user_only));
    }
    for (id, command) in commands.into_iter().enumerate() {
        for alias in command.aliases {
            names.entry(alias).or_insert((id, command.user_only));
        }
    }
    names
}

pub fn attach(typed_line: &str, cwd: &Path, rt: &crate::tools::Runtime) -> Vec<SkillMention> {
    if crate::coordinator::active()
        || rt.disable_slash_commands
        || !rt.enabled_tools.iter().any(|tool| tool == "Skill")
        || crate::config::growthbook_feature("tengu_humble_emerson") == Some(Value::Bool(false))
    {
        return Vec::new();
    }
    let mut commands = None;
    mentioned(typed_line, true, |name| {
        let commands = commands.get_or_insert_with(|| command_index(prompt_commands(cwd)));
        let &(id, user_only) = commands.get(name)?;
        // A deny rule on the Skill tool, or on this skill, refuses it to the
        // person as well.
        let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        let denied = policy.denies_entire_tool("Skill")
            || matches!(policy.judge_at(cwd, "Skill", &json!({"skill": name})),
                crate::permissions::Verdict::Deny(denial) if denial.message == "Skill execution blocked by permission rules");
        let invocation = if denied {
            Invocation::Refused
        } else if user_only {
            Invocation::UserOnly
        } else {
            Invocation::Model
        };
        Some((id, invocation))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_commands_win_over_earlier_aliases_and_first_alias_wins_ties() {
        let index = command_index(vec![
            PromptCommand { name: "review".into(), aliases: vec!["check".into(), "r".into()], user_only: true },
            PromptCommand { name: "check".into(), aliases: vec!["r".into()], user_only: false },
        ]);
        assert_eq!(index["check"], (1, false));
        assert_eq!(index["r"], (0, true));
    }

    #[test]
    fn a_typed_prompt_offers_the_skills_it_names_past_its_leading_command() {
        let resolve = |name: &str| match name {
            "review" => Some((0, Invocation::Model)),
            "deploy" => Some((1, Invocation::UserOnly)),
            "quiet" => Some((2, Invocation::UserOnly)),
            "blocked" => Some((3, Invocation::Refused)),
            "plug:fmt" | "fmt2" => Some((5, Invocation::Model)),
            _ => None,
        };
        let cases: [(&str, bool, &[&str]); 22] = [
            ("please /review this", true, &["review"]),
            ("/review", true, &[]),
            ("/review now and /deploy", true, &["deploy"]),
            ("/review /deploy then /quiet", true, &["quiet"]),
            ("run /deploy please", false, &[]),
            ("run /deploy please", true, &["deploy"]),
            ("use /quiet", true, &["quiet"]),
            ("use /blocked", true, &[]),
            ("use /clear and /missing", true, &[]),
            ("x /review. and /review", true, &["review"]),
            ("a /review, b", true, &[]),
            ("a\u{3002}/review b", true, &[]),
            ("/review/deploy x", true, &[]),
            ("see /plug:fmt and /fmt2", true, &["plug:fmt"]),
            ("see /fmt2 and /plug:fmt", true, &["fmt2"]),
            ("@\"x /review\" /deploy", true, &["deploy"]),
            ("@[a /review] /deploy", true, &["deploy"]),
            ("tab\t/review\u{a0}x", true, &["review"]),
            ("  /review then /deploy", true, &["review", "deploy"]),
            ("emoji \u{1F600} /review", true, &["review"]),
            ("/Review /review", true, &[]),
            ("dash /re-view /review- ok", true, &[]),
        ];
        for (text, typed, expected) in cases {
            let names: Vec<String> = mentioned(text, typed, resolve).into_iter().map(|mention| mention.skill_name).collect();
            assert_eq!(names, expected, "{text:?} typed={typed}");
        }
        let mention = SkillMention { skill_name: "review".into() };
        assert_eq!(mention.record(), json!({"type": "skill_mention", "skillName": "review"}));
        assert_eq!(
            mention.block(),
            "<system-reminder>\nThe user's message contains /review, which is the name of a skill. If they are asking you to run it, call the Skill tool with skill: \"review\", passing any arguments they gave as args. If they only mention it, do not run it.\n</system-reminder>"
        );
    }
}
