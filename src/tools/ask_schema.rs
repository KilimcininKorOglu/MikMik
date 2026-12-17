use serde_json::{json, Value};

use super::ToolDef;

const NAME: &str = "AskUserQuestion";

const USAGE: &str = "Use this tool only when you are blocked on a decision that is genuinely the user's to make: one you cannot resolve from the request, the code, or sensible defaults.\n\nUsage notes:\n- Users will always be able to select \"Other\" to provide custom text input\n- Use multiSelect: true to allow multiple answers to be selected for a question\n- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label\n";
const PLAN_NOTE: &str = "\nPlan mode note: To switch into plan mode, use EnterPlanMode (not this tool). Once in plan mode, use this tool to clarify requirements or choose between approaches BEFORE finalizing your plan. Do NOT use this tool to ask \"Is my plan ready?\", \"Should I proceed?\", or otherwise reference \"the plan\" in questions \u{2014} the user cannot see the plan until you call ExitPlanMode for approval.\n";
const RESERVE_NOTE: &str = "\nReserve this for decisions where the user's answer changes what you do next \u{2014} not for choices with a conventional default or facts you can verify in the codebase yourself. In those cases pick the obvious option, mention it in your response, and proceed.\n";
const DIALOG_NOTE: &str = "\nThe user may see only the question dialog: tool results and text you wrote earlier in this turn may not be on their screen while it is open. Make each question stand on its own: if it depends on something you found, say so briefly, and name the items you are asking about in the question itself.\n";
const EXTENDED_NOTE: &str = "\nExtended questions (this host renders them):\n- Put the most important question first.\n- Omit \"kind\" for an ordinary choice question. Use \"kind\": \"text\" for an open-ended question (a text box, no options) and \"kind\": \"number\" with \"min\"/\"max\" (optionally \"step\", \"defaultValue\", \"unit\") for a quantity. Prefer choices whenever the likely answers can be listed.\n- Set multiSelect: true on choice questions unless the options are mutually exclusive (people answering are often still exploring).\n- Optional \"title\" is one short line above the questions; optional per-question \"description\" is one helper line. Option descriptions are optional here too: add one only when the label alone would be ambiguous.\n- Do not add \"Other\" or \"Skip\" options: the user can always type their own answer or leave a question unanswered. The user can also ask you for more questions; when the result says so, call this tool again with follow-up questions before doing the task.\n";
const PREVIEW_MARKDOWN: &str = "\nPreview feature:\nUse the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:\n- ASCII mockups of UI layouts or components\n- Code snippets showing different implementations\n- Diagram variations\n- Configuration examples\n\nPreview content is rendered as markdown in a monospace box. Multi-line text with newlines is supported. When any option has a preview, the UI switches to a side-by-side layout with a vertical option list on the left and preview on the right. Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).\n";
const PREVIEW_HTML: &str = "\nPreview feature:\nUse the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:\n- HTML mockups of UI layouts or components\n- Formatted code snippets showing different implementations\n- Visual comparisons or diagrams\n\nPreview content must be a self-contained HTML fragment (no <html>/<body> wrapper, no <script> or <style> tags \u{2014} use inline style attributes instead). Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).\n";

const SKIPPED_LABEL: &str = "[No preference]";

const QUESTIONS_DESCRIPTION: &str = "Questions to ask the user (1-4 questions)";
const QUESTIONS_DESCRIPTION_FIXED: &str = "Questions to ask the user (1-4 questions). The 1-4 questions and 2-4 options bounds are hard schema constraints; do not exceed them even if the user requests more \u{2014} split into multiple calls instead.";
const OPTIONS_DESCRIPTION: &str = "The available choices for this question. Must have 2-4 options. Each option should be a distinct, mutually exclusive choice (unless multiSelect is enabled). There should be no 'Other' option, that will be provided automatically.";
const OPTIONS_DESCRIPTION_FIXED: &str = "The available choices for this question. Must have 2-4 options (this cap applies to multiSelect too \u{2014} group or split if you have more). Each option should be a distinct choice; mutually exclusive unless multiSelect is enabled. There should be no 'Other' option, that will be provided automatically.";

const EXTRA_HOSTS: [&str; 6] = ["sdk-ts", "sdk-py", "sdk-cli", "local-agent", "claude-desktop", "claude-desktop-3p"];

fn env_set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

