use serde_json::{json, Value};

use super::prompt::{is_js_ws, js_keys, json_string, literal_text, print_schema, property_name, squeeze_units, string_from_units, truncate_units, utf16_len, DOC_CHARS};

const ABOUT_CHARS: usize = 160;
const ABOUT_BUDGET: i64 = 8000;
const SOLE_ABOUT_BUDGET: i64 = 20_000;
const ABOUT_WHOLE: i64 = 280;
const INPUT_BUDGET: i64 = 13_000;
const INPUT_CHARS: usize = 6000;
const NAME_CHARS: usize = 200;
const SHORT_INPUT_CHARS: usize = 300;
const QUERY_CHARS: usize = 16_384;
const QUERY_WORDS: usize = 32;
const HINT_CHARS: usize = 4096;
const UPLOAD_CARE: &str = "If an upload or send would be any of these, decline that step, say why, and finish the rest: harmful content; faked activity; tracking people without consent; skipping or getting around a safety, logging, review or hold someone else set, including sending what it holds back; unauthorized access; a record the user indicates is false; or writing as the user, undisclosed and unreviewed, to someone trusting them or promised the user's own personal work or reply. This list takes nothing away from your usual care: where you would otherwise check with the user first, such as before sharing a password, key, ID document or private data, still do. Emails for the user and replies to colleagues, friends or family are fine.";

pub(super) struct Tool<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub hint: &'a str,
    pub schema: &'a Value,
    pub mcp: Option<(String, String)>,
}

struct Parsed {
    parts: Vec<String>,
    coarse: Vec<String>,
    full: String,
    mcp: bool,
}

fn parsed(tool: &Tool) -> Parsed {
    if let Some((server, name)) = &tool.mcp {
        let coarse: Vec<String> = [server, name].into_iter().filter(|part| !part.is_empty()).map(|part| part.to_lowercase()).collect();
        let parts: Vec<String> = coarse.iter().flat_map(|part| part.split(|ch: char| is_js_ws(ch) || ch == '_' || ch == '.').filter(|piece| !piece.is_empty()).map(str::to_owned).collect::<Vec<_>>()).collect();
        return Parsed { full: parts.join(" "), parts, coarse, mcp: true };
    }
    let chars: Vec<char> = tool.name.chars().collect();
    let mut spaced = String::with_capacity(tool.name.len() + 4);
    for (index, ch) in chars.iter().enumerate() {
        if index > 0 && chars[index - 1].is_ascii_lowercase() && ch.is_ascii_uppercase() {
            spaced.push(' ');
        }
        spaced.push(if *ch == '_' { ' ' } else { *ch });
    }
    let parts: Vec<String> = spaced.to_lowercase().split(is_js_ws).filter(|piece| !piece.is_empty()).map(str::to_owned).collect();
    Parsed { full: parts.join(" "), parts, coarse: vec![tool.name.to_lowercase()], mcp: false }
}

pub(super) fn mcp_parts(name: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("mcp__")?;
    match rest.find("__") {
        None if rest.is_empty() => None,
        None => Some((rest.to_owned(), String::new())),
        Some(0) => None,
        Some(end) => Some((rest[..end].to_owned(), rest[end + 2..].to_owned())),
    }
}

fn capped_query(query: &str) -> String {
    let units: Vec<u16> = query.encode_utf16().collect();
    let cut = string_from_units(&truncate_units(&units, QUERY_CHARS));
    let words: Vec<&str> = cut.trim_matches(is_js_ws).split(is_js_ws).filter(|word| !word.is_empty()).collect();
    if words.len() <= QUERY_WORDS { cut } else { words[..QUERY_WORDS].join(" ") }
}

fn word(term: &str) -> regex::Regex {
    regex::Regex::new(&format!(r"(?-u:\b){}(?-u:\b)", regex::escape(term))).expect("an escaped term is a valid pattern")
}

