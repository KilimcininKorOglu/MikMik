use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

const DEPTH: usize = 32;
const NODES: usize = 20_000;
const CHARS: usize = 100_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SkillFacts {
    pub frontmatter: Option<Map<String, Value>>,
    pub source: String,
    pub plugin_name: Option<String>,
    pub path: Option<std::path::PathBuf>,
}

pub(super) fn bound_problem(value: &Value) -> Option<String> {
    fn walk(value: &Value, depth: usize, nodes: &mut usize, chars: &mut usize) -> Option<String> {
        if depth > DEPTH {
            return Some(format!("nests deeper than {DEPTH}"));
        }
        *nodes += 1;
        match value {
            Value::Null | Value::Bool(_) => *chars += 5,
            Value::String(text) => *chars += text.encode_utf16().count() + 2,
            Value::Number(number) => *chars += number.to_string().len(),
            Value::Array(items) => {
                *chars += 2;
                for item in items {
                    if let Some(problem) = walk(item, depth + 1, nodes, chars) {
                        return Some(problem);
                    }
                }
            }
            Value::Object(map) => {
                *chars += 2;
                for (key, item) in map {
                    *chars += key.encode_utf16().count() + 3;
                    if let Some(problem) = walk(item, depth + 1, nodes, chars) {
                        return Some(problem);
                    }
                }
            }
        }
        if *nodes > NODES {
            return Some(format!("holds more than {NODES} values"));
        }
        (*chars > CHARS).then(|| format!("serializes to more than {CHARS} characters"))
    }
    walk(value, 0, &mut 0, &mut 0)
}

fn without_reserved(value: &Value, left: &mut std::collections::BTreeSet<&'static str>) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(|item| without_reserved(item, left)).collect()),
        Value::Object(map) => {
            let mut kept = Map::new();
            for (key, item) in map {
                match key.as_str() {
                    "__proto__" => {}
                    "constructor" => {
                        left.insert("constructor");
                    }
                    "prototype" => {
                        left.insert("prototype");
                    }
                    _ => {
                        kept.insert(key.clone(), without_reserved(item, left));
                    }
                }
            }
            Value::Object(kept)
        }
        other => other.clone(),
    }
}

fn handed(skill: &str, frontmatter: Option<&Map<String, Value>>) -> (Value, Option<String>) {
    let Some(frontmatter) = frontmatter else { return (json!({}), None) };
    let mut left = std::collections::BTreeSet::new();
    let copied = without_reserved(&Value::Object(frontmatter.clone()), &mut left);
    let problem = match bound_problem(&copied) {
        None if left.is_empty() => return (copied, None),
        None => return (copied, Some(format!("left out {}", left.iter().map(|key| format!("a key {key}")).collect::<Vec<_>>().join(" and ")))),
        Some(problem) => problem,
    };
    crate::skills::debug_log_at("WARN", &format!("skill.prompt: {skill}'s frontmatter is handed as {{}} ({problem})"));
    (json!({}), Some(problem))
}

pub(crate) fn input(skill: &str, text: &str, facts: &SkillFacts) -> Value {
    let (frontmatter, problem) = handed(skill, facts.frontmatter.as_ref());
    let mut input = json!({ "skill": skill, "text": text, "frontmatter": frontmatter, "source": facts.source });
    if let Some(problem) = problem {
        input["frontmatterProblem"] = json!(problem);
    }
    if let Some(name) = &facts.plugin_name {
        input["pluginName"] = json!(name);
    }
    if let Some(path) = &facts.path {
        input["path"] = json!(path.to_string_lossy());
    }
    input
}

pub(super) async fn raise(engine: &super::Engine, input: Value) -> Option<Result<String, String>> {
    let raised = engine.raise_with("skill.prompt", input, |e| async move { (json!({ "text": e.get("text").cloned().unwrap_or(Value::Null) }), ()) }).await?;
    Some(raised.made.and_then(|made| made.get("text").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "no { text }".to_string())))
}

const WAIT: Duration = Duration::from_secs(60);

pub(crate) fn rewrite(skill: &str, text: String, facts: impl FnOnce() -> SkillFacts) -> String {
    if !super::may_hear("skill.prompt") {
        return text;
    }
    let (Some(engine), Some(io)) = (super::current(), super::IO_RUNTIME.as_ref()) else { return text };
    let event = input(skill, &text, &facts());
    let (tx, rx) = std::sync::mpsc::channel();
    io.spawn(async move {
        let _ = tx.send(raise(&engine, event).await);
    });
    match rx.recv_timeout(WAIT) {
        Ok(Some(Ok(rewritten))) => rewritten,
        Ok(Some(Err(error))) => {
            crate::skills::debug_log_at("ERROR", &format!("skill.prompt ({skill}): {error}"));
            text
        }
        Ok(None) | Err(_) => text,
    }
}

