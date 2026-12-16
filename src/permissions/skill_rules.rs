use serde_json::Value;

use super::{anthropic_skill_alias, desktop_host_session, glob_matches};
use crate::skills::{Skill, SkillSource};

const NAMESPACE: &str = "anthropic-skills";

const DESKTOP_UPLOADS: &str = "local-desktop-app-uploads";

fn shape(rule: &str) -> (&str, Option<&str>) {
    let name = rule.strip_prefix('/').unwrap_or(rule);
    if name.ends_with(":*") || name.ends_with(" *") {
        (name, Some(&name[..name.len() - 2]))
    } else {
        (name, None)
    }
}

fn names(rule: &str, name: &str) -> bool {
    let (whole, prefix) = shape(rule);
    whole == name || prefix.is_some_and(|prefix| name.starts_with(prefix))
}

fn namespaced(name: &str) -> bool {
    name.starts_with(&format!("{NAMESPACE}:"))
}

fn covers(rule: &str, name: &str) -> bool {
    let Some(prefix) = shape(rule).1 else { return names(rule, name) };
    let lower = prefix.to_lowercase();
    let reserved = lower == NAMESPACE;
    if !reserved && !namespaced(&lower) {
        return !namespaced(&name.to_lowercase()) && names(rule, name);
    }
    (!reserved && name == prefix) || name.starts_with(&format!("{prefix}:"))
}

fn shown(skill: &Skill) -> &str {
    skill.display_name.as_deref().or(skill.front_name.as_deref()).unwrap_or(&skill.name)
}

fn doubled(name: &str) -> Option<&str> {
    let colon = name.find(':').filter(|colon| *colon > 0)?;
    let (plugin, skill) = (&name[..colon], &name[colon + 1..]);
    (skill == plugin && plugin != NAMESPACE).then_some(skill)
}

fn packaged_plugin_names(skill: &Skill) -> Vec<String> {
    if skill.source != SkillSource::Plugin {
        return Vec::new();
    }
    let Some(bare) = doubled(&skill.name).or_else(|| doubled(shown(skill))) else { return Vec::new() };
    let rest = &skill.name[skill.name.find(':').map_or(0, |colon| colon + 1)..];
    let mut out: Vec<String> = anthropic_skill_alias(&format!("{bare}:{bare}")).into_iter().collect();
    out.push(bare.to_string());
    if let Some(alias) = skill.front_name.as_deref().filter(|alias| !alias.contains(':') && *alias != bare) {
        out.push(format!("{NAMESPACE}:{alias}"));
    }
    if rest != bare && !rest.contains(':') {
        out.push(format!("{NAMESPACE}:{rest}"));
        out.push(rest.to_string());
    }
    out
}

fn packaged_synced_names(skill: &Skill) -> Vec<String> {
    if !matches!(skill.source, SkillSource::Synced | SkillSource::Plugin) {
        return Vec::new();
    }
    let Some(bare) = skill.name.strip_prefix(&format!("{NAMESPACE}:")) else { return Vec::new() };
    if bare.is_empty() || bare.contains(':') {
        return Vec::new();
    }
    let mut out: Vec<String> = anthropic_skill_alias(&skill.name).into_iter().collect();
    if let Some(display) = shown(skill).strip_prefix(&format!("{NAMESPACE}:")).filter(|display| *display != bare && !display.contains(':')) {
        out.extend([format!("{display}:{display}"), format!("{display}:{bare}"), display.to_string()]);
    }
    out
}

fn marketplace_plugin(skill: &Skill) -> bool {
    skill.source == SkillSource::Plugin
        && skill.plugin_repository.as_deref().is_some_and(own_marketplace)
        && crate::tools::ask_schema::entrypoint() == "cli"
        && crate::plugin_market::plugin_root() == crate::plugin_market::PluginRoot::Plugins
        && crate::env_registry::env_str("CLAUDE_CODE_PLUGIN_CACHE_DIR").is_none()
}

fn own_marketplace(repository: &str) -> bool {
    let Some(at) = repository.rfind('@').filter(|at| *at > 0) else { return false };
    let market = &repository[at + 1..];
    if market.is_empty() {
        return false;
    }
    let key = crate::plugin_market::marketplace_key(market.trim());
    !key.is_empty() && !crate::plugin_market::is_session_marketplace(&key) && !crate::plugin_market::claudeai_prefixed(market) && key != DESKTOP_UPLOADS
}

fn packaging(skill: &Skill) -> Vec<String> {
    let plugin = packaged_plugin_names(skill);
    let mut out = if plugin.is_empty() || marketplace_plugin(skill) { Vec::new() } else { plugin };
    out.extend(packaged_synced_names(skill));
    out
}

