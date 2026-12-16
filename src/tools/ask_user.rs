use serde_json::{Map, Value};

use super::ToolOutput;

const NOTES_ONLY: &str = "(notes only)";

pub fn execute(input: &Value) -> ToolOutput {
    let questions: Vec<Value> = input
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|q| match q {
            Value::Object(mut map) if !map.get("options").is_some_and(Value::is_array) => {
                map.insert("options".into(), Value::Array(Vec::new()));
                Value::Object(map)
            }
            other => other,
        })
        .collect();
    let answers = input.get("answers").cloned().unwrap_or_else(|| Value::Object(Map::new()));
    let response = input.get("response").and_then(Value::as_str).filter(|r| !r.trim().is_empty());
    let annotations = input.get("annotations").filter(|a| truthy(a));
    let afk = input.get("afkTimeoutMs").filter(|a| truthy(a));
    let follow_up = input.get("followUp") == Some(&Value::Bool(true));

    let mut payload = Map::new();
    payload.insert("questions".into(), Value::Array(questions.clone()));
    payload.insert("answers".into(), answers.clone());
    if let Some(r) = response {
        payload.insert("response".into(), Value::String(r.to_string()));
    }
    if let Some(a) = annotations {
        payload.insert("annotations".into(), a.clone());
    }
    if let Some(a) = afk {
        payload.insert("afkTimeoutMs".into(), a.clone());
    }
    if follow_up {
        payload.insert("followUp".into(), Value::Bool(true));
    }

    let content = result_text(&questions, &answers, response, annotations, afk.and_then(Value::as_f64), follow_up);
    let mut out = ToolOutput::ok(content);
    out.result = Some(Value::Object(payload));
    out
}