pub(crate) fn entrypoint() -> String {
    let print = !crate::transcript::interactive();
    match crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|value| !value.is_empty()) {
        Some(value) if value == "local_agent" => "local-agent".into(),
        Some(value) if value == "cli" && print => "sdk-cli".into(),
        Some(value) => value,
        None if crate::config::env_flag("CLAUDE_CODE_ACTION") == Some(true) => "claude-code-github-action".into(),
        None if print => "sdk-cli".into(),
        None => "cli".into(),
    }
}

fn client_type(entrypoint: &str) -> &'static str {
    if crate::config::env_flag("GITHUB_ACTIONS") == Some(true) {
        return "github-action";
    }
    match entrypoint {
        "sdk-ts" => return "sdk-typescript",
        "sdk-py" => return "sdk-python",
        "sdk-cli" => return "sdk-cli",
        "claude-vscode" => return "claude-vscode",
        "local-agent" => return "local-agent",
        "claude-desktop" => return "claude-desktop",
        _ => {}
    }
    if entrypoint == "remote"
        || entrypoint.starts_with("remote_")
        || env_set("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
        || env_set("CLAUDE_SESSION_INGRESS_TOKEN_FILE")
    {
        return "remote";
    }
    "cli"
}

fn extras_host() -> bool {
    let entry = entrypoint();
    EXTRA_HOSTS.contains(&entry.as_str()) || client_type(&entry) == "remote"
}

pub fn extended() -> bool {
    extras_host() && crate::env_registry::env_bool("CLAUDE_CODE_QUESTION_EXTENDED")
}

pub fn optional_descriptions() -> bool {
    extras_host() && crate::env_registry::env_bool("CLAUDE_CODE_QUESTION_OPTIONAL_DESCRIPTIONS")
}

fn terminal_questions() -> bool {
    crate::transcript::interactive() && !extras_host()
}

pub fn preview_format() -> Option<&'static str> {
    if terminal_questions() {
        return None;
    }
    match crate::runtime_env::var("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT").as_deref() {
        Ok("markdown") => return Some("markdown"),
        Ok("html") => return Some("html"),
        _ => {}
    }
    let entry = entrypoint();
    let client = client_type(&entry);
    let headless = !crate::transcript::interactive();
    let host_without_previews = client.starts_with("sdk-")
        || matches!(client, "claude-desktop" | "local-agent" | "remote")
        || ((client == "claude-vscode" || entry == "claude-desktop-3p") && headless);
    (!host_without_previews).then_some("markdown")
}

fn schema_description_fixes() -> bool {
    crate::config::growthbook_feature("juniper_shoal")
        .and_then(|value| value.get("thistle_skein").and_then(Value::as_bool))
        == Some(true)
}

fn schemas() -> &'static Value {
    static SCHEMAS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(|| serde_json::from_str(include_str!("../../assets/ask_user_schemas.json")).unwrap_or(Value::Null))
}

pub fn schema() -> Value {
    if extended() {
        return schemas()["extended"].clone();
    }
    let mut schema = schemas()[if optional_descriptions() { "optionalDescriptions" } else { "default" }].clone();
    if terminal_questions() {
        if let Some(Value::Object(option)) = schema.pointer_mut("/properties/questions/items/properties/options/items") {
            if let Some(Value::Object(fields)) = option.get_mut("properties") {
                fields.remove("preview");
            }
            if let Some(extra) = option.shift_remove("additionalProperties") {
                option.shift_insert(0, "additionalProperties".into(), extra);
            }
        }
    }
    if schema_description_fixes() {
        if let Some(text) = schema.pointer_mut("/properties/questions/description") {
            if text.as_str() == Some(QUESTIONS_DESCRIPTION) {
                *text = json!(QUESTIONS_DESCRIPTION_FIXED);
            }
        }
        if let Some(text) = schema.pointer_mut("/properties/questions/items/properties/options/description") {
            if text.as_str() == Some(OPTIONS_DESCRIPTION) {
                *text = json!(OPTIONS_DESCRIPTION_FIXED);
            }
        }
    }
    schema
}

pub fn description(model: &str) -> String {
    let mut text = String::from(USAGE);
    if super::tool_enabled("EnterPlanMode") {
        text.push_str(PLAN_NOTE);
    }
    if !crate::model::full_prompt(model) {
        let custom = crate::config::growthbook_feature("tengu_cinder_plover")
            .and_then(|value| value.as_str().map(|text| text.trim().to_string()))
            .filter(|text| !text.is_empty());
        match custom {
            Some(custom) => {
                text.push('\n');
                text.push_str(&custom);
                text.push('\n');
            }
            None => text.push_str(RESERVE_NOTE),
        }
    }
    text.push_str(DIALOG_NOTE);
    if extended() {
        text.push_str(EXTENDED_NOTE);
    }
    match preview_format() {
        Some("markdown") => text.push_str(PREVIEW_MARKDOWN),
        Some("html") => text.push_str(PREVIEW_HTML),
        _ => {}
    }
    text
}

