use std::time::{Duration, Instant};

use serde_json::{Map, Value};

const MAX_ROWS: usize = 15;
const DESCRIPTION_WIDTH: usize = 60;
const BASE_HOLD: Duration = Duration::from_millis(5_000);
const MAX_HOLD: Duration = Duration::from_millis(300_000);

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub display_text: String,
    pub description: String,
    pub replacement: String,
    pub partial: bool,
}

pub fn truncate_description(text: &str) -> String {
    if bun_width::width(text) <= DESCRIPTION_WIDTH {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let width = bun_width::width(grapheme);
        if used + width > DESCRIPTION_WIDTH - 1 {
            break;
        }
        out.push_str(grapheme);
        used += width;
    }
    out.push('\u{2026}');
    out
}

pub fn display_prefix(uri_template: &str) -> &str {
    uri_template.find('{').map_or(uri_template, |at| &uri_template[..at])
}

pub fn at_replacement(text: &str, partial: bool) -> String {
    if text.contains(' ') {
        if partial { format!("@\"{text}") } else { format!("@\"{text}\"") }
    } else {
        format!("@{text}")
    }
}

#[derive(Debug, PartialEq)]
enum Part {
    Literal(String),
    Variable(String),
}

fn parse(template: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let (mut index, mut literal_start) = (0, 0);
    while index < template.len() {
        if template.as_bytes()[index] != b'{' {
            index += 1;
            continue;
        }
        if index > literal_start {
            parts.push(Part::Literal(template[literal_start..index].to_string()));
        }
        let Some(close) = template[index..].find('}').map(|at| index + at) else {
            parts.push(Part::Literal(template[index..].to_string()));
            return parts;
        };
        let mut name = &template[index + 1..close];
        if name.starts_with(['+', '#', '.', '/', ';', '?', '&']) {
            name = &name[1..];
        }
        let name = match name.strip_suffix('*') {
            Some(stripped) => stripped,
            None => match name.rfind(':') {
                Some(at) if at + 1 < name.len() && name[at + 1..].bytes().all(|byte| byte.is_ascii_digit()) => &name[..at],
                _ => name,
            },
        };
        let name = name.split(',').next().unwrap_or("");
        parts.push(Part::Variable(name.to_string()));
        index = close + 1;
        literal_start = index;
    }
    if literal_start < template.len() {
        parts.push(Part::Literal(template[literal_start..].to_string()));
    }
    parts
}

struct Match {
    template: Value,
    uri_template: String,
    argument: String,
    value: String,
    resolved: Map<String, Value>,
    value_start: usize,
}

fn match_template(template: &Value, text: &str) -> Option<Match> {
    let uri_template = template.get("uriTemplate")?.as_str()?.to_string();
    let parts = parse(&uri_template);
    let mut resolved = Map::new();
    let mut at = 0;
    for (index, part) in parts.iter().enumerate() {
        match part {
            Part::Literal(literal) => {
                if !text[at..].starts_with(literal.as_str()) {
                    return None;
                }
                at += literal.len();
            }
            Part::Variable(name) => {
                let rest = &text[at..];
                let next = match parts.get(index + 1) {
                    Some(Part::Literal(literal)) => Some(literal.as_str()),
                    _ => None,
                };
                let finish = |resolved: Map<String, Value>| Match {
                    template: template.clone(),
                    uri_template: uri_template.clone(),
                    argument: name.clone(),
                    value: rest.to_string(),
                    resolved,
                    value_start: at,
                };
                let Some(next) = next.filter(|next| !next.is_empty()) else {
                    return Some(finish(resolved));
                };
                let Some(end) = rest.find(next) else {
                    return Some(finish(resolved));
                };
                resolved.insert(name.clone(), Value::String(rest[..end].to_string()));
                at += end;
            }
        }
    }
    None
}

fn best_match(text: &str, templates: &[Value]) -> Option<Match> {
    let mut best: Option<(Match, (usize, usize, usize))> = None;
    for template in templates {
        let Some(found) = match_template(template, text) else { continue };
        let score = (found.resolved.len(), found.value_start, found.uri_template.matches('{').count());
        if best.as_ref().is_none_or(|(_, held)| score > *held) {
            best = Some((found, score));
        }
    }
    best.map(|(found, _)| found)
}

fn more_follows(found: &Match) -> bool {
    let parts = parse(&found.uri_template);
    let mut seen = 0;
    for (index, part) in parts.iter().enumerate() {
        if !matches!(part, Part::Variable(_)) {
            continue;
        }
        if seen == found.resolved.len() {
            return matches!(parts.get(index + 1), Some(Part::Literal(_))) && matches!(parts.get(index + 2), Some(Part::Variable(_)));
        }
        seen += 1;
    }
    false
}

fn completed(text: &str, found: &Match, value: &str) -> String {
    let parts = parse(&found.uri_template);
    let mut current = None;
    let mut seen = 0;
    for (index, part) in parts.iter().enumerate() {
        if matches!(part, Part::Variable(_)) {
            if seen == found.resolved.len() {
                current = Some(index);
                break;
            }
            seen += 1;
        }
    }
    let mut next = current.map_or(0, |index| index + 1);
    while matches!(parts.get(next), Some(Part::Variable(_))) {
        next += 1;
    }
    let literal = match (current, parts.get(next)) {
        (Some(_), Some(Part::Literal(literal))) => literal.as_str(),
        _ => "",
    };
    format!("{}{value}{literal}", &text[..found.value_start])
}