fn result_text(
    questions: &[Value],
    answers: &Value,
    response: Option<&str>,
    annotations: Option<&Value>,
    afk_ms: Option<f64>,
    follow_up: bool,
) -> String {
    let annotation = |q: &str| annotations.and_then(|a| a.get(q));
    let notes = |q: &str| {
        annotation(q).and_then(|a| a.get("notes")).filter(|n| truthy(n)).map(js_string)
    };
    let pairs: Vec<String> = questions
        .iter()
        .filter_map(|question| {
            let q = question.get("question").and_then(Value::as_str).unwrap_or("");
            let answer = answers.get(q).filter(|a| truthy(a) && a.as_str() != Some(NOTES_ONLY));
            let note = notes(q);
            if answer.is_none() && note.is_none() {
                return None;
            }
            let mut parts = vec![match answer {
                Some(a) => format!("\"{q}\"=\"{}\"", js_string(a)),
                None => format!("\"{q}\"=(no option selected)"),
            }];
            if let Some(preview) = annotation(q).and_then(|a| a.get("preview")).filter(|p| truthy(p)) {
                parts.push(format!("selected preview:\n{}", js_string(preview)));
            }
            if let Some(note) = note {
                parts.push(format!("notes: {note}"));
            }
            Some(parts.join(" "))
        })
        .collect();
    let d = pairs.join(", ");

    if let Some(ms) = afk_ms {
        let idle = format!(
            "No response after {}s \u{2014} the user may be away from keyboard. Proceed using your best judgment based on the context so far; you can re-ask this question later if it's still relevant.",
            (ms / 1000.0 + 0.5).floor()
        );
        return if d.is_empty() { idle } else { format!("{idle}\n\nBefore going idle the user had selected: {d}.") };
    }
    if follow_up {
        let wrote = response.map(|r| format!(" They also wrote: \"{r}\".")).unwrap_or_default();
        return if d.is_empty() {
            format!("The user asked for more questions before answering.{wrote} Call AskUserQuestion again now with further questions about this decision (do not repeat these); do not proceed with the task yet.")
        } else {
            format!("The user asked for more questions before you proceed. So far they answered: {d}.{wrote} Call AskUserQuestion again with follow-up questions that build on these answers (do not repeat these); do not start the task yet.")
        };
    }
    if let Some(r) = response {
        return if d.is_empty() {
            format!("The user responded: {r}")
        } else {
            format!("The user answered: {d}. They also wrote: \"{r}\"; a skip is not a yes. Read the answers carefully \u{2014} they may request clarification, changes, or that you not proceed \u{2014} and follow what they actually say.")
        };
    }
    if d.is_empty() {
        return "The user did not answer the questions.".to_string();
    }
    let only_labels = questions.iter().all(|question| {
        let q = question.get("question").and_then(Value::as_str).unwrap_or("");
        if notes(q).is_some() {
            return false;
        }
        let answer = answers.get(q);
        match question.get("kind").and_then(Value::as_str) {
            Some(kind @ ("text" | "number")) => {
                let Some(answer) = answer.filter(|a| a.as_str() != Some("")) else {
                    return true;
                };
                let (true, Some(text)) = (kind == "number", answer.as_str()) else {
                    return false;
                };
                let text = text.trim();
                let numeric = {
                    let digits = text.strip_prefix('-').unwrap_or(text);
                    let (int, frac) = digits.split_once('.').map_or((digits, None), |(i, f)| (i, Some(f)));
                    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
                    all_digits(int) && frac.is_none_or(all_digits)
                };
                let Ok(value) = text.parse::<f64>() else {
                    return false;
                };
                let bound = |key: &str| question.get(key).and_then(Value::as_f64);
                numeric
                    && value.is_finite()
                    && bound("min").is_none_or(|min| value >= min)
                    && bound("max").is_none_or(|max| value <= max)
            }
            _ => {
                let labels: Vec<&str> = question
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|o| o.iter().filter_map(|o| o.get("label").and_then(Value::as_str)).collect())
                    .unwrap_or_default();
                let multi = question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
                let known = |v: &str| labels.contains(&v);
                match answer {
                    Some(Value::Array(items)) => {
                        multi && !items.is_empty() && items.iter().all(|i| i.as_str().is_some_and(known))
                    }
                    Some(a) if !truthy(a) || a.as_str() == Some(NOTES_ONLY) => true,
                    None => true,
                    Some(Value::String(s)) if known(s) => true,
                    Some(Value::String(s)) if multi => split_labels(s).is_some_and(|parts| {
                        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                        !parts.is_empty() && join_labels(&refs) == *s && refs.iter().all(|p| known(p))
                    }),
                    Some(_) => false,
                }
            }
        }
    });
    if only_labels {
        format!("Your questions have been answered: {d}. You can now continue with these answers in mind.")
    } else {
        format!("The user answered: {d}. Read the answers carefully \u{2014} they may request clarification, changes, or that you not proceed \u{2014} and follow what they actually say.")
    }
}

