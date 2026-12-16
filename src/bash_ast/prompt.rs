use serde_json::Value;

pub(crate) fn truncate_width(text: &str, max: usize) -> String {
    use bun_width::StringWidth;
    if text.width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut width = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let cost = bun_width::width(grapheme);
        if width + cost + 1 > max {
            break;
        }
        out.push_str(grapheme);
        width += cost;
    }
    out.push('…');
    out
}

pub fn description(input: &Value) -> Option<String> {
    input
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| input.get("command").and_then(Value::as_str).map(|command| truncate_width(command, 50)))
}