fn skill_form(rule: &str, ordinary: &[String], packaging: &[String]) -> bool {
    let Some(value) = rule.trim_start().strip_prefix("skill").and_then(|rest| rest.trim_start().strip_prefix(':')) else { return false };
    let value = value.trim();
    let candidates: Vec<&str> = match value.strip_prefix('/') {
        Some(rest) => vec![value, rest],
        None => vec![value],
    };
    candidates.iter().any(|candidate| {
        ordinary.iter().any(|name| glob_matches(candidate, name))
            || (!candidate.contains('*') || desktop_host_session()) && packaging.iter().any(|name| glob_matches(candidate, name))
    })
}

fn denies_skill(rule: &str, typed: &str, skill: &Skill) -> bool {
    let mut ordinary = vec![typed.to_string(), skill.name.clone()];
    if shown(skill) != skill.name {
        ordinary.push(shown(skill).to_string());
    }
    ordinary.extend(other_names(skill));
    ordinary.extend(crate::skills::directory_listing_name(skill));
    let packaging = packaging(skill);
    if skill_form(rule, &ordinary, &packaging) || ordinary.iter().any(|name| names(rule, name)) {
        return true;
    }
    packaging.iter().any(|name| {
        names(rule, name) && shape(rule).1.is_none_or(|prefix| prefix == name || desktop_host_session())
    })
}

fn other_names(skill: &Skill) -> Vec<String> {
    match skill.source {
        SkillSource::Plugin => {
            let (Some(front), Some(colon)) = (skill.front_name.as_deref(), skill.name.rfind(':')) else { return Vec::new() };
            let prefix = &skill.name[..=colon];
            let faced = if front.starts_with(prefix) { front.to_string() } else { format!("{prefix}{front}") };
            if faced == skill.name { Vec::new() } else { vec![faced] }
        }
        SkillSource::Synced => skill.name.strip_prefix(&format!("{NAMESPACE}:")).filter(|bare| !bare.is_empty()).map(|bare| vec![bare.to_string()]).unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldBack {
    Nonholder,
    Boundary,
}

fn held_back(rule: &str, typed: &str, found: Option<&Skill>) -> Option<HeldBack> {
    if allows(rule, typed, found) {
        return None;
    }
    let mut candidates = vec![typed];
    if let Some(skill) = found {
        candidates.push(&skill.name);
    }
    if !candidates.iter().any(|name| names(rule, name)) {
        return None;
    }
    Some(if candidates.iter().any(|name| covers(rule, name)) { HeldBack::Nonholder } else { HeldBack::Boundary })
}

pub(super) fn held_back_reason(allow: &[&str], typed: &str, found: Option<&Skill>) -> Option<String> {
    let mut held: Option<(&str, HeldBack)> = None;
    for rule in allow.iter().copied().filter(|rule| !rule.contains("@sha256:")) {
        match held_back(rule, typed, found) {
            Some(HeldBack::Nonholder) => held = Some((rule, HeldBack::Nonholder)),
            Some(HeldBack::Boundary) if held.is_none() => held = Some((rule, HeldBack::Boundary)),
            _ => {}
        }
    }
    let (rule, kind) = held?;
    let name = found.map_or(typed, |skill| skill.name.as_str());
    let prefix = shape(rule).1;
    let lower = prefix.map(str::to_lowercase);
    let reserved_rule = match &lower {
        Some(lower) => lower == NAMESPACE || namespaced(lower),
        None => namespaced(&rule.to_lowercase()),
    };
    let namespace = crate::skills::reserved_namespace(name).unwrap_or(name);
    let reach = if reserved_rule {
        format!("Skill({rule}) only covers skills synced from your claude.ai account.")
    } else {
        format!("Skill({rule}) does not cover \"{namespace}:\" names, which are reserved for skills synced from your claude.ai account.")
    };
    Some(match (kind, prefix) {
        (HeldBack::Nonholder, _) => {
            let source = match found.filter(|skill| skill.source == SkillSource::Plugin).and_then(|skill| skill.plugin_repository.as_deref()) {
                Some(repository) => format!("comes from the plugin \"{}\"", repository.rfind('@').filter(|at| *at > 0).map_or(repository, |at| &repository[..at])),
                None => "is not synced".to_string(),
            };
            format!("{reach} {name} {source}, so no rule for that name can pre-approve it; it needs approval each time.")
        }
        (HeldBack::Boundary, Some(prefix)) if lower.as_deref() == Some(NAMESPACE) => {
            format!("Skill({rule}) only covers names starting with \"{prefix}:\". Add Skill({name}) to allow {name} without asking.")
        }
        (HeldBack::Boundary, Some(prefix)) if reserved_rule => {
            format!("Skill({rule}) only covers {prefix} and names starting with \"{prefix}:\". Add Skill({name}) to allow {name} without asking.")
        }
        (HeldBack::Boundary, _) => format!("{reach} Add Skill({name}) to allow {name} without asking."),
    })
}

pub(super) fn denies(rule: &str, typed: &str, found: &[&Skill]) -> bool {
    found.iter().any(|skill| denies_skill(rule, typed, skill))
}

pub(super) fn allows(rule: &str, typed: &str, found: Option<&Skill>) -> bool {
    let synced = found.is_some_and(|skill| skill.source == SkillSource::Synced);
    let mut candidates = vec![typed];
    if let Some(skill) = found {
        candidates.push(&skill.name);
    }
    candidates.into_iter().any(|name| covers(rule, name) && (synced || crate::skills::reserved_namespace(name).is_none()))
}

pub(super) fn resolve<'a>(skills: &'a [Skill], typed: &str) -> Vec<&'a Skill> {
    let found: Vec<&Skill> = skills.iter().filter(|skill| skill.name == typed || skill.front_name.as_deref() == Some(typed)).collect();
    if !found.is_empty() {
        return found;
    }
    crate::skills::find_by_listing_name(skills, typed).into_iter().collect()
}