pub(crate) fn join_labels(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| {
            if v.contains(", ") || v.contains('"') {
                Value::String((*v).to_string()).to_string()
            } else {
                (*v).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn split_labels(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = text;
    loop {
        if rest.starts_with('"') {
            let mut escaped = false;
            let mut end = None;
            for (i, c) in rest.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    end = Some(i);
                    break;
                }
            }
            let end = end?;
            match serde_json::from_str::<Value>(&rest[..=end]).ok()? {
                Value::String(s) => out.push(s),
                _ => return None,
            }
            rest = &rest[end + 1..];
        } else {
            let (item, tail) = rest.find(", ").map_or((rest, ""), |i| (&rest[..i], &rest[i..]));
            if item.contains('"') {
                return None;
            }
            out.push(item.to_string());
            rest = tail;
        }
        if rest.is_empty() {
            return Some(out);
        }
        rest = rest.strip_prefix(", ")?;
        if rest.is_empty() {
            return None;
        }
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Array(items) => items
            .iter()
            .map(|i| match i {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn color() -> Value {
        json!({"question": "Which color do you want?", "header": "Color", "options": [
            {"label": "Red", "description": "Warm color"},
            {"label": "Blue", "description": "Cool color"}], "multiSelect": false})
    }

    fn size() -> Value {
        json!({"question": "Which size do you want?", "header": "Size", "options": [
            {"label": "Small", "description": "Compact"},
            {"label": "Large", "description": "Roomy"}], "multiSelect": false})
    }

    fn toppings() -> Value {
        json!({"question": "Which toppings do you want?", "header": "Toppings", "options": [
            {"label": "Cheese", "description": "Melted mozzarella"},
            {"label": "Olives", "description": "Black olives"},
            {"label": "Basil", "description": "Fresh leaves"}], "multiSelect": true})
    }

    fn run(questions: Value, answers: Value) -> ToolOutput {
        execute(&json!({"questions": questions, "answers": answers, "annotations": {}}))
    }

    #[test]
    fn ask_labels_only() {
        let out = run(json!([color()]), json!({"Which color do you want?": "Red"}));
        assert!(!out.is_error);
        assert_eq!(
            out.content,
            "Your questions have been answered: \"Which color do you want?\"=\"Red\". You can now continue with these answers in mind."
        );
        let out = run(
            json!([color(), size()]),
            json!({"Which color do you want?": "Red", "Which size do you want?": "Small"}),
        );
        assert_eq!(
            out.content,
            "Your questions have been answered: \"Which color do you want?\"=\"Red\", \"Which size do you want?\"=\"Small\". You can now continue with these answers in mind."
        );
        let out = run(json!([toppings()]), json!({"Which toppings do you want?": "Cheese, Olives"}));
        assert_eq!(
            out.content,
            "Your questions have been answered: \"Which toppings do you want?\"=\"Cheese, Olives\". You can now continue with these answers in mind."
        );
    }

    #[test]
    fn ask_free_text() {
        let out = run(json!([color()]), json!({"Which color do you want?": "Green"}));
        assert_eq!(
            out.content,
            "The user answered: \"Which color do you want?\"=\"Green\". Read the answers carefully — they may request clarification, changes, or that you not proceed — and follow what they actually say."
        );
        let out = run(json!([toppings()]), json!({"Which toppings do you want?": "Cheese, Pepper"}));
        assert_eq!(
            out.content,
            "The user answered: \"Which toppings do you want?\"=\"Cheese, Pepper\". Read the answers carefully — they may request clarification, changes, or that you not proceed — and follow what they actually say."
        );
        let out = run(
            json!([color(), size()]),
            json!({"Which color do you want?": "Green", "Which size do you want?": "Large"}),
        );
        assert_eq!(
            out.content,
            "The user answered: \"Which color do you want?\"=\"Green\", \"Which size do you want?\"=\"Large\". Read the answers carefully — they may request clarification, changes, or that you not proceed — and follow what they actually say."
        );
    }

    #[test]
    fn remote_card_keeps_picks_and_the_typed_answer() {
        let out = execute(&json!({
            "questions": [color(), size()],
            "answers": {"Which color do you want?": "Red"},
            "response": "Use the smallest size"
        }));
        assert!(out.content.contains("\"Which color do you want?\"=\"Red\""));
        assert!(out.content.contains("Use the smallest size"));
        assert!(!out.content.contains("You can now continue"));
    }

    #[test]
    fn ask_nothing_answered() {
        let out = run(json!([toppings()]), json!({"Which toppings do you want?": ""}));
        assert_eq!(out.content, "The user did not answer the questions.");
    }

    #[test]
    fn ask_result_payload() {
        let input = json!({"questions": [color()], "answers": {"Which color do you want?": "Red"}, "annotations": {}});
        let out = execute(&input);
        let payload = out.result.unwrap();
        assert_eq!(
            serde_json::to_string(&payload).unwrap(),
            r#"{"questions":[{"question":"Which color do you want?","header":"Color","options":[{"label":"Red","description":"Warm color"},{"label":"Blue","description":"Cool color"}],"multiSelect":false}],"answers":{"Which color do you want?":"Red"},"annotations":{}}"#
        );
    }

    #[test]
    fn ask_quoted_labels_round_trip() {
        assert_eq!(join_labels(&["a, b", "c"]), "\"a, b\", c");
        assert_eq!(split_labels("\"a, b\", c"), Some(vec!["a, b".to_string(), "c".to_string()]));
        assert_eq!(split_labels("a, "), None);
    }
}