pub fn def(model: &str) -> ToolDef {
    ToolDef { name: NAME.into(), description: description(model), input_schema: schema(), defer_loading: false }
}

pub fn aborting(issue: &Value) -> bool {
    !matches!(issue["code"].as_str(), Some("too_small" | "too_big" | "custom"))
}

fn type_issue(expected: &str, value: Option<&Value>, path: &[Value]) -> Value {
    let received = value.map_or("undefined", super::js_type);
    json!({
        "expected": expected,
        "code": "invalid_type",
        "path": path,
        "message": format!("Invalid input: expected {expected}, received {received}"),
    })
}

fn size_issue(bound: &str, limit: u64, origin: &str, path: &[Value]) -> Value {
    if bound == "min" {
        json!({"origin": origin, "code": "too_small", "minimum": limit, "inclusive": true, "path": path,
            "message": format!("Too small: expected {origin} to have >={limit} items")})
    } else {
        json!({"origin": origin, "code": "too_big", "maximum": limit, "inclusive": true, "path": path,
            "message": format!("Too big: expected {origin} to have <={limit} items")})
    }
}

fn custom_issue(path: &[Value], message: String) -> Value {
    json!({"code": "custom", "path": path, "message": message})
}

fn at(path: &[Value], part: impl Into<Value>) -> Vec<Value> {
    let mut next = path.to_vec();
    next.push(part.into());
    next
}

fn check_field(map: &serde_json::Map<String, Value>, key: &str, kind: &str, required: bool, path: &[Value], issues: &mut Vec<Value>) {
    let value = map.get(key);
    let ok = match (kind, value) {
        (_, None) => !required,
        ("string", Some(v)) => v.is_string(),
        ("boolean", Some(v)) => v.is_boolean(),
        ("number", Some(v)) => v.is_number(),
        _ => true,
    };
    if !ok {
        issues.push(type_issue(kind, value, &at(path, key)));
    }
}

pub fn question_issues(raw: &Value) -> Vec<Value> {
    let extended = extended();
    let optional_descriptions = extended || optional_descriptions();
    let path = vec![json!("questions")];
    let mut issues = Vec::new();
    let Some(list) = raw.as_array() else {
        issues.push(type_issue("array", Some(raw), &path));
        return issues;
    };
    for (index, item) in list.iter().enumerate() {
        let item_path = at(&path, index);
        let Some(map) = item.as_object() else {
            issues.push(type_issue("object", Some(item), &item_path));
            continue;
        };
        let mut own = Vec::new();
        check_field(map, "question", "string", true, &item_path, &mut own);
        check_field(map, "header", "string", true, &item_path, &mut own);
        if extended {
            match map.get("kind") {
                None => {}
                Some(Value::String(kind)) if matches!(kind.as_str(), "choice" | "text" | "number") => {}
                Some(_) => own.push(json!({
                    "code": "invalid_value",
                    "values": ["choice", "text", "number"],
                    "path": at(&item_path, "kind"),
                    "message": "Invalid option: expected one of \"choice\"|\"text\"|\"number\"",
                })),
            }
            check_field(map, "description", "string", false, &item_path, &mut own);
        }
        // `options`: a list of 2-4 (extended: at most 4, default none).
        let options_path = at(&item_path, "options");
        let mut option_issues = Vec::new();
        match map.get("options") {
            None if extended => {}
            Some(Value::Array(options)) => {
                for (position, option) in options.iter().enumerate() {
                    let option_path = at(&options_path, position);
                    let Some(entry) = option.as_object() else {
                        option_issues.push(type_issue("object", Some(option), &option_path));
                        continue;
                    };
                    check_field(entry, "label", "string", true, &option_path, &mut option_issues);
                    check_field(entry, "description", "string", !optional_descriptions, &option_path, &mut option_issues);
                    check_field(entry, "preview", "string", false, &option_path, &mut option_issues);
                }
                if !option_issues.iter().any(aborting) {
                    if !extended && options.len() < 2 {
                        option_issues.push(size_issue("min", 2, "array", &options_path));
                    }
                    if options.len() > 4 {
                        option_issues.push(size_issue("max", 4, "array", &options_path));
                    }
                }
            }
            other => option_issues.push(type_issue("array", other, &options_path)),
        }
        own.extend(option_issues);
        check_field(map, "multiSelect", "boolean", false, &item_path, &mut own);
        if extended {
            for key in ["placeholder", "unit"] {
                check_field(map, key, "string", false, &item_path, &mut own);
            }
            for key in ["min", "max", "step", "defaultValue"] {
                check_field(map, key, "number", false, &item_path, &mut own);
            }
            if let Some(step) = map.get("step").and_then(Value::as_f64) {
                if step <= 0.0 {
                    own.push(json!({"origin": "number", "code": "too_small", "minimum": 0, "inclusive": false,
                        "path": at(&item_path, "step"), "message": "Too small: expected number to be >0"}));
                }
            }
            if !own.iter().any(aborting) {
                own.extend(refine_question(map, &item_path));
            }
        }
        issues.extend(own);
    }
    if !issues.iter().any(aborting) {
        if list.is_empty() {
            issues.push(size_issue("min", 1, "array", &path));
        }
        if list.len() > 4 {
            issues.push(size_issue("max", 4, "array", &path));
        }
    }
    issues
}

