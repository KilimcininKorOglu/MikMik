use serde_json::{Map, Value};

const CREATE_KEYS: [&str; 4] = ["subject", "description", "activeForm", "metadata"];

fn filled(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
}

fn lists_tasks(map: &Map<String, Value>) -> bool {
    map.contains_key("tasks") || map.contains_key("todos")
}

fn agent_shaped(map: &Map<String, Value>) -> bool {
    map.contains_key("prompt") || map.contains_key("subagent_type")
}

fn misdirected(map: &Map<String, Value>) -> bool {
    agent_shaped(map) && !(filled(map.get("subject")) && filled(map.get("description")))
}

fn subject_from(description: &str) -> String {
    let line = description.split('\n').next().unwrap_or_default().trim();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= 80 {
        return line.to_string();
    }
    let head: String = chars[..80].iter().collect();
    let cut = match head.rfind(' ') {
        Some(space) if head[..space].chars().count() > 40 => &head[..space],
        _ => head.as_str(),
    };
    cut.trim().to_string()
}

pub(crate) fn create(input: &Value) -> Option<Value> {
    let map = input.as_object()?;
    if lists_tasks(map) {
        return None;
    }
    let mut out = map.clone();
    if misdirected(&out) {
        return None;
    }
    let mut changed = false;
    if !out.contains_key("subject") && !out.contains_key("description") && out.contains_key("task") {
        match out.get("task").cloned() {
            Some(Value::String(text)) if !text.trim().is_empty() => {
                out.remove("task");
                out.insert("description".into(), Value::String(text));
            }
            Some(Value::Object(task)) => {
                if lists_tasks(&task) || misdirected(&task) {
                    return None;
                }
                out.remove("task");
                out.extend(task);
            }
            _ => return None,
        }
        changed = true;
    }
    for (aliases, key) in [(&["title", "name"][..], "subject"), (&["content"][..], "description"), (&["active_form"][..], "activeForm")] {
        for alias in aliases {
            if out.contains_key(*alias) && !out.contains_key(key) && filled(out.get(*alias)) {
                let value = out.remove(*alias).unwrap_or_default();
                out.insert(key.into(), value);
                changed = true;
            }
        }
    }
    if filled(out.get("subject")) && !out.contains_key("description") {
        let subject = out.get("subject").cloned().unwrap_or_default();
        out.insert("description".into(), subject);
        changed = true;
    } else if filled(out.get("description")) && !out.contains_key("subject") {
        let subject = subject_from(out.get("description").and_then(Value::as_str).unwrap_or_default());
        out.insert("subject".into(), Value::String(subject));
        changed = true;
    }
    if filled(out.get("subject")) && filled(out.get("description")) {
        let before = out.len();
        out.retain(|key, _| CREATE_KEYS.contains(&key.as_str()));
        changed |= out.len() != before;
        if out.get("activeForm").is_some_and(|value| !value.is_string()) {
            out.remove("activeForm");
            changed = true;
        }
        if out.get("metadata").is_some_and(|value| !value.is_object()) {
            out.remove("metadata");
            changed = true;
        }
    }
    changed.then_some(Value::Object(out))
}

pub(crate) fn update(input: &Value) -> Option<Value> {
    let mut out = input.as_object()?.clone();
    let mut changed = false;
    for (aliases, key) in [(&["id", "task_id"][..], "taskId"), (&["active_form"][..], "activeForm")] {
        for alias in aliases {
            if out.contains_key(*alias) && !out.contains_key(key) && filled(out.get(*alias)) {
                let value = out.remove(*alias).unwrap_or_default();
                out.insert(key.into(), value);
                changed = true;
            }
        }
    }
    changed.then_some(Value::Object(out))
}

pub(crate) fn create_steer(input: &Value, short: bool) -> Option<&'static str> {
    let map = input.as_object()?;
    let task = map.get("task").and_then(Value::as_object);
    if lists_tasks(map) || task.is_some_and(lists_tasks) {
        return Some(if short {
            "TaskCreate creates ONE task per call and has no `tasks` or `todos` parameter. Call TaskCreate once per task, passing `subject` (a short title) as a top-level string parameter."
        } else {
            "TaskCreate creates ONE task per call and has no `tasks` or `todos` parameter. Call TaskCreate once per task, passing `subject` (a brief title) and `description` (what needs to be done) as top-level string parameters."
        });
    }
    if (agent_shaped(map) || task.is_some_and(agent_shaped)) && !(filled(map.get("subject")) && filled(map.get("description"))) {
        return Some(if short {
            "This call used Agent-tool parameters (`prompt`/`subagent_type`). TaskCreate adds an item to the task list and takes a `subject` string parameter. To delegate work to a subagent, use the Agent tool instead."
        } else {
            "This call used Agent-tool parameters (`prompt`/`subagent_type`). TaskCreate adds an item to the task list and takes `subject` and `description` string parameters. To delegate work to a subagent, use the Agent tool instead."
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_task_create_calls_are_rewritten_into_the_tool_shape() {
        assert_eq!(create(&json!({"title": "Fix login", "priority": "high"})), Some(json!({"subject": "Fix login", "description": "Fix login"})));
        assert_eq!(create(&json!({"task": "Write the docs"})), Some(json!({"description": "Write the docs", "subject": "Write the docs"})));
        let long = "Investigate why the nightly build of the payments service keeps failing on the integration stage\nmore";
        assert_eq!(
            create(&json!({"content": long})).unwrap()["subject"],
            json!("Investigate why the nightly build of the payments service keeps failing on the")
        );
        assert_eq!(create(&json!({"subject": "a", "description": "b"})), None);
        assert_eq!(create(&json!({"todos": [{"content": "x"}]})), None);
        assert_eq!(update(&json!({"task_id": "3", "status": "completed"})), Some(json!({"status": "completed", "taskId": "3"})));
    }

    #[test]
    fn a_list_or_an_agent_call_is_told_what_task_create_takes() {
        assert!(create_steer(&json!({"todos": []}), false).unwrap().starts_with("TaskCreate creates ONE task per call"));
        assert!(create_steer(&json!({"task": {"tasks": []}}), true).unwrap().ends_with("passing `subject` (a short title) as a top-level string parameter."));
        assert!(create_steer(&json!({"prompt": "go", "subagent_type": "x"}), false).unwrap().ends_with("use the Agent tool instead."));
        assert_eq!(create_steer(&json!({"prompt": "go", "subject": "s", "description": "d"}), false), None);
    }
}
