use serde_json::{Map, Value};

pub(super) fn extract(tool: &str, result: &Value) -> Option<String> {
    let object = result.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    match tool {
        "Write" => {
            let kind = text("type")?;
            let content = text("content")?;
            let patch = patch_lines(object)?;
            Some(if kind == "create" { content.to_string() } else { patch })
        }
        "Edit" => patch_lines(object),
        "Bash" => {
            let stdout = text("stdout")?;
            let stderr = text("stderr")?;
            Some(if stderr.is_empty() { stdout.to_string() } else { format!("{stdout} {stderr}") })
        }
        "Grep" => {
            let files = strings(object, "filenames")?;
            match text("content") {
                Some(content) if text("mode") == Some("content") && !content.is_empty() => Some(content.to_string()),
                _ => Some(files.join(" ")),
            }
        }
        "Glob" => Some(strings(object, "filenames")?.join(" ")),
        "Read" | "WebSearch" => Some(String::new()),
        "ReadNotifications" => {
            let notes = object.get("notifications")?.as_array()?;
            let contents: Option<Vec<&str>> = notes.iter().map(|note| note.get("content").and_then(Value::as_str)).collect();
            Some(contents?.join(" "))
        }
        "SendMessage" => Some(send_message_text(object).unwrap_or_default()),
        _ => None,
    }
}

fn patch_lines(object: &Map<String, Value>) -> Option<String> {
    let hunks = object.get("structuredPatch")?.as_array()?;
    let mut lines = Vec::new();
    for hunk in hunks {
        for line in hunk.get("lines")?.as_array()? {
            let line = line.as_str()?;
            lines.push(line.chars().skip(1).collect::<String>());
        }
    }
    Some(lines.join("\n"))
}

fn strings<'a>(object: &'a Map<String, Value>, key: &str) -> Option<Vec<&'a str>> {
    object.get(key)?.as_array()?.iter().map(Value::as_str).collect()
}

fn send_message_text(object: &Map<String, Value>) -> Option<String> {
    if object.get("routing").is_some_and(|value| !value.is_null()) {
        return None;
    }
    let set = |key: &str| object.get(key).is_some_and(|value| !value.is_null());
    if set("request_id") && set("target") {
        return None;
    }
    if let Some(display) = object.get("display").and_then(Value::as_str) {
        return Some(display.to_string());
    }
    if let Some(handback) = object.get("inlineHandback").filter(|value| value.is_object()) {
        return Some(handback_text(handback));
    }
    object.get("message").and_then(Value::as_str).map(str::to_string)
}

fn handback_text(handback: &Value) -> String {
    let name = handback.get("displayName").and_then(Value::as_str).unwrap_or_default();
    let texts: Vec<&str> = handback
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    let report = texts.join("\n");
    let report = if report.is_empty() { "(no text output)".to_string() } else { report };
    if handback.get("stored").and_then(Value::as_bool) == Some(true) {
        format!(
            "Agent {name} was not resumed, and your message was not delivered. A further message to it will try to resume the agent. Its final report, read from its saved transcript:\n\n{report}"
        )
    } else {
        format!("Resumed agent {name}. Result:\n\n{report}")
    }
}

#[cfg(test)]
mod tests {
    use super::super::{transcript_view, App, UiItem};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::{json, Value};
    use std::time::Instant;

    fn call(name: &str, input: Value, result: Value) -> UiItem {
        UiItem::Tool {
            id: format!("{name}-1"),
            name: name.into(),
            input,
            result: Some("drawn".into()),
            result_json: Some(result),
            is_error: false,
            rejected: false,
            summary: None,
            subagent: String::new(),
            done: true,
            expanded: true,
            blink_at: Instant::now(),
            running_at: None,
            post_hooks: 0,
            ran: None,
            denial: None,
        }
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn edits_and_new_files_are_searched_by_their_text_and_reads_are_not() {
        let patch = json!({"structuredPatch": [{"oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a Zebra", "+the zebra", " kept"]}]});
        assert_eq!(super::extract("Edit", &patch).as_deref(), Some("a Zebra\nthe zebra\nkept"));
        let created = json!({"type": "create", "content": "new zebra", "structuredPatch": []});
        assert_eq!(super::extract("Write", &created).as_deref(), Some("new zebra"));
        let updated = json!({"type": "update", "content": "zebra\nb\nc\nd\ne\nf\ng\nh", "structuredPatch": [{"lines": ["-g", "+h"]}]});
        assert_eq!(super::extract("Write", &updated).as_deref(), Some("g\nh"));
        assert_eq!(super::extract("Read", &json!({"type": "text", "file": {"content": "zebra"}})).as_deref(), Some(""));
        assert_eq!(super::extract("Bash", &json!({"stdout": "out", "stderr": "err"})).as_deref(), Some("out err"));
        assert_eq!(super::extract("Grep", &json!({"mode": "content", "content": "1:zebra", "filenames": []})).as_deref(), Some("1:zebra"));
        assert_eq!(super::extract("Grep", &json!({"mode": "files_with_matches", "filenames": ["a.rs", "b.rs"]})).as_deref(), Some("a.rs b.rs"));
        assert_eq!(super::extract("SendMessage", &json!({"success": true, "message": "sent", "routing": {"sender": "x"}})).as_deref(), Some(""));
        assert_eq!(super::extract("SendMessage", &json!({"success": true, "message": "sent"})).as_deref(), Some("sent"));
        assert_eq!(super::extract("Edit", &json!({"content": "zebra"})), None);
        assert_eq!(super::extract("mcp__x__y", &json!({"content": "zebra"})), None);
    }

    #[tokio::test]
    async fn transcript_search_counts_the_text_of_an_edit_and_a_written_file() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("edit-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.fullscreen = true;
        app.expand = true;
        app.items.push(call(
            "Edit",
            json!({"file_path": "/w/a.txt", "old_string": "a Zebra", "new_string": "the zebra"}),
            json!({"filePath": "/w/a.txt", "oldString": "a Zebra", "newString": "the zebra", "structuredPatch": [{"oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a Zebra", "+the zebra"]}]}),
        ));
        app.items.push(call(
            "Write",
            json!({"file_path": "/w/b.txt", "content": "new zebra"}),
            json!({"type": "create", "filePath": "/w/b.txt", "content": "new zebra", "structuredPatch": []}),
        ));
        app.items.push(call("Read", json!({"file_path": "/w/c.txt"}), json!({"type": "text", "file": {"filePath": "/w/c.txt", "content": "zebra"}})));
        transcript_view::key(&mut app, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)).await;
        assert!(transcript_view::paste(&mut app, "zebra"));
        screen(&mut app);
        let frame = screen(&mut app);
        let bar = frame.lines().last().unwrap_or_default().to_string();
        assert!(bar.contains("2 of 3"), "{frame}");
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }
}
