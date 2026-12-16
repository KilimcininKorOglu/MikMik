use super::yaml::{self, Yaml, js_order, same, set};

pub(crate) fn stamp(content: &str, session: &str, now: &str) -> String {
    let Some(loaded) = load(content) else { return content.to_string() };
    match &loaded.fm {
        Some(fm) if !loaded.hazard && !fm.has_session() => return rewritten(fm, &loaded.body, session, now),
        _ => {}
    }
    dated(content, now).unwrap_or_else(|| content.to_string())
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    metadata: Vec<(String, Yaml)>,
}

impl Frontmatter {
    fn from(document: &Yaml) -> Frontmatter {
        let Yaml::Map(entries) = document else { return Frontmatter::default() };
        let field = |key: &str| entries.iter().find(|(held, _)| held == key).and_then(|(_, value)| value.text()).filter(|text| !text.is_empty()).map(str::to_string);
        let mut metadata: Vec<(String, Yaml)> = Vec::new();
        for (key, value) in entries {
            if !matches!(key.as_str(), "name" | "description" | "metadata") && *value != Yaml::Null {
                set(&mut metadata, key.clone(), value.clone());
            }
        }
        if let Some((_, Yaml::Map(explicit))) = entries.iter().find(|(held, _)| held == "metadata") {
            for (key, value) in explicit {
                set(&mut metadata, key.clone(), value.clone());
            }
        }
        Frontmatter { name: field("name"), description: field("description"), metadata: js_order(metadata) }
    }

    fn has_session(&self) -> bool {
        self.metadata.iter().any(|(key, value)| key == "originSessionId" && value.text().is_some_and(|text| !text.is_empty()))
    }

    fn is_empty(&self) -> bool {
        self.name.is_none() && self.description.is_none() && self.metadata.is_empty()
    }

    fn same(&self, other: &Frontmatter) -> bool {
        self.name == other.name && self.description == other.description && same(&Yaml::Map(self.metadata.clone()), &Yaml::Map(other.metadata.clone()))
    }
}

struct Loaded {
    fm: Option<Frontmatter>,
    hazard: bool,
    body: String,
}

fn load(content: &str) -> Option<Loaded> {
    let (head, body) = wv(content)?;
    let mut hazard = false;
    let closing = vne(content).map(|(group, _)| group);
    let ambiguous = closing.is_none_or(|group| group.trim() != head.trim());
    if (!head.trim().is_empty() || closing.is_some_and(|group| !group.trim().is_empty())) && ambiguous {
        hazard = true;
    }
    let lossy = lossy(head);
    if !lossy.unprovable.is_empty() {
        hazard = true;
    }
    if let Some(text) = lossy.text {
        match yaml::parse(&text) {
            Ok(document) => {
                let document = as_map(document);
                hazard |= no_keys(head, &document);
                return Some(Loaded { fm: Some(Frontmatter::from(&document)), hazard, body: body.to_string() });
            }
            Err(()) => hazard = true,
        }
    }
    Some(match read(head) {
        Ok(document) => {
            let document = as_map(document);
            hazard |= no_keys(head, &document);
            Loaded { fm: Some(Frontmatter::from(&document)), hazard, body: body.to_string() }
        }
        Err(()) => Loaded { fm: None, hazard: true, body: body.to_string() },
    })
}

fn as_map(document: Yaml) -> Yaml {
    match document {
        Yaml::Map(entries) => Yaml::Map(entries),
        _ => Yaml::Map(Vec::new()),
    }
}

fn no_keys(head: &str, document: &Yaml) -> bool {
    !head.trim().is_empty() && matches!(document, Yaml::Map(entries) if entries.is_empty())
}

fn read(head: &str) -> Result<Yaml, ()> {
    if let Ok(document) = yaml::parse(head) {
        return Ok(document);
    }
    let requoted = requote(head);
    let untabbed: Vec<String> = requoted
        .split('\n')
        .map(|line| {
            let tabs = line.len() - line.trim_start_matches('\t').len();
            format!("{}{}", " ".repeat(tabs), &line[tabs..])
        })
        .collect();
    yaml::parse(&untabbed.join("\n"))
}

