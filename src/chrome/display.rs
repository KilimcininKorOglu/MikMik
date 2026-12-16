use serde_json::Value;

use super::permission::PREFIX;

pub fn user_facing_name(tool: &str) -> Option<String> {
    let name = tool.strip_prefix(PREFIX)?;
    Some(format!("Claude in Chrome[{}]", name.strip_suffix("_mcp").unwrap_or(name)))
}

fn js_number(value: &Value) -> String {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(float) if float.fract() == 0.0 && float.abs() < 1e21 => format!("{}", float as i64),
            Some(float) => format!("{float}"),
            None => number.to_string(),
        },
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        other => other.to_string(),
    }
}

fn js_join(items: &[Value]) -> String {
    items.iter().map(js_number).collect::<Vec<_>>().join(", ")
}

fn truncate(text: &str, width: usize) -> String {
    crate::scheduled_firing::truncate_width(text, width)
}

pub fn render_tool_use(tool: &str, input: &Value, verbose: bool) -> String {
    let name = tool.strip_prefix(PREFIX).unwrap_or(tool);
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let mut parts: Vec<String> = Vec::new();
    match name {
        "navigate" => {
            if let Some(url) = text("url") {
                match reqwest::Url::parse(url).ok().and_then(|parsed| parsed.host_str().map(str::to_string)) {
                    Some(host) => parts.push(host),
                    None if reqwest::Url::parse(url).is_ok() => parts.push(String::new()),
                    None => parts.push(truncate(url, 30)),
                }
            }
        }
        "find" => {
            if let Some(query) = text("query") {
                parts.push(format!("pattern: {}", truncate(query, 30)));
            }
        }
        "computer" => {
            if let Some(action) = text("action") {
                let summary = match action {
                    "left_click" | "right_click" | "double_click" | "middle_click" => {
                        if let Some(reference) = text("ref") {
                            format!("{action} on {reference}")
                        } else if let Some(coordinate) = input.get("coordinate").and_then(Value::as_array) {
                            format!("{action} at ({})", js_join(coordinate))
                        } else {
                            action.to_string()
                        }
                    }
                    "type" if text("text").is_some() => format!("type \"{}\"", truncate(text("text").unwrap_or(""), 15)),
                    "key" if text("text").is_some() => format!("key {}", text("text").unwrap_or("")),
                    "scroll" if text("scroll_direction").is_some() => format!("scroll {}", text("scroll_direction").unwrap_or("")),
                    "wait" if input.get("duration").is_some_and(Value::is_number) => {
                        format!("wait {}s", js_number(&input["duration"]))
                    }
                    "left_click_drag" => "drag".to_string(),
                    other => other.to_string(),
                };
                parts.push(summary);
            }
        }
        "gif_creator" => {
            if let Some(action) = text("action") {
                parts.push(action.to_string());
            }
        }
        "resize_window" => {
            if let (Some(width), Some(height)) = (input.get("width").filter(|v| v.is_number()), input.get("height").filter(|v| v.is_number())) {
                parts.push(format!("{}x{}", js_number(width), js_number(height)));
            }
        }
        "read_console_messages" => {
            if let Some(pattern) = text("pattern") {
                parts.push(format!("pattern: {}", truncate(pattern, 20)));
            }
            if input.get("onlyErrors") == Some(&Value::Bool(true)) {
                parts.push("errors only".to_string());
            }
        }
        "read_network_requests" => {
            if let Some(pattern) = text("urlPattern") {
                parts.push(format!("pattern: {}", truncate(pattern, 20)));
            }
        }
        "request_user_tab" => parts.push("press Share tab in Chrome".to_string()),
        "javascript_tool" => {
            if verbose {
                if let Some(script) = text("text") {
                    return script.to_string();
                }
            }
        }
        _ => {}
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_drop_the_mcp_suffix() {
        assert_eq!(user_facing_name("mcp__claude-in-chrome__tabs_context_mcp").as_deref(), Some("Claude in Chrome[tabs_context]"));
        assert_eq!(user_facing_name("mcp__claude-in-chrome__navigate").as_deref(), Some("Claude in Chrome[navigate]"));
        assert_eq!(user_facing_name("mcp__other__navigate"), None);
    }

    #[test]
    fn summaries_follow_the_reference() {
        let tool = |name: &str| format!("{PREFIX}{name}");
        assert_eq!(render_tool_use(&tool("navigate"), &json!({"url": "https://example.com/a"}), false), "example.com");
        assert_eq!(render_tool_use(&tool("computer"), &json!({"action": "left_click", "coordinate": [10, 2.5]}), false), "left_click at (10, 2.5)");
        assert_eq!(render_tool_use(&tool("computer"), &json!({"action": "wait", "duration": 2}), false), "wait 2s");
        assert_eq!(render_tool_use(&tool("read_console_messages"), &json!({"pattern": "x", "onlyErrors": true}), false), "pattern: x, errors only");
        assert_eq!(render_tool_use(&tool("request_user_tab"), &json!({}), false), "press Share tab in Chrome");
        assert_eq!(render_tool_use(&tool("javascript_tool"), &json!({"text": "1+1"}), true), "1+1");
        assert_eq!(render_tool_use(&tool("javascript_tool"), &json!({"text": "1+1"}), false), "");
    }
}
