use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

#[derive(Default)]
struct Counts {
    dropped_blocks: usize,
    cleaned_rows: usize,
    wrapped_rows: usize,
    dropped_rows: usize,
    stop_hook_summaries_repaired: usize,
    other_system_rows_repaired: usize,
}

impl Counts {
    fn clean(&self) -> bool {
        self.cleaned_rows == 0
            && self.wrapped_rows == 0
            && self.dropped_rows == 0
            && self.stop_hook_summaries_repaired == 0
            && self.other_system_rows_repaired == 0
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 { one.to_string() } else { many.to_string() }
}

fn summary(site: &str, counts: &Counts) -> String {
    let parts = [
        (counts.cleaned_rows > 0).then(|| format!(
            "removed {} malformed content {} from {} {}",
            counts.dropped_blocks,
            plural(counts.dropped_blocks, "block", "blocks"),
            counts.cleaned_rows,
            plural(counts.cleaned_rows, "row", "rows"),
        )),
        (counts.wrapped_rows > 0).then(|| format!(
            "wrapped the string content of {} assistant {} in a text block",
            counts.wrapped_rows,
            plural(counts.wrapped_rows, "row", "rows"),
        )),
        (counts.dropped_rows > 0).then(|| format!("dropped {} unreadable {}", counts.dropped_rows, plural(counts.dropped_rows, "row", "rows"))),
        (counts.stop_hook_summaries_repaired > 0).then(|| format!(
            "repaired the fields of {} stop hook {} not in the shape this build writes",
            counts.stop_hook_summaries_repaired,
            plural(counts.stop_hook_summaries_repaired, "summary", "summaries"),
        )),
        (counts.other_system_rows_repaired > 0).then(|| format!(
            "repaired malformed fields on {} system {} (not stop hook summaries)",
            counts.other_system_rows_repaired,
            plural(counts.other_system_rows_repaired, "row", "rows"),
        )),
    ];
    format!("{site}: {}", parts.into_iter().flatten().collect::<Vec<_>>().join(", "))
}

#[derive(Default)]
pub(super) struct RowRepair {
    dropped: HashMap<String, Option<String>>,
    kept: HashSet<String>,
    counts: Counts,
}

impl RowRepair {
    pub(super) fn admit(&mut self, row: &mut Value) -> bool {
        let mut owned = std::borrow::Cow::Owned(std::mem::take(row));
        let keep = self.admit_shared(&mut owned);
        *row = owned.into_owned();
        keep
    }

    pub(super) fn admit_shared(&mut self, row: &mut std::borrow::Cow<'_, Value>) -> bool {
        let Some(object) = row.as_object() else { return true };
        let kind = object.get("type").and_then(Value::as_str).map(str::to_string);
        let keep = match kind.as_deref() {
            Some("system") => {
                if let Some(edits) = system_edits(object) {
                    let object = row.to_mut().as_object_mut().expect("an object row");
                    apply(object, edits);
                    if object.get("subtype").and_then(Value::as_str) == Some("stop_hook_summary") {
                        self.counts.stop_hook_summaries_repaired += 1;
                    } else {
                        self.counts.other_system_rows_repaired += 1;
                    }
                }
                true
            }
            Some(kind @ ("user" | "assistant")) => match message_repair(kind, object.get("message")) {
                Repair::Keep => true,
                Repair::Drop => {
                    self.counts.dropped_rows += 1;
                    if let Some(uuid) = object.get("uuid").and_then(Value::as_str).filter(|uuid| !self.kept.contains(*uuid)) {
                        let parent = object.get("parentUuid").and_then(Value::as_str).map(str::to_string);
                        self.dropped.insert(uuid.to_string(), parent);
                    }
                    false
                }
                Repair::Content { content, dropped_blocks, wrapped } => {
                    if let Some(message) = row.to_mut().get_mut("message").and_then(Value::as_object_mut) {
                        message.insert("content".into(), Value::Array(content));
                    }
                    self.counts.dropped_blocks += dropped_blocks;
                    if wrapped {
                        self.counts.wrapped_rows += 1;
                    } else {
                        self.counts.cleaned_rows += 1;
                    }
                    true
                }
            },
            _ => true,
        };
        if keep {
            let parent = row.get("parentUuid").and_then(Value::as_str)
                .filter(|parent| !self.kept.contains(*parent) && self.dropped.contains_key(*parent))
                .map(str::to_string);
            if let Some(parent) = parent {
                let resolved = self.resolve(&parent).map_or(Value::Null, Value::String);
                if let Some(object) = row.to_mut().as_object_mut() {
                    object.insert("parentUuid".into(), resolved);
                }
            }
            if let Some(uuid) = row.get("uuid").and_then(Value::as_str) {
                self.kept.insert(uuid.to_string());
            }
        }
        keep
    }