static HOLDS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashMap<String, (u32, Instant)>>> =
    std::sync::LazyLock::new(Default::default);

fn should_skip(server: &str) -> bool {
    HOLDS.lock().get(server).is_some_and(|(_, until)| Instant::now() < *until)
}

fn record_failure(server: &str) {
    if should_skip(server) {
        return;
    }
    let mut holds = HOLDS.lock();
    let count = holds.get(server).map_or(0, |(count, _)| *count) + 1;
    let hold = BASE_HOLD.saturating_mul(2u32.saturating_pow(count - 1)).min(MAX_HOLD);
    holds.insert(server.to_string(), (count, Instant::now() + hold));
}

fn record_success(server: &str) {
    HOLDS.lock().remove(server);
}

fn text_of<'a>(template: &'a Value, key: &str) -> &'a str {
    template.get(key).and_then(Value::as_str).unwrap_or("")
}

fn describe(template: &Value, fallback: &str) -> String {
    let description = text_of(template, "description");
    let name = text_of(template, "name");
    truncate_description(if !description.is_empty() { description } else if !name.is_empty() { name } else { fallback })
}

pub async fn complete(token: &str) -> Option<Vec<Row>> {
    let (server, path) = token.split_once(':')?;
    let templates: Vec<Value> = super::discovery_cache::server_templates(server)?
        .into_iter()
        .filter(|template| !super::resources::is_app_ui(&serde_json::json!({
            "uri": text_of(template, "uriTemplate"),
            "mimeType": template.get("mimeType").cloned().unwrap_or(Value::Null),
        })))
        .collect();
    if templates.is_empty() {
        return None;
    }
    let Some(found) = best_match(path, &templates) else {
        if path.is_empty() {
            return None;
        }
        let rows: Vec<Row> = templates.iter()
            .filter(|template| {
                let uri = text_of(template, "uriTemplate");
                uri.starts_with(path) && uri.len() > path.len()
            })
            .take(MAX_ROWS)
            .map(|template| {
                let uri = text_of(template, "uriTemplate");
                let shown = format!("{server}:{}", display_prefix(uri));
                Row {
                    id: format!("mcp-template::{server}__{uri}"),
                    display_text: shown.clone(),
                    description: describe(template, uri),
                    replacement: at_replacement(&shown, true),
                    partial: true,
                }
            })
            .collect();
        return (!rows.is_empty()).then_some(rows);
    };
    if !super::resources::usable(server) {
        return Some(Vec::new());
    }
    let cached = super::status_of(server).as_deref() == Some("cached");
    if cached && should_skip(server) {
        return Some(Vec::new());
    }
    match super::discovery_cache::ensure_connected(server, "MCP template completion").await {
        Ok(()) => record_success(server),
        Err(_) => {
            record_failure(server);
            return Some(Vec::new());
        }
    }
    let values = super::discovery_cache::complete_template(server, &found.uri_template, &found.argument, &found.value, &found.resolved).await;
    if values.is_empty() {
        return Some(Vec::new());
    }
    let description = describe(&found.template, "");
    let partial = more_follows(&found);
    Some(values.iter().take(MAX_ROWS).map(|value| {
        let text = completed(path, &found, value);
        Row {
            id: format!("mcp-template-value::{server}__{text}"),
            display_text: text[found.value_start..].to_string(),
            description: description.clone(),
            replacement: at_replacement(&format!("{server}:{text}"), partial),
            partial,
        }
    }).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn templates_parse_into_literals_and_bare_variables() {
        assert_eq!(parse("file:///{+path}/{name*}.{ext:3}"), vec![
            Part::Literal("file:///".into()),
            Part::Variable("path".into()),
            Part::Literal("/".into()),
            Part::Variable("name".into()),
            Part::Literal(".".into()),
            Part::Variable("ext".into()),
        ]);
    }

    #[test]
    fn the_best_template_resolves_the_most_variables() {
        let templates = [json!({ "uriTemplate": "db://{table}/{id}" }), json!({ "uriTemplate": "db://{table}" })];
        let found = best_match("db://users/4", &templates).unwrap();
        assert_eq!(found.uri_template, "db://{table}/{id}");
        assert_eq!(found.argument, "id");
        assert_eq!(found.value, "4");
        assert_eq!(found.resolved.get("table"), Some(&json!("users")));
        assert_eq!(found.value_start, "db://users/".len());
    }

    #[test]
    fn a_value_completes_with_the_literal_after_it() {
        let templates = [json!({ "uriTemplate": "db://{table}/{id}" })];
        let found = best_match("db://us", &templates).unwrap();
        assert_eq!(found.argument, "table");
        assert_eq!(completed("db://us", &found, "users"), "db://users/");
        assert!(more_follows(&found));
    }

    #[test]
    fn replacements_quote_text_with_spaces() {
        assert_eq!(at_replacement("docs:a b", true), "@\"docs:a b");
        assert_eq!(at_replacement("docs:a b", false), "@\"docs:a b\"");
        assert_eq!(at_replacement("docs:ab", true), "@docs:ab");
        assert_eq!(display_prefix("db://{table}"), "db://");
    }
}