fn requote(head: &str) -> String {
    head.split('\n')
        .map(|line| {
            let word = |c: char| c.is_ascii_alphabetic() || c == '_' || c == '-';
            let Some((key, value)) = simple_pair(line, word, word).filter(|(_, value)| !value.is_empty()) else { return line.to_string() };
            if (value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')) {
                return line.to_string();
            }
            if value.starts_with('[') && value.ends_with(']') && matches!(yaml::parse(value), Ok(Yaml::List(_))) {
                return line.to_string();
            }
            if value.contains(['{', '}', '[', ']', '*', '&', '#', '!', '|', '>', '%', '@', '`']) || value.contains(": ") {
                return format!("{key}: \"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""));
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn simple_pair(line: &str, first: impl Fn(char) -> bool, rest: impl Fn(char) -> bool) -> Option<(&str, &str)> {
    if !first(line.chars().next()?) {
        return None;
    }
    let colon = line.char_indices().skip(1).find(|(_, ch)| !rest(*ch)).map(|(at, _)| at)?;
    let after = line[colon..].strip_prefix(':')?;
    let value = after.trim_start_matches([' ', '\t']);
    (value.len() < after.len()).then_some((&line[..colon], value))
}

struct Lossy {
    text: Option<String>,
    unprovable: Vec<String>,
}

fn lossy(head: &str) -> Lossy {
    let mut quoted = false;
    let mut unprovable = Vec::new();
    let lines: Vec<String> = head
        .split('\n')
        .map(|raw| {
            let (line, cr) = match raw.strip_suffix('\r') {
                Some(line) => (line, true),
                None => (raw, false),
            };
            let key_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-';
            let Some((key, value)) = simple_pair(line, |c| c.is_ascii_alphanumeric() || c == '_', key_char) else {
                note_inline_hash(line, &mut unprovable);
                return raw.to_string();
            };
            let value = value.trim_end();
            if value.is_empty() {
                return raw.to_string();
            }
            if value.starts_with(['"', '\'', '|', '>']) {
                note_inline_hash(line, &mut unprovable);
                return raw.to_string();
            }
            let Ok(read) = yaml::parse(value) else { return raw.to_string() };
            match &read {
                Yaml::Text(text) if text != value => {}
                Yaml::Null if !matches!(value, "null" | "Null" | "NULL" | "~") => {}
                Yaml::Text(_) | Yaml::Null => return raw.to_string(),
                _ => {
                    note_inline_hash(line, &mut unprovable);
                    return raw.to_string();
                }
            }
            quoted = true;
            format!("{key}: \"{}\"{}", value.replace('\\', "\\\\").replace('"', "\\\""), if cr { "\r" } else { "" })
        })
        .collect();
    Lossy { text: quoted.then(|| lines.join("\n")), unprovable }
}

fn note_inline_hash(line: &str, unprovable: &mut Vec<String>) {
    let Some((key, value)) = pair_of(line) else { return };
    if key.is_empty() || value.is_empty() {
        return;
    }
    let mut rest = String::new();
    let chars: Vec<char> = value.trim_end().chars().collect();
    let mut at = 0;
    while at < chars.len() {
        if matches!(chars[at], '"' | '\'') {
            if let Some(end) = closed_quote(&chars, at) {
                at = end;
                continue;
            }
        }
        rest.push(chars[at]);
        at += 1;
    }
    if rest.starts_with('#') || rest.contains(" #") || rest.contains("\t#") {
        unprovable.push(key.to_string());
    }
}

fn closed_quote(chars: &[char], start: usize) -> Option<usize> {
    let quote = chars[start];
    let mut at = start + 1;
    while at < chars.len() {
        match chars[at] {
            '\\' if quote == '"' => at += 2,
            '"' if quote == '"' => return Some(at + 1),
            '\'' if quote == '\'' => {
                if chars.get(at + 1) == Some(&'\'') {
                    at += 2;
                } else {
                    return Some(at + 1);
                }
            }
            _ => at += 1,
        }
    }
    None
}

fn pair_of(line: &str) -> Option<(&str, &str)> {
    let chars: Vec<char> = line.chars().collect();
    let split = |end: usize| -> Option<(&str, &str)> {
        let byte: usize = chars[..end].iter().map(|c| c.len_utf8()).sum();
        let after = line[byte..].strip_prefix(':')?;
        let value = after.trim_start_matches([' ', '\t']);
        (value.len() < after.len()).then_some((&line[..byte], value))
    };
    if matches!(chars.first(), Some('"' | '\'')) {
        if let Some(pair) = closed_quote(&chars, 0).and_then(split) {
            return Some(pair);
        }
    }
    if chars.first().is_none_or(|c| c.is_whitespace() || *c == '#') {
        return None;
    }
    let colon = line.find(':')?;
    let key = &line[..colon];
    let after = &line[colon + 1..];
    let value = after.trim_start_matches([' ', '\t']);
    (value.len() < after.len()).then_some((key, value))
}

pub(super) fn slug(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-')) {
        return name.to_string();
    }
    let mut out = String::new();
    let mut pending = false;
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending && !out.is_empty() {
                out.push('-');
            }
            pending = false;
            out.push(ch);
        } else {
            pending = true;
        }
    }
    out
}

fn rewritten(fm: &Frontmatter, body: &str, session: &str, now: &str) -> String {
    let mut metadata = fm.metadata.clone();
    set(&mut metadata, "originSessionId".into(), Yaml::Text(session.into()));
    set(&mut metadata, "modified".into(), Yaml::Text(now.into()));
    let mut block = vec![("node_type".to_string(), Yaml::Text("memory".into()))];
    block.extend(metadata.into_iter().filter(|(key, value)| key != "node_type" && *value != Yaml::Null));
    let mut head = vec![("name".to_string(), Yaml::Text(slug(fm.name.as_deref().unwrap_or(""))))];
    if let Some(description) = &fm.description {
        head.push(("description".into(), Yaml::Text(description.clone())));
    }
    head.push(("metadata".into(), Yaml::Map(js_order(block))));
    format!("---\n{}---\n\n{}", yaml::stringify(&head), body.trim_start_matches('\n'))
}

fn dated(content: &str, now: &str) -> Option<String> {
    let (head, body) = wv(content)?;
    let (closing, end) = vne(content)?;
    if closing.trim() != head.trim() {
        return None;
    }
    let held = plain(content)?;
    if held.0.is_empty() {
        return None;
    }
    let lines: Vec<&str> = content[..end].split('\n').collect();
    let cr = if content[..end].contains("\r\n") { "\r" } else { "" };
    let line = |indent: &str, tail: &str| format!("{indent}modified: {now}{tail}{cr}");
    let modified: Vec<usize> = (1..lines.len().saturating_sub(1)).filter(|at| is_modified_line(lines[*at])).collect();
    if modified.len() > 1 || (modified.is_empty() && held.0.metadata.iter().any(|(key, _)| key == "modified")) {
        return None;
    }
    let edited: Vec<String> = match modified.first() {
        Some(at) => {
            let (indent, tail) = modified_parts(lines[*at].strip_suffix('\r').unwrap_or(lines[*at]));
            let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
            out[*at] = line(&indent, &tail);
            out
        }
        None => insert_modified(&lines, &line)?,
    };
    let stamped = format!("{}{}", edited.join("\n"), &content[end..]);
    let (after_head, after_end) = (plain(&stamped)?, vne(&stamped)?.1);
    let mut expected = held.0.clone();
    set(&mut expected.metadata, "modified".into(), Yaml::Text(now.into()));
    expected.metadata = js_order(expected.metadata);
    (after_head.0.same(&expected) && after_head.1 == body && stamped[after_end..] == content[end..]).then_some(stamped)
}

fn plain(content: &str) -> Option<(Frontmatter, String)> {
    let (head, body) = wv(content)?;
    let fm = match read(head) {
        Ok(document) => Frontmatter::from(&as_map(document)),
        Err(()) => Frontmatter::default(),
    };
    Some((fm, body.to_string()))
}

fn is_modified_line(line: &str) -> bool {
    let rest = line.trim_start();
    rest.strip_prefix("modified").is_some_and(|after| after.trim_start().starts_with(':'))
}

fn modified_parts(line: &str) -> (String, String) {
    let rest = line.trim_start();
    let indent = line[..line.len() - rest.len()].to_string();
    let value = rest["modified".len()..].trim_start().strip_prefix(':').unwrap_or("");
    if value.trim_start().starts_with(['"', '\'']) {
        return (indent, String::new());
    }
    let bytes = value.as_bytes();
    let hash = (1..bytes.len()).find(|at| bytes[*at] == b'#' && matches!(bytes[at - 1], b' ' | b'\t'));
    match hash {
        Some(hash) => {
            let start = value[..hash].trim_end_matches([' ', '\t']).len();
            (indent, value[start..].to_string())
        }
        None => (indent, String::new()),
    }
}

fn is_blank_or_comment(line: &str) -> bool {
    let rest = line.trim_start();
    rest.is_empty() || rest.starts_with('#')
}

fn is_indented(line: &str) -> bool {
    line.starts_with(char::is_whitespace) && !line.trim().is_empty()
}

fn no_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn insert_modified(lines: &[&str], line: &dyn Fn(&str, &str) -> String) -> Option<Vec<String>> {
    let starts = |pattern: fn(&str) -> bool| (1..lines.len()).find(|at| pattern(no_cr(lines[*at])));
    let named = starts(|line| line.starts_with("metadata:"));
    let block = starts(|line| line.strip_prefix("metadata:").is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#')));
    if named.is_some() && block.is_none() {
        return None;
    }
    let mut out: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    let Some(block) = block else {
        let closing = (0..lines.len()).rev().find(|at| no_cr(lines[*at]).trim() == "---")?;
        if closing == 0 {
            return None;
        }
        out.insert(closing, line("", ""));
        return Some(out);
    };
    let end = block_end(lines, block);
    let indent = lines[block + 1..end]
        .iter()
        .find(|held| is_indented(no_cr(held)) && !is_blank_or_comment(no_cr(held)))
        .map(|held| held[..held.len() - held.trim_start().len()].to_string())
        .unwrap_or_else(|| "  ".into());
    out.insert(end, line(&indent, ""));
    Some(out)
}

fn block_end(lines: &[&str], block: usize) -> usize {
    let last = lines.len() - 1;
    let mut at = block + 1;
    while at < last {
        if is_indented(no_cr(lines[at])) {
            at += 1;
            continue;
        }
        if is_blank_or_comment(no_cr(lines[at])) {
            let mut next = at + 1;
            while next < last && is_blank_or_comment(no_cr(lines[next])) {
                next += 1;
            }
            if next < last && is_indented(no_cr(lines[next])) {
                at = next;
                continue;
            }
        }
        break;
    }
    at
}

fn wv(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("---")?;
    let space = &rest[..rest.len() - rest.trim_start().len()];
    let start = 3 + space.rfind('\n')? + 1;
    let after = &text[start..];
    let end = after.find("---")?;
    Some((&after[..end], after[end + 3..].trim_start()))
}

fn vne(text: &str) -> Option<(&str, usize)> {
    let rest = text.strip_prefix("---")?;
    let rest_start = 3 + (rest.len() - rest.trim_start_matches([' ', '\t']).len());
    let start = match text[rest_start..].strip_prefix("\r\n") {
        Some(_) => rest_start + 2,
        None => text[rest_start..].strip_prefix('\n').map(|_| rest_start + 1)?,
    };
    let bytes = text.as_bytes();
    for at in start..=text.len() {
        if !text.is_char_boundary(at) {
            continue;
        }
        let fence = if text[at..].starts_with("\r\n---") {
            at + 5
        } else if text[at..].starts_with("\n---") {
            at + 4
        } else {
            continue;
        };
        let tail = &text[fence..];
        let spaces = tail.len() - tail.trim_start_matches([' ', '\t']).len();
        let after = fence + spaces;
        let end = if after == text.len() {
            after
        } else if text[after..].starts_with("\r\n") {
            after + 2
        } else if bytes[after] == b'\n' {
            after + 1
        } else {
            continue;
        };
        return Some((&text[start..at], end));
    }
    None
}
