use serde_json::Value;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(super) const SHOWN: usize = 30;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Unit {
    User,
    Text,
    Use(String),
    Result,
    TurnDone,
    Other,
}

#[derive(Default)]
pub(super) struct TranscriptUnits {
    path: Option<PathBuf>,
    offset: u64,
    units: Vec<Unit>,
}

impl TranscriptUnits {
    pub(super) fn refresh(&mut self, path: &Path) -> &[Unit] {
        if self.path.as_deref() != Some(path) {
            *self = TranscriptUnits { path: Some(path.to_path_buf()), ..Default::default() };
        }
        let Ok(mut file) = std::fs::File::open(path) else {
            return &self.units;
        };
        let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        if len < self.offset {
            self.offset = 0;
            self.units.clear();
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return &self.units;
        }
        let mut tail = Vec::new();
        if file.take(len - self.offset).read_to_end(&mut tail).is_err() {
            return &self.units;
        }
        // Only whole lines: a row still being written is read next time.
        let Some(end) = tail.iter().rposition(|byte| *byte == b'\n') else {
            return &self.units;
        };
        for line in tail[..end].split(|byte| *byte == b'\n') {
            if let Ok(row) = serde_json::from_slice::<Value>(line) {
                push_units(&mut self.units, &row);
            }
        }
        self.offset += end as u64 + 1;
        &self.units
    }
}

fn push_units(units: &mut Vec<Unit>, row: &Value) {
    if row.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let content = row.pointer("/message/content");
    match row.get("type").and_then(Value::as_str) {
        Some("user") => {
            if row.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return;
            }
            match content {
                Some(Value::Array(blocks)) => {
                    let mut text = false;
                    for block in blocks {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                            units.push(Unit::Result);
                        } else {
                            text = true;
                        }
                    }
                    if text {
                        units.push(Unit::User);
                    }
                }
                Some(_) => units.push(Unit::User),
                None => {}
            }
        }
        Some("assistant") => {
            for block in content.and_then(Value::as_array).into_iter().flatten() {
                units.push(match block.get("type").and_then(Value::as_str) {
                    Some("text") => Unit::Text,
                    Some("tool_use") => Unit::Use(block.get("id").and_then(Value::as_str).unwrap_or_default().to_string()),
                    _ => Unit::Other,
                });
            }
        }
        Some("system") => match row.get("subtype").and_then(Value::as_str) {
            // A compaction starts the view over from its boundary.
            Some("compact_boundary") => units.clear(),
            Some("turn_duration") => units.push(Unit::TurnDone),
            _ => units.push(Unit::Other),
        },
        Some("attachment") => {
            if row.pointer("/attachment/type").and_then(Value::as_str) == Some("prompt_snapshot") {
                units.push(Unit::Other);
            }
        }
        _ => {}
    }
}

pub(super) struct Cap {
    pub hidden: usize,
    pub users: usize,
    pub texts: usize,
    pub uses: HashSet<String>,
    pub turn_dones: usize,
}

pub(super) fn cap(units: &[Unit]) -> Option<Cap> {
    let hidden = units.len().checked_sub(SHOWN).filter(|hidden| *hidden > 0)?;
    let mut cap = Cap { hidden, users: 0, texts: 0, uses: HashSet::new(), turn_dones: 0 };
    for unit in &units[..hidden] {
        match unit {
            Unit::User => cap.users += 1,
            Unit::Text => cap.texts += 1,
            Unit::Use(id) => {
                cap.uses.insert(id.clone());
            }
            Unit::TurnDone => cap.turn_dones += 1,
            Unit::Result | Unit::Other => {}
        }
    }
    Some(cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn units(rows: &[Value]) -> Vec<Unit> {
        let mut out = Vec::new();
        for row in rows {
            push_units(&mut out, row);
        }
        out
    }

    #[test]
    fn counts_blocks_snapshots_and_turn_lines() {
        let rows = vec![
            json!({"type":"user","message":{"content":"go"}}),
            json!({"type":"attachment","attachment":{"type":"skill_listing"}}),
            json!({"type":"attachment","attachment":{"type":"prompt_snapshot"}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1"}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
            json!({"type":"user","isMeta":true,"message":{"content":"caveat"}}),
            json!({"type":"system","subtype":"turn_duration"}),
        ];
        assert_eq!(
            units(&rows),
            vec![Unit::User, Unit::Other, Unit::Use("t1".into()), Unit::Result, Unit::TurnDone]
        );
    }

    #[test]
    fn thirty_messages_are_not_capped() {
        let mut list = vec![Unit::User, Unit::Other];
        for i in 0..13 {
            list.push(Unit::Use(format!("t{i}")));
            list.push(Unit::Result);
        }
        list.extend([Unit::Other, Unit::Text]);
        assert_eq!(list.len(), 30);
        assert!(cap(&list).is_none());
        list.push(Unit::Text);
        let capped = cap(&list).unwrap();
        assert_eq!((capped.hidden, capped.users), (1, 1));
    }
}
