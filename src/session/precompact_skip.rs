use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub(super) const SKIP_BYTES: usize = 5_242_880;

#[derive(Deserialize)]
struct Keys {
    #[serde(rename = "parentUuid", default, deserialize_with = "present")]
    parent: Option<Value>,
    uuid: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    subtype: Option<String>,
    #[serde(rename = "compactMetadata")]
    compact: Option<Value>,
    #[serde(rename = "leafUuid")]
    leaf: Option<Value>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

struct Slot {
    line: usize,
    parent: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub skipped: HashSet<usize>,
}

pub(super) fn applies(len: usize, keep_all: bool) -> bool {
    !keep_all && len > SKIP_BYTES && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_PRECOMPACT_SKIP")
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn preserved_list(meta: &Value) -> Option<(Vec<String>, String)> {
    let preserved = meta.get("preservedMessages")?;
    let anchor = preserved.get("anchorUuid")?.as_str()?.to_owned();
    let uuids = preserved.get("uuids")?.as_array()?;
    if uuids.is_empty() {
        return None;
    }
    let uuids = uuids.iter().map(|uuid| uuid.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?;
    Some((uuids, anchor))
}

pub(super) fn plan(text: &str) -> Option<Plan> {
    let mut all_chain = Vec::new();
    let mut chain: Vec<Slot> = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    let mut duplicate = false;
    let mut any_boundary = false;
    let mut plain_at: Option<usize> = None;
    let mut preserved_seen = false;
    // The newest kept-rows boundary since the last plain one: its list and
    // its slot.
    let mut list: Option<(Vec<String>, String, usize)> = None;
    let mut prompts: Vec<(usize, bool)> = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let last_prompt = line.contains("\"type\":\"last-prompt\"");
        if !last_prompt && !line.contains("\"parentUuid\":") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Keys>(line) else { continue };
        if row.kind.as_deref() == Some("last-prompt") {
            prompts.push((line_no, row.leaf.as_ref().is_some_and(|leaf| !leaf.is_null())));
            continue;
        }
        let (Some(parent), Some(uuid)) = (row.parent, row.uuid) else { continue };
        if row.kind.as_deref() == Some("system") && row.subtype.as_deref() == Some("compact_boundary") {
            any_boundary = true;
            let meta = row.compact.unwrap_or(Value::Null);
            if truthy(meta.get("preservedMessages")) || truthy(meta.get("preservedSegment")) {
                preserved_seen = true;
                list = preserved_list(&meta).map(|(uuids, anchor)| (uuids, anchor, chain.len()));
            } else {
                chain.clear();
                index_of.clear();
                duplicate = false;
                preserved_seen = false;
                list = None;
                plain_at = Some(line_no);
            }
        }
        if index_of.insert(uuid, chain.len()).is_some() {
            duplicate = true;
        }
        all_chain.push(line_no);
        chain.push(Slot { line: line_no, parent: parent.as_str().map(str::to_owned) });
    }
    if !any_boundary {
        return None;
    }
    let mut start = chain.first().filter(|slot| Some(slot.line) == plain_at).map(|slot| slot.line);
    let kept: HashSet<usize> = if preserved_seen {
        match dispatch(&chain, &index_of, list.as_ref(), duplicate, plain_at) {
            Some((kept, boundary)) => {
                start = start.max(Some(chain[boundary].line));
                kept
            }
            None => chain.iter().map(|slot| slot.line).collect(),
        }
    } else {
        chain.iter().map(|slot| slot.line).collect()
    };
    let mut skipped: HashSet<usize> = all_chain.into_iter().filter(|line| !kept.contains(line)).collect();
    if let Some(start) = start {
        let newest_leaf = prompts.iter().rev().find(|(line, leaf)| *line < start && *leaf).map(|(line, _)| *line);
        skipped.extend(prompts.iter().map(|(line, _)| *line).filter(|line| *line < start && Some(*line) != newest_leaf));
    }
    (!skipped.is_empty()).then_some(Plan { skipped })
}

fn dispatch(
    chain: &[Slot],
    index_of: &HashMap<String, usize>,
    list: Option<&(Vec<String>, String, usize)>,
    duplicate: bool,
    plain_at: Option<usize>,
) -> Option<(HashSet<usize>, usize)> {
    let (uuids, anchor, boundary) = list?;
    let boundary = *boundary;
    let preserved = uuids.iter().map(|uuid| index_of.get(uuid).copied()).collect::<Option<Vec<usize>>>()?;
    let named: HashSet<usize> = preserved.iter().copied().collect();
    if index_of.get(anchor).is_some_and(|slot| *slot < boundary && !named.contains(slot)) || duplicate {
        return None;
    }
    let mut kept: HashSet<usize> = HashSet::new();
    if chain.first().is_some_and(|slot| Some(slot.line) == plain_at) {
        kept.insert(0);
    }
    kept.extend(preserved.iter().copied());
    for slot in boundary..chain.len() {
        kept.insert(slot);
        let mut cursor = chain[slot].parent.as_ref().and_then(|parent| index_of.get(parent)).copied();
        while let Some(ancestor) = cursor.filter(|ancestor| *ancestor < boundary && !named.contains(ancestor) && !kept.contains(ancestor)) {
            kept.insert(ancestor);
            cursor = chain[ancestor].parent.as_ref().and_then(|parent| index_of.get(parent)).copied();
        }
    }
    Some((kept.into_iter().map(|slot| chain[slot].line).collect(), boundary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(uuid: &str, parent: Option<&str>) -> String {
        json!({"parentUuid": parent, "isSidechain": false, "type": "user", "message": {"role": "user", "content": uuid}, "uuid": uuid}).to_string()
    }

    fn boundary(uuid: &str, meta: Value) -> String {
        json!({"parentUuid": null, "logicalParentUuid": "x", "type": "system", "subtype": "compact_boundary", "uuid": uuid, "compactMetadata": meta}).to_string()
    }

    fn skipped(lines: &[String]) -> Vec<usize> {
        let mut skipped: Vec<usize> = plan(&lines.join("\n")).map(|plan| plan.skipped.into_iter().collect()).unwrap_or_default();
        skipped.sort_unstable();
        skipped
    }

    #[test]
    fn a_plain_boundary_leaves_earlier_chain_and_prompt_rows_unread() {
        let lines = vec![
            row("a", None),
            row("b", Some("a")),
            json!({"type": "last-prompt", "leafUuid": "a", "sessionId": "s"}).to_string(),
            json!({"type": "last-prompt", "leafUuid": "b", "sessionId": "s"}).to_string(),
            json!({"type": "custom-title", "customTitle": "kept", "sessionId": "s"}).to_string(),
            boundary("c", json!({"trigger": "manual"})),
            row("d", Some("c")),
            json!({"type": "last-prompt", "leafUuid": "d", "sessionId": "s"}).to_string(),
        ];
        assert_eq!(skipped(&lines), vec![0, 1, 2]);
    }

    #[test]
    fn no_boundary_reads_every_row() {
        assert_eq!(plan(&[row("a", None), row("b", Some("a"))].join("\n")), None);
    }

    #[test]
    fn a_kept_rows_boundary_dispatches_its_list_and_the_ancestors_after_it() {
        let lines = vec![
            row("a", None),
            row("b", Some("a")),
            row("k", Some("b")),
            row("s", Some("a")),
            boundary("c", json!({"preservedMessages": {"anchorUuid": "sum", "uuids": ["k"]}})),
            row("sum", Some("c")),
            row("n", Some("s")),
        ];
        assert_eq!(skipped(&lines), vec![1]);
    }

    #[test]
    fn a_list_that_cannot_be_followed_reads_every_row_since_the_plain_boundary() {
        let lines = vec![
            row("old", None),
            boundary("p", json!({})),
            row("a", Some("p")),
            boundary("c", json!({"preservedMessages": {"anchorUuid": "sum", "uuids": ["gone"]}})),
            row("sum", Some("c")),
        ];
        assert_eq!(skipped(&lines), vec![0]);
        let anchored = vec![
            row("a", None),
            row("sum", Some("a")),
            boundary("c", json!({"preservedMessages": {"anchorUuid": "sum", "uuids": ["a"]}})),
        ];
        assert_eq!(skipped(&anchored), Vec::<usize>::new());
    }

    #[test]
    fn small_files_and_the_switch_read_everything() {
        assert!(!applies(SKIP_BYTES, false));
        assert!(!applies(SKIP_BYTES + 1, true));
    }
}