pub(super) fn typed(input: &Value) -> &str {
    input.get("skill").and_then(Value::as_str).unwrap_or_default().trim().trim_start_matches('/')
}

pub(crate) fn rule_names_command(rule: &str, name: &str, cwd: &std::path::Path) -> bool {
    let skills = crate::skills::discover(cwd);
    let found = resolve(&skills, name);
    if found.is_empty() {
        let ordinary = [name.to_string()];
        return skill_form(rule, &ordinary, &[]) || names(rule, name);
    }
    denies(rule, name, &found)
}

pub(crate) fn rule_allows_command(rule: &str, name: &str, cwd: &std::path::Path) -> bool {
    let skills = crate::skills::discover(cwd);
    allows(rule, name, resolve(&skills, name).first().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, source: SkillSource, repository: Option<&str>) -> Skill {
        let mut skill = crate::skills::blank_for_test(name);
        skill.source = source;
        skill.plugin_repository = repository.map(str::to_string);
        skill
    }

    #[test]
    fn an_anthropic_skills_deny_blocks_the_skill_desktop_delivers_as_a_plugin() {
        let uploaded = skill("pdf:pdf", SkillSource::Plugin, Some("pdf@local-desktop-app-uploads"));
        assert!(denies("anthropic-skills:pdf", "pdf:pdf", &[&uploaded]));
        assert!(denies("pdf", "pdf:pdf", &[&uploaded]));
        assert!(!denies("anthropic-skills:docx", "pdf:pdf", &[&uploaded]));
        let market = skill("pdf:pdf", SkillSource::Plugin, Some("pdf@acme-tools"));
        assert!(denies("pdf:pdf", "pdf:pdf", &[&market]));
    }

    #[test]
    fn a_plugins_own_marketplace_is_told_by_its_folded_name() {
        assert!(own_marketplace("pdf@acme-tools"));
        assert!(own_marketplace("pdf@claude-plugins-official"));
        assert!(!own_marketplace("pdf@synced"));
        assert!(!own_marketplace("pdf@ Inline. "));
        assert!(!own_marketplace("pdf@Local Desktop App Uploads"));
        assert!(!own_marketplace("pdf@claudeai-team"));
        assert!(!own_marketplace("@acme"));
        assert!(!own_marketplace("pdf@"));
        assert!(!own_marketplace("pdf"));
    }

    #[test]
    fn a_deny_names_a_directory_plugins_skill_by_its_listing_name() {
        let listed = "0F8FAD5B-D9CB-469F-A165-70867728950E:weekly";
        let mut synced = skill("notes:weekly", SkillSource::Plugin, Some("notes@synced"));
        synced.path = Some(std::path::PathBuf::from("/plugins/synced/0F8FAD5B-D9CB-469F-A165-70867728950E/skills/weekly/SKILL.md"));
        assert!(denies(listed, "notes:weekly", &[&synced]));
        assert!(denies(&format!("skill:{listed}"), "notes:weekly", &[&synced]));
        let skills = [synced.clone()];
        let found = resolve(&skills, listed);
        assert_eq!(found.iter().map(|skill| skill.name.as_str()).collect::<Vec<_>>(), ["notes:weekly"]);
        assert!(denies("notes:weekly", listed, &found));
        let mut market = synced;
        market.plugin_repository = Some("notes@market".into());
        assert!(!denies(listed, "notes:weekly", &[&market]));
    }

    #[test]
    fn a_skill_form_deny_matches_the_synced_skills_display_name() {
        let mut synced = skill("anthropic-skills:weekly", SkillSource::Synced, None);
        synced.display_name = Some("anthropic-skills:review".into());
        assert!(denies("skill:review", "anthropic-skills:weekly", &[&synced]));
        assert!(denies("review:weekly", "anthropic-skills:weekly", &[&synced]));
        assert!(denies("weekly:weekly", "anthropic-skills:weekly", &[&synced]));
        assert!(!denies("skill:other", "anthropic-skills:weekly", &[&synced]));
    }

    #[test]
    fn an_anthropic_skills_deny_matches_a_packaged_skills_alias() {
        let mut uploaded = skill("pdf:pdf", SkillSource::Plugin, Some("pdf@local-desktop-app-uploads"));
        uploaded.front_name = Some("pdf-tools".into());
        assert!(denies("anthropic-skills:pdf-tools", "pdf:pdf", &[&uploaded]));
        assert!(!denies("anthropic-skills:docx", "pdf:pdf", &[&uploaded]));
    }

    #[test]
    fn an_anthropic_skills_wildcard_allow_covers_only_synced_skills() {
        let synced = skill("anthropic-skills:pdf", SkillSource::Synced, None);
        assert!(allows("anthropic-skills:*", "anthropic-skills:pdf", Some(&synced)));
        let impostor = skill("anthropic-skills:pdf", SkillSource::Plugin, Some("x@acme"));
        assert!(!allows("anthropic-skills:*", "anthropic-skills:pdf", Some(&impostor)));
        let local = skill("deploy", SkillSource::Project, None);
        assert!(!allows("anthropic-skills:*", "deploy", Some(&local)), "the prefix covers only names under it");
        assert!(allows("deploy", "deploy", Some(&local)));
        assert!(allows("dep:*", "dep:x", None));
        assert!(!allows("anth:*", "anthropic-skills:pdf", Some(&synced)), "another prefix covers no reserved name");
    }

    #[test]
    fn a_deny_names_a_plugin_skill_by_its_shown_name_and_a_synced_one_bare() {
        let mut plugin = skill("tools:fmt", SkillSource::Plugin, Some("tools@acme"));
        plugin.front_name = Some("formatter".into());
        assert!(denies("tools:formatter", "tools:fmt", &[&plugin]));
        assert!(denies("skill:tools:formatter", "tools:fmt", &[&plugin]));
        assert!(!denies("tools:other", "tools:fmt", &[&plugin]));
        let synced = skill("anthropic-skills:pdf", SkillSource::Synced, None);
        assert!(denies("pdf", "anthropic-skills:pdf", &[&synced]));
        let project = skill("pdf", SkillSource::Project, None);
        assert!(!denies("anthropic-skills:pdf", "pdf", &[&project]));
    }

    #[test]
    fn an_allow_rule_held_back_by_the_reserved_namespace_says_why() {
        let impostor = skill("anthropic-skills:pdf", SkillSource::Plugin, Some("anthropic-skills@acme"));
        assert_eq!(
            held_back_reason(&["anthropic-skills:*"], "anthropic-skills:pdf", Some(&impostor)).as_deref(),
            Some("Skill(anthropic-skills:*) only covers skills synced from your claude.ai account. anthropic-skills:pdf comes from the plugin \"anthropic-skills\", so no rule for that name can pre-approve it; it needs approval each time.")
        );
        let synced = skill("anthropic-skills:pdf", SkillSource::Synced, None);
        assert_eq!(
            held_back_reason(&["anth:*"], "anthropic-skills:pdf", Some(&synced)).as_deref(),
            Some("Skill(anth:*) does not cover \"anthropic-skills:\" names, which are reserved for skills synced from your claude.ai account. Add Skill(anthropic-skills:pdf) to allow anthropic-skills:pdf without asking.")
        );
        assert_eq!(held_back_reason(&["anthropic-skills:*"], "anthropic-skills:pdf", Some(&synced)), None);
        assert_eq!(held_back_reason(&["deploy"], "anthropic-skills:pdf", Some(&impostor)), None);
        assert!(held_back_reason(&["anth:*", "anthropic-skills:*"], "anthropic-skills:pdf", Some(&impostor)).is_some_and(|reason| reason.contains("comes from the plugin")));
    }
}