fn refine_question(map: &serde_json::Map<String, Value>, path: &[Value]) -> Vec<Value> {
    let mut issues = Vec::new();
    let kind = map.get("kind").and_then(Value::as_str).unwrap_or("choice");
    for (key, owner) in [("placeholder", "text"), ("min", "number"), ("max", "number"), ("step", "number"), ("defaultValue", "number"), ("unit", "number")] {
        if kind != owner && map.contains_key(key) {
            issues.push(custom_issue(&at(path, key), format!("{key} applies only to \"{owner}\" questions.")));
        }
    }
    let options = map.get("options").and_then(Value::as_array).map_or(0, Vec::len);
    if kind == "choice" {
        if options < 2 {
            issues.push(custom_issue(
                &at(path, "options"),
                "A choice question needs 2-4 options; use kind \"text\" for an open-ended question.".into(),
            ));
        }
        return issues;
    }
    if options > 0 {
        issues.push(custom_issue(
            &at(path, "options"),
            format!("A \"{kind}\" question takes no options; remove them or omit kind to ask a choice question."),
        ));
    }
    if map.get("multiSelect").and_then(Value::as_bool) == Some(true) {
        issues.push(custom_issue(
            &at(path, "multiSelect"),
            format!("multiSelect applies only to choice questions, not \"{kind}\"."),
        ));
    }
    if kind != "number" {
        return issues;
    }
    let bounds = match (map.get("min").and_then(Value::as_f64), map.get("max").and_then(Value::as_f64)) {
        (Some(min), Some(max)) if min < max => Some((min, max)),
        _ => None,
    };
    let Some((min, max)) = bounds else {
        issues.push(custom_issue(&at(path, "min"), "A number question needs numeric min and max with min < max.".into()));
        return issues;
    };
    if let Some(default) = map.get("defaultValue").and_then(Value::as_f64) {
        if default < min || default > max {
            issues.push(custom_issue(&at(path, "defaultValue"), "defaultValue must lie within min..max.".into()));
        }
    }
    issues
}

pub fn uniqueness_issue(input: &Value) -> Option<Value> {
    let questions = input.get("questions")?.as_array()?;
    let mut texts = std::collections::HashSet::new();
    for question in questions {
        let text = question.get("question")?.as_str()?;
        if !texts.insert(text) {
            return Some(custom_issue(&[], UNIQUE_MESSAGE.into()));
        }
        let mut labels = std::collections::HashSet::new();
        for option in question.get("options").and_then(Value::as_array).into_iter().flatten() {
            if !labels.insert(option.get("label")?.as_str()?) {
                return Some(custom_issue(&[], UNIQUE_MESSAGE.into()));
            }
        }
    }
    None
}

const UNIQUE_MESSAGE: &str = "Question texts must be unique, option labels must be unique within each question";

