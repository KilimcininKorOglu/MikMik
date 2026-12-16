use super::store::{atomic_write, inbox_path, lock};
use serde_json::{json, Map, Value};

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub from: String,
    pub text: String,
    pub summary: Option<String>,
    pub timestamp: String,
    pub color: Option<String>,
}

impl Message {
    pub fn new(from: impl Into<String>, text: impl Into<String>) -> Self {
        Message { from: from.into(), text: text.into(), timestamp: super::now_iso(), ..Default::default() }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub from: String,
    pub text: String,
    pub summary: Option<String>,
    pub timestamp: String,
    pub color: Option<String>,
    pub read: bool,
    pub msg_id: Option<String>,
    raw: Map<String, Value>,
}

impl Entry {
    pub fn key(&self) -> String {
        entry_key(&self.from, &self.timestamp, &self.text)
    }
}

fn entry_key(from: &str, timestamp: &str, text: &str) -> String {
    format!("{from}|{timestamp}|{text}")
}

// Validate the same fields during a locked reread without cloning the envelope.
struct EntryFields<'a> {
    from: &'a str,
    timestamp: &'a str,
    text: &'a str,
    read: bool,
}

fn entry_fields(raw: &Map<String, Value>) -> Option<EntryFields<'_>> {
    for field in ["summary", "color"] {
        if !matches!(raw.get(field), None | Some(Value::Null | Value::String(_))) {
            return None;
        }
    }
    Some(EntryFields {
        from: raw.get("from")?.as_str()?,
        timestamp: raw.get("timestamp")?.as_str()?,
        text: raw.get("text")?.as_str()?,
        read: match raw.get("read") {
            None => false,
            Some(value) => value.as_bool()?,
        },
    })
}

pub(crate) fn parse_entry(value: &Value) -> Option<Entry> {
    let raw = value.as_object()?;
    let fields = entry_fields(raw)?;
    let text_of = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
    Some(Entry {
        from: fields.from.to_string(),
        text: fields.text.to_string(),
        timestamp: fields.timestamp.to_string(),
        summary: text_of("summary"),
        color: text_of("color"),
        read: fields.read,
        msg_id: text_of("msg_id"),
        raw: raw.clone(),
    })
}

fn entry_value(entry: &Entry) -> Value {
    Value::Object(entry.raw.clone())
}

pub fn team_deleted(team: &str) -> bool {
    team.strip_prefix("session-").is_some_and(|rest| rest.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
        && !super::store::config_path(team).is_file()
}

pub fn read(agent: &str, team: &str) -> Vec<Entry> {
    let Ok(text) = std::fs::read_to_string(inbox_path(team, agent)) else { return Vec::new() };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    items.iter().filter_map(parse_entry).collect()
}

pub fn read_unread(agent: &str, team: &str) -> Vec<Entry> {
    read(agent, team).into_iter().filter(|entry| !entry.read).collect()
}

fn read_strict(path: &std::path::Path) -> std::io::Result<Vec<Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(items)) => Ok(items),
            _ => Ok(Vec::new()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn write_items(path: &std::path::Path, items: &[Value]) -> std::io::Result<()> {
    atomic_write(path, &serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".into()))
}

pub fn write(to: &str, team: &str, message: &Message) -> Option<String> {
    if team_deleted(team) {
        return None;
    }
    let path = inbox_path(team, to);
    let msg_id = uuid::Uuid::new_v4().to_string();
    let mut envelope = Map::new();
    envelope.insert("from".into(), json!(message.from));
    envelope.insert("text".into(), json!(message.text));
    if let Some(summary) = &message.summary {
        envelope.insert("summary".into(), json!(summary));
    }
    envelope.insert("timestamp".into(), json!(message.timestamp));
    if let Some(color) = &message.color {
        envelope.insert("color".into(), json!(color));
    }
    envelope.insert("msgV".into(), json!(1));
    envelope.insert("msg_id".into(), json!(msg_id));
    envelope.insert("type".into(), json!("message"));
    envelope.insert("read".into(), json!(false));
    if let Some(signature) = super::lead_key::sign(&path, &envelope) {
        envelope.insert("lead_sig".into(), json!(signature));
    }
    let _guard = lock(&path).ok()?;
    let mut items = read_strict(&path).ok()?;
    items.push(Value::Object(envelope));
    write_items(&path, &items).ok()?;
    if team_deleted(team) {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    drop(_guard);
    // The watchers of this process look at once instead of at their next poll.
    super::runtime::mail_written();
    Some(msg_id)
}

pub fn mark_read(agent: &str, team: &str, delivered: Option<&[Entry]>) -> bool {
    let path = inbox_path(team, agent);
    let Ok(_guard) = lock(&path) else { return false };
    let Ok(mut items) = read_strict(&path) else { return false };
    if items.is_empty() {
        return true;
    }
    retain_unread(&mut items, delivered);
    write_items(&path, &items).is_ok()
}

fn retain_unread(items: &mut Vec<Value>, delivered: Option<&[Entry]>) {
    let Some(delivered) = delivered else {
        items.clear();
        return;
    };
    // One delivered key removes every match, even if a later write has a different msg_id.
    let gone: std::collections::HashSet<_> = delivered.iter().map(Entry::key).collect();
    items.retain(|item| {
        let Some(entry) = item.as_object().and_then(entry_fields) else { return false };
        !entry.read && (gone.is_empty() || !gone.contains(&entry_key(entry.from, entry.timestamp, entry.text)))
    });
}

pub fn drop_entry(agent: &str, team: &str, entry: &Entry) -> bool {
    mark_read(agent, team, Some(std::slice::from_ref(entry)))
}

pub fn clear(agent: &str, team: &str) {
    let path = inbox_path(team, agent);
    if !path.exists() {
        return;
    }
    if let Ok(_guard) = lock(&path) {
        let _ = atomic_write(&path, "[]");
    }
}

pub fn value_of(entry: &Entry) -> Value {
    entry_value(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgement_removes_duplicate_and_colliding_keys_but_keeps_new_arrivals() {
        let original = json!({"from":"a", "timestamp":"b", "text":"c|d", "msg_id":"1"});
        let delivered = [parse_entry(&original).unwrap(), parse_entry(&original).unwrap()];
        let first = json!({"from":"a", "timestamp":"b", "text":"next", "extra":[1, 2]});
        let last = json!({"from":"a", "timestamp":"later", "text":"c|d", "color":null});
        let mut reread = vec![
            original,
            first.clone(),
            json!({"from":"a", "timestamp":"b", "text":"c|d", "msg_id":"2"}),
            json!({"from":"a|b", "timestamp":"c", "text":"d"}),
            json!({"from":"a", "timestamp":"b", "text":"old", "read":true}),
            json!({"from":"a", "timestamp":"b", "text":"bad", "summary":false}),
            last.clone(),
        ];
        retain_unread(&mut reread, Some(&delivered));
        assert_eq!(reread, [first, last]);
    }

    #[test]
    fn empty_acknowledgement_preserves_unread_while_none_clears_all() {
        let unread = json!({"from":"a", "timestamp":"t", "text":"new", "read":false});
        let mut items = vec![unread.clone(), json!({"from":"a", "timestamp":"t", "text":"bad", "read":null})];
        retain_unread(&mut items, Some(&[]));
        assert_eq!(items, [unread]);
        retain_unread(&mut items, None);
        assert!(items.is_empty());
    }
}