pub(crate) fn facts_of_file(source: &str, plugin_name: Option<String>, path: &Path, file_text: &str) -> SkillFacts {
    let (values, _) = crate::skills::split_frontmatter_values(file_text);
    let frontmatter = values.iter().map(|(key, value)| (key.clone(), value.yaml())).collect();
    SkillFacts { frontmatter: Some(frontmatter), source: source.to_string(), plugin_name, path: Some(path.to_path_buf()) }
}

pub(crate) fn built_in() -> SkillFacts {
    SkillFacts { frontmatter: None, source: "built-in".into(), plugin_name: None, path: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mod_reads_where_a_skill_came_from_and_rewrites_its_prompt() {
        let (dir, engine, rt) = super::super::prompt_box::started("guard", "export const register = (on) => {\n\
              on('skill.prompt', { skill: 'acme:ship' }, async ($, e, next) => {\n\
                const made = await next(e)\n\
                return { text: made.text + '\\n' + [e.source, e.pluginName, e.path, e.frontmatter.description, e.frontmatter.model ?? 'none', e.frontmatterProblem].join('|') }\n\
              })\n\
              on('skill.prompt', { skill: 'pinned' }, ($, e, next) => next({ ...e, source: 'built-in' }))\n\
              on('skill.prompt', { skill: 'fm' }, ($, e, next) => next({ ...e, frontmatter: { ...e.frontmatter, tag: 'mine' } }))\n\
            }\n");
        let file = "---\ndescription: Ship it\nconstructor: x\nallowed-tools: [Bash]\n---\nShip the branch.\n";
        let facts = facts_of_file("plugin", Some("acme".into()), std::path::Path::new("/p/acme/skills/ship/SKILL.md"), file);
        rt.block_on(async {
            let made = raise(&engine, input("acme:ship", "Ship the branch.", &facts)).await;
            assert_eq!(made, Some(Ok("Ship the branch.\nplugin|acme|/p/acme/skills/ship/SKILL.md|Ship it|none|left out a key constructor".to_string())));
            assert_eq!(raise(&engine, input("other", "t", &built_in())).await, None);
            let refused = raise(&engine, input("pinned", "t", &SkillFacts { source: "userSettings".into(), ..built_in() })).await;
            assert_eq!(refused, Some(Ok("t".to_string())));
            assert!(engine.host.state().failures.contains_key("guard#1 skill.prompt threw"), "the hook that changed the source failed");
            assert_eq!(raise(&engine, input("fm", "t", &built_in())).await, Some(Ok("t".to_string())));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_frontmatter_keeps_its_values_and_leaves_out_what_a_merge_would_take_to_a_prototype() {
        let mut frontmatter = Map::new();
        frontmatter.insert("description".into(), json!("Ship it"));
        frontmatter.insert("allowed-tools".into(), json!(["Bash(git:*)"]));
        frontmatter.insert("prototype".into(), json!(1));
        frontmatter.insert("meta".into(), json!({ "constructor": 2, "__proto__": 3, "kept": true }));
        let facts = SkillFacts { frontmatter: Some(frontmatter), source: "projectSettings".into(), plugin_name: None, path: Some("/w/.claude/skills/ship/SKILL.md".into()) };
        let made = input("ship", "Ship the branch.", &facts);
        assert_eq!(made["frontmatter"], json!({ "description": "Ship it", "allowed-tools": ["Bash(git:*)"], "meta": { "kept": true } }));
        assert_eq!(made["frontmatterProblem"], "left out a key constructor and a key prototype");
        assert_eq!(made["source"], "projectSettings");
        assert_eq!(made["path"], "/w/.claude/skills/ship/SKILL.md");
        assert!(made.get("pluginName").is_none());
        let deep = (0..40).fold(json!("x"), |inner, _| json!([inner]));
        let mut past = Map::new();
        past.insert("deep".into(), deep);
        let facts = SkillFacts { frontmatter: Some(past), source: "userSettings".into(), ..SkillFacts::default() };
        let made = input("deep", "t", &facts);
        assert_eq!((made["frontmatter"].clone(), made["frontmatterProblem"].clone()), (json!({}), json!("nests deeper than 32")));
        let made = input("commit", "t", &built_in());
        assert_eq!(made, json!({ "skill": "commit", "text": "t", "frontmatter": {}, "source": "built-in" }));
    }
}