    fn resolve(&mut self, from: &str) -> Option<String> {
        let mut visited = Vec::new();
        let mut current = Some(from.to_string());
        while let Some(uuid) = current.clone() {
            if self.kept.contains(&uuid) || !self.dropped.contains_key(&uuid) {
                break;
            }
            if visited.contains(&uuid) {
                current = None;
                break;
            }
            current = self.dropped.get(&uuid).cloned().flatten();
            visited.push(uuid);
        }
        for uuid in visited {
            self.dropped.insert(uuid, current.clone());
        }
        current
    }

    pub(super) fn finish(self) {
        if !self.counts.clean() {
            crate::skills::debug_log_at("WARN", &summary("transcript load", &self.counts));
        }
    }
}

enum Repair {
    Keep,
    Drop,
    Content { content: Vec<Value>, dropped_blocks: usize, wrapped: bool },
}

fn readable_block(block: &Value) -> bool {
    block.get("type").is_some_and(Value::is_string)
}

fn message_repair(kind: &str, message: Option<&Value>) -> Repair {
    let Some(message) = message.and_then(Value::as_object) else { return Repair::Drop };
    match message.get("content") {
        Some(Value::String(text)) => {
            if kind != "assistant" {
                Repair::Keep
            } else if text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}').is_empty() {
                Repair::Drop
            } else {
                Repair::Content { content: vec![json!({"type": "text", "text": text})], dropped_blocks: 0, wrapped: true }
            }
        }
        Some(Value::Array(blocks)) => {
            if blocks.iter().all(readable_block) {
                return Repair::Keep;
            }
            let kept: Vec<Value> = blocks.iter().filter(|block| readable_block(block)).cloned().collect();
            if kept.is_empty() {
                Repair::Drop
            } else {
                Repair::Content { dropped_blocks: blocks.len() - kept.len(), content: kept, wrapped: false }
            }
        }
        _ => Repair::Drop,
    }
}

