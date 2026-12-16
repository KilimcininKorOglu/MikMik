use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

const KEPT: usize = 8;

#[derive(Default)]
pub(super) struct Lineage {
    owner: Option<(String, Vec<String>)>,
    withheld: HashSet<String>,
    parent: Option<(String, String)>,
}

impl Lineage {
    pub(super) fn earlier(&self, session_id: &str) -> &[String] {
        match &self.owner {
            Some((owner, ids)) if owner == session_id => ids,
            _ => &[],
        }
    }

    pub(super) fn parent(&self, session_id: &str) -> Option<&str> {
        self.parent.as_ref().filter(|(child, parent)| child == session_id && parent != session_id).map(|(_, parent)| parent.as_str())
    }

    fn handed_on_from(&self, session_id: &str) -> Vec<String> {
        if self.withheld.contains(session_id) {
            return Vec::new();
        }
        let mut ids = self.earlier(session_id).to_vec();
        ids.push(session_id.to_string());
        ids
    }

    fn replace(&mut self, session_id: &str, ids: impl IntoIterator<Item = String>, from_store: bool) {
        let mut seen = HashSet::new();
        let ids: Vec<String> = ids
            .into_iter()
            .filter(|id| is_session_id(id) && seen.insert(id.clone()) && id != session_id)
            .collect();
        let ids = ids[ids.len().saturating_sub(KEPT)..].to_vec();
        self.owner = Some((session_id.to_string(), ids));
        if from_store {
            self.withheld.remove(session_id);
        } else {
            self.withheld.insert(session_id.to_string());
        }
    }

    pub(super) fn cleared(&mut self, from: &str, to: &str) {
        let ids = self.handed_on_from(from);
        self.replace(to, ids, true);
        self.parent = Some((to.to_string(), from.to_string()));
    }

    pub(super) fn resumed(&mut self, session_id: &str, records: &[Value], from_store: bool) {
        let mut ids = Vec::new();
        if from_store {
            for record in records {
                if record.get("remoteSourced") == Some(&Value::Bool(true)) {
                    continue;
                }
                let kind = record.get("type").and_then(Value::as_str);
                let boundary = kind == Some("system") && record.get("subtype").and_then(Value::as_str) == Some("compact_boundary");
                if !matches!(kind, Some("user" | "assistant")) && !boundary {
                    continue;
                }
                if let Some(id) = record.pointer("/forkedFrom/sessionId").and_then(Value::as_str) {
                    ids.push(id.to_string());
                }
                if let Some(id) = record.get("sessionId").and_then(Value::as_str) {
                    ids.push(id.to_string());
                }
            }
        }
        self.replace(session_id, ids, from_store);
    }
}

pub(super) fn in_store(path: &Path) -> bool {
    path.starts_with(crate::config::config_dir().join("projects"))
}

fn is_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(n: u32) -> String {
        format!("{n:08x}-0000-4000-8000-000000000000")
    }

    #[test]
    fn clears_carry_the_last_eight_earlier_sessions() {
        let mut lineage = Lineage::default();
        for n in 0..10 {
            lineage.cleared(&id(n), &id(n + 1));
        }
        let earlier = lineage.earlier(&id(10));
        assert_eq!(earlier, &(2..10).map(id).collect::<Vec<_>>()[..]);
        assert!(lineage.earlier(&id(9)).is_empty());
    }

    #[test]
    fn a_transcript_outside_the_store_hands_nothing_on() {
        let records = vec![
            json!({"type": "user", "sessionId": id(1)}),
            json!({"type": "assistant", "sessionId": id(2), "forkedFrom": {"sessionId": id(3)}}),
            json!({"type": "attachment", "sessionId": id(4)}),
            json!({"type": "user", "sessionId": "not-a-uuid"}),
        ];
        let mut lineage = Lineage::default();
        lineage.resumed(&id(2), &records, true);
        assert_eq!(lineage.earlier(&id(2)), &[id(1), id(3)][..]);
        lineage.cleared(&id(2), &id(5));
        assert_eq!(lineage.earlier(&id(5)), &[id(1), id(3), id(2)][..]);

        let mut outside = Lineage::default();
        outside.resumed(&id(2), &records, false);
        assert!(outside.earlier(&id(2)).is_empty());
        outside.cleared(&id(2), &id(5));
        assert!(outside.earlier(&id(5)).is_empty());
    }
}