pub fn steer(input: &Value) -> Option<&'static str> {
    let questions = input.as_object()?.get("questions")?.as_array()?;
    let extended = extended();
    let flagged = questions.iter().take(256).any(|question| {
        let Some(map) = question.as_object() else { return false };
        if extended && matches!(map.get("kind").and_then(Value::as_str), Some("text" | "number")) {
            return false;
        }
        map.get("options").and_then(Value::as_array).is_some_and(|options| options.len() < 2)
    });
    if !flagged {
        return None;
    }
    Some(if extended {
        "This call included a choice question with fewer than 2 options, so it was rejected and the person never saw it. If that question is open-ended, re-ask it with \"kind\": \"text\" and no options; if there is really only one path, state it as the approach you are taking and continue with the task. Do not invent a filler second option."
    } else {
        "This call included a question with fewer than 2 options, so it was rejected and the person never saw it. A question with a single option has no decision in it. Do not retry this call and do not invent a filler second option. Instead, state the one path you were going to offer as the approach you are taking, then continue with the task. If this call also contained questions with 2 to 4 options (each with distinct labels), you may re-ask those questions alone in a new call. Ask a question only when the person has at least two genuinely distinct choices."
    })
}

pub fn validate_parsed(input: &Value) -> Option<String> {
    let questions = input.get("questions")?.as_array()?;
    let reserved = questions.iter().any(|question| {
        question.get("options").and_then(Value::as_array).into_iter().flatten().any(|option| {
            option.get("label").and_then(Value::as_str).is_some_and(|label| {
                label.split_whitespace().collect::<Vec<_>>().join(" ") == SKIPPED_LABEL
            })
        })
    });
    if reserved {
        return Some(format!(
            "InputValidationError: The label \"{SKIPPED_LABEL}\" is reserved for a skipped question. Reword that option and ask again."
        ));
    }
    if terminal_questions() {
        let preview = questions.iter().filter_map(|q| q.get("options")?.as_array()).flatten()
            .any(|option| option.get("preview").is_some());
        return preview.then(|| "InputValidationError: Only an option's label and description are shown here, not previews. Write what the user needs to compare in your reply or in the descriptions, then ask again with those two fields alone.".to_string());
    }
    if preview_format() != Some("html") {
        return None;
    }
    for question in questions {
        for option in question.get("options").and_then(Value::as_array).into_iter().flatten() {
            if let Some(problem) = option.get("preview").and_then(Value::as_str).and_then(html_preview_problem) {
                let label = option.get("label").and_then(Value::as_str).unwrap_or("");
                let text = question.get("question").and_then(Value::as_str).unwrap_or("");
                return Some(format!("Option \"{label}\" in question \"{text}\":\n{problem}"));
            }
        }
    }
    None
}

fn html_preview_problem(preview: &str) -> Option<&'static str> {
    let lower = preview.to_ascii_lowercase();
    let opens = |names: &[&str]| {
        let mut rest = lower.as_str();
        while let Some(at) = rest.find('<') {
            let tail = rest[at + 1..].trim_start();
            for name in names {
                if let Some(after) = tail.strip_prefix(name) {
                    if !after.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                        return true;
                    }
                }
            }
            rest = &rest[at + 1..];
        }
        false
    };
    if opens(&["html", "body", "!doctype"]) {
        return Some("preview must be an HTML fragment, not a full document (no <html>, <body>, or <!DOCTYPE>)");
    }
    if opens(&["script", "style"]) {
        return Some("preview must not contain <script> or <style> tags. Use inline styles via the style attribute if needed.");
    }
    let has_tag = lower.as_bytes().windows(2).enumerate().any(|(at, pair)| {
        pair[0] == b'<' && pair[1].is_ascii_lowercase() && lower[at + 1..].contains('>')
    });
    (!has_tag).then_some("preview must contain HTML (previewFormat is set to \"html\"). Wrap content in a tag like <div> or <pre>.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_previews_need_a_fragment() {
        assert!(html_preview_problem("<div>ok</div>").is_none());
        assert!(html_preview_problem("<HTML><body>x</body></HTML>").unwrap().contains("fragment"));
        assert!(html_preview_problem("<div><script>x</script></div>").unwrap().contains("<script>"));
        assert!(html_preview_problem("plain").unwrap().contains("must contain HTML"));
    }

    #[test]
    fn a_one_option_question_gets_the_steer() {
        let input = json!({"questions": [{"question": "Q?", "options": [{"label": "a"}]}]});
        assert!(steer(&input).is_some_and(|text| text.contains("single option")));
        let two = json!({"questions": [{"question": "Q?", "options": [{"label": "a"}, {"label": "b"}]}]});
        assert!(steer(&two).is_none());
    }

    #[test]
    fn reserved_label_is_refused_after_whitespace_folding() {
        let input = json!({"questions": [{"options": [{"label": " [No   preference] "}, {"label": "b"}]}]});
        assert!(validate_parsed(&input).is_some_and(|text| text.contains("reserved")));
    }
}
