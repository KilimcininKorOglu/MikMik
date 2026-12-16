//! What a session's peek shows besides its row (`Iu`, 350588631).

use serde_json::{Map, Value};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Question {
    pub text: String,
    pub options: Vec<(String, Option<String>)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Peek {
    /// `block.questions` of a blocked session.
    pub questions: Vec<Question>,
    /// `output` entries no child link already shows.
    pub outputs: Vec<(String, String)>,
    /// A plain `suggestedReply` Tab accepts.
    pub suggested: Option<String>,
    /// An approval ask (`Wi`, 350470307): enter opens it to answer.
    pub approval: bool,
}

/// `_Te` (`!` or `/` lines are not plain replies).
fn plain_reply(text: &str) -> bool {
    let text = text.trim_start();
    !text.starts_with('!') && !text.starts_with('/')
}

/// `VXr`: a needs line that asks to approve something.
pub(super) fn approval_ask(needs: Option<&str>) -> bool {
    needs.is_some_and(|needs| needs.starts_with("approve ") || needs.contains(" \u{b7} approve "))
}

/// `Ee` in `Iu`: an output that only repeats one of the child links.
fn repeats_link(value: &str, links: &[&str]) -> bool {
    links.iter().any(|href| {
        value.find(href).is_some_and(|at| {
            let after = value[at + href.len()..].chars().next();
            !after.is_some_and(|ch| ch.is_alphanumeric() || ch == '_') && value.len() - href.len() < 16
        })
    })
}

pub(super) fn load(record: Option<&Map<String, Value>>, has_needs: bool) -> Peek {
    let Some(record) = record else { return Peek::default() };
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
    let blocked = text("tempo") == "blocked";
    let block = record.get("block").filter(|block| !block.is_null());
    let questions: Vec<Question> = block
        .filter(|_| blocked)
        .and_then(|block| block.get("questions"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|question| Question {
            text: question.get("question").and_then(Value::as_str).unwrap_or_default().to_string(),
            options: question
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|option| {
                    let label = option.get("label").and_then(Value::as_str).unwrap_or_default().to_string();
                    let description = option.get("description").and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_string);
                    (label, description)
                })
                .collect(),
        })
        .collect();
    let links: Vec<&str> = record
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|child| child.get("href").and_then(Value::as_str))
        .collect();
    let outputs = if has_needs {
        Vec::new()
    } else {
        record
            .get("output")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .filter(|(_, value)| !repeats_link(value, &links))
            .collect()
    };
    let has_questions = block.and_then(|block| block.get("questions")).is_some_and(|questions| !questions.is_null());
    let suggested = record
        .get("suggestedReply")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reply| blocked && !has_questions && !reply.is_empty() && plain_reply(reply))
        .map(str::to_string);
    let terminal = matches!(text("state"), "done" | "failed" | "stopped") && text("tempo") != "active";
    let exec_without_flags = text("template") == "exec"
        && record.get("respawnFlags").and_then(Value::as_array).is_none_or(Vec::is_empty);
    let daemon = record.get("backend").and_then(Value::as_str).is_none_or(|backend| backend == "daemon");
    let approval = daemon && !exec_without_flags && !terminal && blocked && text("state") != "blocked"
        && block.is_none() && approval_ask(record.get("needs").and_then(Value::as_str));
    Peek { questions, outputs, suggested, approval }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn peek_reads_questions_outputs_suggestions_and_approval_asks() {
        let asked = record(serde_json::json!({"state": "working", "tempo": "blocked", "needs": "Pick one",
            "block": {"questions": [{"question": "Which?", "options": [{"label": "A", "description": "first"}, {"label": "B"}]}]},
            "suggestedReply": "yes"}));
        let peek = load(Some(&asked), true);
        assert_eq!(peek.questions[0].options, [("A".to_string(), Some("first".to_string())), ("B".to_string(), None)]);
        assert_eq!(peek.suggested, None);
        assert!(!peek.approval);
        let done = record(serde_json::json!({"state": "done", "tempo": "idle",
            "output": {"result": "all good", "pr": "https://github.com/o/r/pull/4"},
            "children": [{"id": "4", "href": "https://github.com/o/r/pull/4"}]}));
        assert_eq!(load(Some(&done), false).outputs, [("result".to_string(), "all good".to_string())]);
        let ask = record(serde_json::json!({"state": "working", "tempo": "blocked", "needs": "approve Bash(rm -rf x)",
            "suggestedReply": "go ahead"}));
        let peek = load(Some(&ask), true);
        assert!(peek.approval);
        assert_eq!(peek.suggested.as_deref(), Some("go ahead"));
        let slash = record(serde_json::json!({"state": "working", "tempo": "blocked", "suggestedReply": "/stop"}));
        assert_eq!(load(Some(&slash), true).suggested, None);
    }
}