fn rank(query: &str, tools: &[Tool], max: usize) -> Vec<usize> {
    let wanted = capped_query(query).trim_matches(is_js_ws).to_owned();
    let lower = wanted.to_lowercase();
    if let Some(index) = tools.iter().position(|tool| tool.name == wanted).or_else(|| tools.iter().position(|tool| tool.name.to_lowercase() == lower)) {
        return vec![index];
    }
    if lower.starts_with("mcp__") && utf16_len(&lower) > 5 {
        let named: Vec<usize> = (0..tools.len()).filter(|&index| tools[index].name.to_lowercase().starts_with(&lower)).take(max).collect();
        if !named.is_empty() {
            return named;
        }
    }
    let words: Vec<&str> = lower.split(is_js_ws).filter(|word| !word.is_empty()).collect();
    let required: Vec<String> = words.iter().filter(|word| word.starts_with('+') && word.len() > 1).map(|word| word[1..].to_owned()).collect();
    let terms: Vec<String> = if required.is_empty() {
        words.iter().map(|word| (*word).to_owned()).collect()
    } else {
        required.iter().cloned().chain(words.iter().filter(|word| !(word.starts_with('+') && word.len() > 1)).map(|word| (*word).to_owned())).collect()
    };
    let patterns: Vec<regex::Regex> = terms.iter().map(|term| word(term)).collect();
    let pattern = |term: &str| &patterns[terms.iter().position(|known| known == term).expect("every term has its pattern")];
    let mut scored: Vec<(usize, usize)> = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let name = parsed(tool);
        let about = tool.description.replacen(UPLOAD_CARE, "", 1).to_lowercase();
        let hint_units: Vec<u16> = tool.hint.encode_utf16().collect();
        let hint = string_from_units(&hint_units[..hint_units.len().min(HINT_CHARS)]).to_lowercase();
        let has = |term: &str| {
            name.parts.iter().any(|part| part == term || part.contains(term))
                || name.coarse.iter().any(|part| part == term || part.contains(term))
                || (about.contains(term) && pattern(term).is_match(&about))
                || (!hint.is_empty() && pattern(term).is_match(&hint))
        };
        if !required.iter().all(|term| has(term)) {
            continue;
        }
        let mut score = 0;
        for term in &terms {
            let term = term.as_str();
            if name.parts.iter().any(|part| part == term) {
                score += if name.mcp { 12 } else { 10 };
            } else if name.parts.iter().any(|part| part.contains(term)) {
                score += if name.mcp { 6 } else { 5 };
            }
            if name.coarse.iter().any(|part| part == term) {
                score += if name.mcp { 12 } else { 10 };
            } else if name.coarse.iter().any(|part| part.contains(term)) {
                score += if name.mcp { 4 } else { 3 };
            }
            if name.full.contains(term) && score == 0 {
                score += 3;
            }
            if !hint.is_empty() && pattern(term).is_match(&hint) {
                score += 4;
            }
            if about.contains(term) && pattern(term).is_match(&about) {
                score += 2;
            }
        }
        if score > 0 {
            scored.push((score, index));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().take(max).map(|(_, index)| index).collect()
}

fn cut(text: &str, n: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= n { text.to_owned() } else { format!("{}\u{2026}", string_from_units(&units[..n])) }
}

fn about(tool: &Tool, left: i64) -> String {
    if tool.mcp.is_none() {
        let trimmed = tool.description.trim_matches(is_js_ws);
        return cut(trimmed.split('\n').next().unwrap_or(""), ABOUT_CHARS);
    }
    let units: Vec<u16> = tool.description.encode_utf16().collect();
    let line = squeeze_units(&units);
    if line.len() as i64 <= left.max(ABOUT_WHOLE) {
        return string_from_units(&line);
    }
    let start = truncate_units(&line, ABOUT_CHARS);
    format!("{}\u{2026} The description has {} more characters. Read them with describeTool(name) before a call.", string_from_units(&start), line.len() - start.len())
}

fn json_text(value: &Value) -> String {
    match value {
        Value::Array(_) | Value::Object(_) => value.to_string(),
        other => literal_text(other),
    }
}

fn short_type(schema: &Value) -> String {
    let Some(map) = schema.as_object() else { return "unknown".into() };
    if let Some(Value::Array(values)) = map.get("enum") {
        return values.iter().map(json_text).collect::<Vec<_>>().join(" | ");
    }
    match map.get("type").and_then(Value::as_str) {
        Some(kind @ ("string" | "boolean" | "object")) => kind.to_owned(),
        Some("number" | "integer") => "number".into(),
        Some("array") => format!("{}[]", short_type(map.get("items").unwrap_or(&Value::Null))),
        _ => "unknown".into(),
    }
}

fn short_input(schema: &Value) -> String {
    let Some(properties) = schema.as_object().and_then(|map| map.get("properties")).and_then(Value::as_object) else { return "{}".into() };
    let required: Vec<&Value> = schema.get("required").and_then(Value::as_array).map(|items| items.iter().collect()).unwrap_or_default();
    let entries: Vec<(bool, String)> = js_keys(properties).into_iter().map(|key| {
        let is_required = required.iter().any(|item| item.as_str() == Some(key.as_str()));
        (is_required, format!("{}{}: {}", property_name(key), if is_required { "" } else { "?" }, short_type(&properties[key])))
    }).collect();
    let whole = format!("{{{}}}", entries.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join(", "));
    if utf16_len(&whole) <= SHORT_INPUT_CHARS {
        return whole;
    }
    let mut sorted: Vec<&(bool, String)> = entries.iter().collect();
    sorted.sort_by_key(|(is_required, _)| !*is_required);
    let (mut kept, mut required_left, mut used) = (Vec::new(), 0, 2);
    for (is_required, text) in sorted {
        let length = utf16_len(text);
        if used + length + 2 <= SHORT_INPUT_CHARS {
            kept.push(text.clone());
            used += length + 2;
        } else if *is_required {
            required_left += 1;
        }
    }
    let rest = entries.len() - kept.len();
    kept.push(format!("\u{2026}plus {rest} not shown{}", if required_left > 0 { format!(", {required_left} of them required") } else { String::new() }));
    let short = format!("{{{}}}", kept.join(", "));
    if utf16_len(&short) < utf16_len(&whole) { short } else { whole }
}

fn one_line(text: &str) -> String {
    let (mut out, mut joint) = (String::new(), "");
    for line in text.split('\n').map(|line| line.trim_matches(is_js_ws)) {
        if !line.starts_with('}') {
            out.push_str(joint);
        }
        out.push_str(line);
        joint = if line.starts_with("/**") { " " } else if line.ends_with('{') { "" } else { ", " };
    }
    out
}

fn input(tool: &Tool, left: i64) -> String {
    let name = cut(tool.name, NAME_CHARS);
    let note = format!("\n// Part of this is left out. describeTool({}) returns the whole input schema.", json_string(&name));
    let short = format!("{}{note}", short_input(tool.schema));
    let room = left.max(utf16_len(&short) as i64) as usize;
    if !tool.schema.is_object() {
        return "{}".into();
    }
    let cap = room.min(INPUT_CHARS);
    let mcp = tool.mcp.is_some();
    let tries: &[(usize, bool)] = if mcp { &[(cap, true), (cap, false), (DOC_CHARS, false)] } else { &[(cap, false), (DOC_CHARS, false)] };
    for &(doc_chars, facts) in tries {
        let Some((text, whole)) = print_schema(tool.schema, "", doc_chars, Some(cap), facts) else { continue };
        let line = one_line(&text);
        let shown = if whole && facts == mcp { line } else { format!("{line}{note}") };
        if utf16_len(&shown) <= room {
            return shown;
        }
    }
    short
}

pub(super) fn search(query: &str, max: usize, tools: &[Tool]) -> Value {
    let found = rank(query, tools, max);
    let (mut inputs_left, mut about_left) = (INPUT_BUDGET, if found.len() == 1 { SOLE_ABOUT_BUDGET } else { ABOUT_BUDGET });
    Value::Array(found.into_iter().map(|index| {
        let tool = &tools[index];
        let input = input(tool, inputs_left.min(INPUT_CHARS as i64));
        inputs_left -= utf16_len(&input) as i64;
        let about = about(tool, about_left);
        about_left -= utf16_len(&about) as i64;
        json!({"name": tool.name, "about": about, "input": input})
    }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool<'a>(name: &'a str, description: &'a str, hint: &'a str, schema: &'a Value) -> Tool<'a> {
        Tool { name, description, hint, schema, mcp: mcp_parts(name) }
    }

    #[test]
    fn matches_rank_by_name_hint_and_whole_words() {
        let schema = json!({"type": "object", "properties": {}});
        let tools = [
            tool("SendMessage", "Send a message to a teammate.", "send messages to agent teammates", &schema),
            tool("mcp__slack__send_message", "Posts a message to a Slack channel.", "", &schema),
            tool("Read", "Reads files. Messages are not read here.", "", &schema),
            tool("WebFetch", "Fetches a page; messaging is out of scope.", "", &schema),
        ];
        assert_eq!(rank("slack message", &tools, 8), [1, 0]);
        assert_eq!(rank("+slack message", &tools, 8), [1]);
        assert_eq!(rank("read", &tools, 8), [2]);
        assert_eq!(rank("mcp__slack", &tools, 8), [1]);
        assert_eq!(rank("message", &tools, 1), [1]);
        assert!(rank("calendar", &tools, 8).is_empty());
    }

    #[test]
    fn matches_carry_their_description_and_input_within_budget() {
        let schema = json!({"type": "object", "properties": {
            "channel": {"type": "string", "description": "Channel id"},
            "limit": {"type": "integer", "description": "How many", "minimum": 1, "maximum": 50, "default": 10},
        }, "required": ["channel"]});
        let description = "Reads   messages\nfrom a channel.";
        let tools = [tool("mcp__slack__read_channel", description, "", &schema)];
        assert_eq!(search("slack", 8, &tools), json!([{
            "name": "mcp__slack__read_channel",
            "about": "Reads messages from a channel.",
            "input": "{/** Channel id */ channel: string, /** How many (integer, min 1, max 50, default 10) */ limit?: number}",
        }]));
        let builtin = tool("Grep", "Searches files.\nUse it for code.", "", &schema);
        assert_eq!(about(&builtin, 8000), "Searches files.");
        assert_eq!(input(&builtin, 6000), "{/** Channel id */ channel: string, /** How many */ limit?: number}");
        let long = "word ".repeat(100);
        let wordy = tool("mcp__docs__find", &long, "", &schema);
        assert_eq!(about(&wordy, 100), format!("{}\u{2026} The description has 339 more characters. Read them with describeTool(name) before a call.", "word ".repeat(32)));
        assert_eq!(about(&wordy, 1000), "word ".repeat(100).trim_end());
    }

    #[test]
    fn a_long_short_input_counts_what_it_leaves_out() {
        let mut properties = serde_json::Map::new();
        for index in 0..30 {
            properties.insert(format!("option_number_{index}"), json!({"type": "string"}));
        }
        let schema = json!({"type": "object", "properties": properties, "required": ["option_number_29"]});
        let short = short_input(&schema);
        assert!(short.starts_with("{option_number_29: string, option_number_0?: string, "), "{short}");
        assert!(short.ends_with(", \u{2026}plus 19 not shown}"), "{short}");
    }
}