#[derive(Clone)]
enum Edit {
    Set(&'static str, Value),
    Remove(&'static str),
}

impl Edit {
    fn key(&self) -> &'static str {
        match self {
            Edit::Set(key, _) | Edit::Remove(key) => *key,
        }
    }
}

fn apply(object: &mut Map<String, Value>, edits: Vec<Edit>) {
    for edit in edits {
        match edit {
            Edit::Set(key, value) => {
                object.insert(key.into(), value);
            }
            Edit::Remove(key) => {
                object.shift_remove(key);
            }
        }
    }
}

fn system_edits(row: &Map<String, Value>) -> Option<Vec<Edit>> {
    let mut edits = string_field(row, "content", false);
    edits.extend(subtype_edits(row));
    (!edits.is_empty()).then_some(edits)
}

fn subtype_edits(row: &Map<String, Value>) -> Vec<Edit> {
    match row.get("subtype").and_then(Value::as_str) {
        Some("stop_hook_summary") => stop_hook_edits(row),
        Some("informational") => required_string(row, "content"),
        Some("memory_saved") => [string_list(row, "writtenPaths", true), optional_string(row, "verb"), counts_only(row, &["teamCount"])].concat(),
        Some("permission_retry") => string_list(row, "commands", true),
        Some("model_refusal_fallback") => [
            required_string(row, "content"),
            string_list(row, "retractedMessageUuids", false),
            string_field(row, "fallbackModel", true),
            string_field(row, "originalModel", true),
        ]
        .concat(),
        Some("compact_boundary") => compact_boundary_edits(row),
        Some("scheduled_task_fire") => [string_list(row, "foldedUuids", false), counts_only(row, &["noOpStreak"]), optional_string(row, "streakStartedAt")].concat(),
        Some("local_command") => [required_string(row, "content"), command_run(row)].concat(),
        Some("turn_duration") => {
            let mut edits = Vec::new();
            if !finite_nonnegative(row.get("durationMs")) {
                edits.push(Edit::Set("durationMs", json!(0)));
            }
            const BUDGET: [&str; 3] = ["budgetTokens", "budgetLimit", "budgetNudges"];
            if (finite_nonnegative(row.get("budgetTokens")) && finite_nonnegative(row.get("budgetLimit"))) || BUDGET.iter().all(|key| row.get(*key).is_none()) {
                edits.extend(counts_only(row, &["budgetNudges"]));
            } else {
                edits.extend(BUDGET.iter().filter(|key| row.get(**key).is_some()).map(|key| Edit::Remove(*key)));
            }
            edits.extend(counts_only(row, &["messageCount", "pendingBackgroundAgentCount", "pendingWorkflowCount", "briefHiddenCount"]));
            edits
        }
        _ => Vec::new(),
    }
}

fn string_field(row: &Map<String, Value>, key: &'static str, fill: bool) -> Vec<Edit> {
    match row.get(key) {
        Some(Value::String(_)) => Vec::new(),
        None if !fill => Vec::new(),
        _ => vec![Edit::Set(key, json!(""))],
    }
}

fn required_string(row: &Map<String, Value>, key: &'static str) -> Vec<Edit> {
    if row.get(key).is_none() { vec![Edit::Set(key, json!(""))] } else { Vec::new() }
}

fn optional_string(row: &Map<String, Value>, key: &'static str) -> Vec<Edit> {
    match row.get(key) {
        None | Some(Value::String(_)) => Vec::new(),
        Some(_) => vec![Edit::Remove(key)],
    }
}

fn count(value: &Value) -> bool {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    value.as_u64().is_some_and(|n| n as f64 <= MAX_SAFE)
        || value.as_f64().is_some_and(|n| n.fract() == 0.0 && (0.0..=MAX_SAFE).contains(&n))
}

fn finite_nonnegative(value: Option<&Value>) -> bool {
    value.and_then(Value::as_f64).is_some_and(|n| n.is_finite() && n >= 0.0)
}

fn counts_only(row: &Map<String, Value>, keys: &[&'static str]) -> Vec<Edit> {
    keys.iter().filter(|key| row.get(**key).is_some_and(|value| !count(value))).map(|key| Edit::Remove(*key)).collect()
}

fn numbers_only(row: &Map<String, Value>, keys: &[&'static str]) -> Vec<Edit> {
    keys.iter().filter(|key| row.get(**key).is_some_and(|value| !finite_nonnegative(Some(value)))).map(|key| Edit::Remove(*key)).collect()
}

fn passing(value: Option<&Value>, test: impl Fn(&Value) -> bool) -> Value {
    match value {
        Some(Value::Array(items)) if items.iter().all(&test) => Value::Array(items.clone()),
        Some(Value::Array(items)) => Value::Array(items.iter().filter(|item| test(*item)).cloned().collect()),
        _ => json!([]),
    }
}

fn string_list(row: &Map<String, Value>, key: &'static str, required: bool) -> Vec<Edit> {
    let Some(value) = row.get(key) else {
        return if required { vec![Edit::Set(key, json!([]))] } else { Vec::new() };
    };
    if value.as_array().is_some_and(|items| items.iter().all(Value::is_string)) {
        return Vec::new();
    }
    if value.is_array() || required {
        vec![Edit::Set(key, passing(Some(value), Value::is_string))]
    } else {
        vec![Edit::Remove(key)]
    }
}

fn command_run(row: &Map<String, Value>) -> Vec<Edit> {
    let Some(value) = row.get("commandRun") else { return Vec::new() };
    let fits = value.as_object().is_some_and(|run| {
        run.get("command").is_some_and(Value::is_string)
            && run.get("args").is_some_and(Value::is_string)
            && run.get("plugin").is_none_or(Value::is_string)
    });
    if fits { Vec::new() } else { vec![Edit::Remove("commandRun")] }
}

fn compact_boundary_edits(row: &Map<String, Value>) -> Vec<Edit> {
    let Some(metadata) = row.get("compactMetadata") else { return Vec::new() };
    let Some(metadata) = metadata.as_object() else {
        return vec![Edit::Set("compactMetadata", json!({"trigger": "auto", "preTokens": 0}))];
    };
    let mut edits = Vec::new();
    if !matches!(metadata.get("trigger").and_then(Value::as_str), Some("auto" | "manual")) {
        edits.push(Edit::Set("trigger", json!("auto")));
    }
    if !finite_nonnegative(metadata.get("preTokens")) {
        edits.push(Edit::Set("preTokens", json!(0)));
    }
    edits.extend(numbers_only(metadata, &["postTokens", "cumulativeDroppedTokens", "durationMs"]));
    edits.extend(counts_only(metadata, &["messagesSummarized"]));
    if metadata.get("preservedMessages").is_some_and(|kept| !kept.get("uuids").is_some_and(Value::is_array) || !kept.is_object()) {
        edits.push(Edit::Remove("preservedMessages"));
    }
    edits.extend(string_list(metadata, "preCompactDiscoveredTools", false));
    let preserved = metadata.get("preservedMessages").and_then(Value::as_object).filter(|_| edits.iter().all(|edit| edit.key() != "preservedMessages"));
    let preserved_edits = preserved.map(|kept| string_list(kept, "allUuids", false)).unwrap_or_default();
    if edits.is_empty() && preserved_edits.is_empty() {
        return Vec::new();
    }
    let mut repaired = metadata.clone();
    apply(&mut repaired, edits);
    if let Some(kept) = preserved.filter(|_| !preserved_edits.is_empty()) {
        let mut kept = kept.clone();
        apply(&mut kept, preserved_edits);
        repaired.insert("preservedMessages".into(), Value::Object(kept));
    }
    vec![Edit::Set("compactMetadata", Value::Object(repaired))]
}

const STOP_HOOK_FIELDS: [&str; 9] = [
    "hookCount",
    "hookInfos",
    "hookErrors",
    "failedHookErrorIndexes",
    "hookAdditionalContext",
    "preventedContinuation",
    "stopReason",
    "hookLabel",
    "totalDurationMs",
];

fn finite(value: &Value) -> bool {
    value.as_f64().is_some_and(f64::is_finite)
}

fn whole(value: &Value) -> bool {
    value.as_u64().is_some() || value.as_f64().is_some_and(|n| n.fract() == 0.0 && n >= 0.0)
}

fn hook_info(value: &Value) -> bool {
    value.as_object().is_some_and(|info| {
        info.get("command").is_some_and(Value::is_string)
            && info.get("promptText").is_none_or(Value::is_string)
            && info.get("durationMs").is_none_or(finite)
    })
}

fn stop_hook_shape(row: &Map<String, Value>) -> Map<String, Value> {
    let label = row.get("hookLabel").filter(|label| label.as_str().is_some_and(|label| !label.is_empty()));
    let valid = row.get("hookCount").is_some_and(count)
        && row.get("hookInfos").and_then(Value::as_array).is_some_and(|infos| infos.iter().all(hook_info))
        && row.get("hookErrors").and_then(Value::as_array).is_some_and(|errors| errors.iter().all(Value::is_string))
        && row.get("failedHookErrorIndexes").is_none_or(|indexes| indexes.as_array().is_some_and(|indexes| indexes.iter().all(count)))
        && row.get("hookAdditionalContext").is_none_or(|context| context.as_array().is_some_and(|context| context.iter().all(Value::is_string)))
        && row.get("preventedContinuation").is_some_and(Value::is_boolean)
        && row.get("stopReason").is_none_or(Value::is_string)
        && (row.get("hookLabel").is_none() || label.is_some())
        && row.get("totalDurationMs").is_none_or(finite);
    let mut shape = Map::new();
    if valid {
        for key in STOP_HOOK_FIELDS {
            if let Some(value) = row.get(key) {
                shape.insert(key.into(), value.clone());
            }
        }
        return shape;
    }
    let infos = passing(row.get("hookInfos"), hook_info);
    let hook_count = row.get("hookCount").filter(|value| whole(value)).cloned().unwrap_or_else(|| json!(infos.as_array().map_or(0, Vec::len)));
    shape.insert("hookCount".into(), hook_count);
    shape.insert("hookInfos".into(), infos);
    shape.insert("hookErrors".into(), passing(row.get("hookErrors"), Value::is_string));
    if row.get("failedHookErrorIndexes").is_some_and(Value::is_array) {
        shape.insert("failedHookErrorIndexes".into(), passing(row.get("failedHookErrorIndexes"), whole));
    }
    if row.get("hookAdditionalContext").is_some_and(Value::is_array) {
        shape.insert("hookAdditionalContext".into(), passing(row.get("hookAdditionalContext"), Value::is_string));
    }
    shape.insert("preventedContinuation".into(), json!(row.get("preventedContinuation").and_then(Value::as_bool).unwrap_or(false)));
    if let Some(reason) = row.get("stopReason").filter(|reason| reason.is_string()) {
        shape.insert("stopReason".into(), reason.clone());
    }
    if let Some(label) = label {
        shape.insert("hookLabel".into(), label.clone());
    }
    if let Some(total) = row.get("totalDurationMs").filter(|total| total.is_number()) {
        shape.insert("totalDurationMs".into(), total.clone());
    }
    shape
}

fn stop_hook_edits(row: &Map<String, Value>) -> Vec<Edit> {
    let shape = stop_hook_shape(row);
    STOP_HOOK_FIELDS
        .iter()
        .filter_map(|key| {
            let written = row.get(*key);
            let Some(wanted) = shape.get(*key) else { return written.map(|_| Edit::Remove(*key)) };
            match written {
                None if matches!(*key, "hookInfos" | "hookErrors") => Some(Edit::Set(*key, wanted.clone())),
                None => None,
                Some(written) if written == wanted => None,
                Some(_) => Some(Edit::Set(*key, wanted.clone())),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admit_all(rows: &mut Vec<Value>) -> (Vec<Value>, Counts) {
        let mut repair = RowRepair::default();
        let kept = rows.drain(..).filter_map(|mut row| repair.admit(&mut row).then_some(row)).collect();
        (kept, repair.counts)
    }

    #[test]
    fn damaged_conversation_rows_are_repaired_or_dropped_and_their_children_relinked() {
        let mut rows = vec![
            json!({"type": "user", "uuid": "a", "parentUuid": null, "message": {"role": "user", "content": "hi"}}),
            json!({"type": "assistant", "uuid": "b", "parentUuid": "a", "message": {"role": "assistant", "content": "plain"}}),
            json!({"type": "user", "uuid": "c", "parentUuid": "b", "message": "not an object"}),
            json!({"type": "assistant", "uuid": "d", "parentUuid": "c", "message": {"content": "   "}}),
            json!({"type": "assistant", "uuid": "e", "parentUuid": "d", "message": {"content": [{"type": "text", "text": "ok"}, 7, {"text": "no type"}]}}),
            json!({"type": "user", "uuid": "f", "parentUuid": "e", "message": {"content": [3]}}),
            json!({"type": "assistant", "uuid": "g", "parentUuid": "f", "message": {"content": [{"type": "text", "text": "after"}]}}),
        ];
        let (kept, counts) = admit_all(&mut rows);
        let uuids: Vec<&str> = kept.iter().map(|row| row["uuid"].as_str().unwrap()).collect();
        assert_eq!(uuids, ["a", "b", "e", "g"]);
        assert_eq!(kept[1]["message"]["content"], json!([{"type": "text", "text": "plain"}]));
        assert_eq!(kept[2]["message"]["content"], json!([{"type": "text", "text": "ok"}]));
        assert_eq!(kept[2]["parentUuid"], json!("b"));
        assert_eq!(kept[3]["parentUuid"], json!("e"));
        assert_eq!((counts.dropped_rows, counts.cleaned_rows, counts.wrapped_rows, counts.dropped_blocks), (3, 1, 1, 2));
        assert_eq!(
            summary("transcript load", &counts),
            "transcript load: removed 2 malformed content blocks from 1 row, wrapped the string content of 1 assistant row in a text block, dropped 3 unreadable rows"
        );
    }

    #[test]
    fn system_rows_get_the_fields_this_build_writes() {
        let mut rows = vec![
            json!({"type": "system", "subtype": "turn_duration", "uuid": "t", "durationMs": "slow", "messageCount": -1}),
            json!({"type": "system", "subtype": "stop_hook_summary", "uuid": "s", "hookCount": 1, "hookInfos": [{"command": "x"}, 4], "preventedContinuation": "no"}),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "c", "content": 5, "compactMetadata": {"trigger": "later", "preTokens": 10}}),
            json!({"type": "system", "subtype": "local_command", "uuid": "l", "content": "<x/>"}),
        ];
        let (kept, counts) = admit_all(&mut rows);
        assert_eq!(kept[0], json!({"type": "system", "subtype": "turn_duration", "uuid": "t", "durationMs": 0}));
        assert_eq!(kept[1]["hookInfos"], json!([{"command": "x"}]));
        assert_eq!(kept[1]["hookErrors"], json!([]));
        assert_eq!(kept[1]["preventedContinuation"], json!(false));
        assert_eq!(kept[2]["content"], json!(""));
        assert_eq!(kept[2]["compactMetadata"], json!({"trigger": "auto", "preTokens": 10}));
        assert_eq!(kept[3], rows_local());
        assert_eq!((counts.stop_hook_summaries_repaired, counts.other_system_rows_repaired), (1, 2));
        assert_eq!(
            summary("transcript load", &counts),
            "transcript load: repaired the fields of 1 stop hook summary not in the shape this build writes, repaired malformed fields on 2 system rows (not stop hook summaries)"
        );
    }

    fn rows_local() -> Value {
        json!({"type": "system", "subtype": "local_command", "uuid": "l", "content": "<x/>"})
    }
}
