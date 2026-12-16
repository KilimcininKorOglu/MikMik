use crate::util::string_enum;
use indexmap::IndexMap;
use serde_json::{Map, Value};

pub const MAX_ID: u64 = 1_000_000;

const CARRIED: &str = "carried by the marker";

const UPDATED_PREFIX: &str = "Updated task #";

const TASK_CREATE: &str = "TaskCreate";
const TASK_UPDATE: &str = "TaskUpdate";

pub fn numeric_id(id: &str) -> Option<u64> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse::<u64>().ok().filter(|value| *value <= MAX_ID)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub id: String,
    pub subject: String,
    pub description: String,
    pub active_form: String,
    pub owner: Option<String>,
    pub status: String,
    pub blocks: Vec<String>,
    pub blocked_by: Vec<String>,
    pub metadata: Option<Map<String, Value>>,
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Carried {
        None = "none",
        Malformed = "malformed",
        Used = "used",
        HighestIdOnly = "highest_id_only",
        DroppedOnRestart = "dropped_on_restart",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rebuilt {
    pub tasks: Vec<Task>,
    pub highest_id: u64,
    pub older_tasks: usize,
    pub carried_tasks: usize,
    pub carried: Carried,
}

#[derive(Clone, Debug)]
struct MarkerTask {
    id: String,
    subject: String,
    description: Option<String>,
    active_form: Option<String>,
    status: String,
    owner: Option<String>,
    blocks: Vec<String>,
    blocked_by: Vec<String>,
    metadata: Option<Map<String, Value>>,
}

enum Fate {
    None,
    Malformed,
    HighestIdOnly(u64),
    Used { tasks: Vec<MarkerTask>, highest_id: u64, boundary: usize, kept: std::collections::HashSet<String> },
}

impl Fate {
    fn carried(&self) -> Carried {
        match self {
            Fate::None => Carried::None,
            Fate::Malformed => Carried::Malformed,
            Fate::HighestIdOnly(_) => Carried::HighestIdOnly,
            Fate::Used { .. } => Carried::Used,
        }
    }
}

fn is_boundary(row: &Value) -> bool {
    row.get("type").and_then(Value::as_str) == Some("system")
        && row.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
}

fn row_uuid(row: &Value) -> String {
    row.get("uuid").and_then(Value::as_str).map(str::to_lowercase).unwrap_or_default()
}

fn kept_uuids(row: &Value) -> Option<Vec<String>> {
    let Some(preserved) = row.pointer("/compactMetadata/preservedMessages") else {
        return Some(Vec::new());
    };
    let object = preserved.as_object()?;
    let strings = |key: &str| -> Option<Vec<String>> {
        match object.get(key) {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_lowercase)).collect(),
            Some(_) => None,
        }
    };
    object.get("uuids")?;
    let mut out = strings("uuids")?;
    out.extend(strings("allUuids")?);
    Some(out)
}

fn valid_status(status: &str) -> bool {
    matches!(status, "pending" | "in_progress" | "completed")
}

fn parse_marker_list(list: &Value) -> Option<(Option<Vec<MarkerTask>>, u64)> {
    let object = list.as_object()?;
    let highest = object.get("highestId")?.as_u64().filter(|value| *value <= MAX_ID)?;
    let tasks = match object.get("tasks") {
        None => None,
        Some(Value::Array(items)) => {
            let mut tasks = Vec::with_capacity(items.len());
            for item in items {
                let task = item.as_object()?;
                let text = |key: &str| -> Option<Option<String>> {
                    match task.get(key) {
                        None => Some(None),
                        Some(Value::String(text)) => Some(Some(text.clone())),
                        Some(_) => None,
                    }
                };
                let list = |key: &str| -> Option<Vec<String>> {
                    match task.get(key) {
                        None => Some(Vec::new()),
                        Some(Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_string)).collect(),
                        Some(_) => None,
                    }
                };
                let id = task.get("id")?.as_str()?.to_string();
                if id.starts_with('0') || numeric_id(&id).is_none() {
                    return None;
                }
                let status = task.get("status")?.as_str()?.to_string();
                if !valid_status(&status) {
                    return None;
                }
                let metadata = match task.get("metadata") {
                    None => None,
                    Some(Value::Object(map)) => Some(map.clone()),
                    Some(_) => return None,
                };
                tasks.push(MarkerTask {
                    id,
                    subject: task.get("subject")?.as_str()?.to_string(),
                    description: text("description")?,
                    active_form: text("activeForm")?,
                    status,
                    owner: text("owner")?,
                    blocks: list("blocks")?,
                    blocked_by: list("blockedBy")?,
                    metadata,
                });
            }
            let unique: std::collections::HashSet<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
            if unique.len() != tasks.len() {
                return None;
            }
            Some(tasks)
        }
        Some(_) => return None,
    };
    Some((tasks, highest))
}

fn marker_fate(rows: &[Value]) -> Fate {
    let mut kept = std::collections::HashSet::new();
    let mut all_readable = true;
    let mut any_list = false;
    for row in rows.iter().filter(|row| is_boundary(row)) {
        any_list |= row.pointer("/compactMetadata/preCompactTaskList").is_some();
        match kept_uuids(row) {
            Some(uuids) => kept.extend(uuids),
            None => all_readable = false,
        }
    }
    let newest = rows.iter().rposition(|row| is_boundary(row) && !kept.contains(&row_uuid(row)));
    let Some(index) = newest else {
        return if any_list { Fate::Malformed } else { Fate::None };
    };
    let marker = &rows[index];
    let Some(list) = marker.pointer("/compactMetadata/preCompactTaskList") else {
        return Fate::None;
    };
    let parsed = parse_marker_list(list);
    let own_kept = kept_uuids(marker);
    let (Some((tasks, highest)), Some(own_kept), true) = (parsed.clone(), own_kept, all_readable) else {
        crate::skills::debug_log_line(&format!(
            "[Tasks] rebuild: {} is malformed; the marker's task list is ignored and the list is rebuilt from the task calls alone",
            if parsed.is_some() { "a compaction marker's list of kept rows" } else { "the compaction marker's task list" }
        ));
        return Fate::Malformed;
    };
    let Some(tasks) = tasks else {
        return Fate::HighestIdOnly(highest);
    };
    let highest_id = tasks.iter().filter_map(|task| numeric_id(&task.id)).fold(highest, u64::max);
    Fate::Used { tasks, highest_id, boundary: index, kept: own_kept.into_iter().collect() }
}

#[derive(Clone, Debug, Default)]
struct Named {
    subject: Option<String>,
    description: Option<String>,
    active_form: Option<String>,
    status: Option<String>,
    owner: Option<String>,
    metadata: Option<Map<String, Value>>,
    add_blocks: Vec<String>,
    add_blocked_by: Vec<String>,
}

fn named(input: &Value) -> Named {
    let text = |key: &str| input.get(key).and_then(Value::as_str).map(str::to_string);
    let list = |key: &str| {
        input.get(key).and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
    };
    Named {
        subject: text("subject"),
        description: text("description"),
        active_form: text("activeForm"),
        status: text("status"),
        owner: text("owner"),
        metadata: input.get("metadata").and_then(Value::as_object).cloned(),
        add_blocks: list("addBlocks"),
        add_blocked_by: list("addBlockedBy"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Create,
    Update,
}

#[derive(Clone, Debug)]
struct Call {
    kind: Kind,
    task_id: String,
    use_id: String,
    input: Value,
    named: Named,
    result_text: String,
    result_is_error: bool,
    response: String,
    asked_earlier: bool,
    answered_earlier: bool,
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| (block.get("type").and_then(Value::as_str) == Some("text")).then(|| block.get("text").and_then(Value::as_str)).flatten())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn created_id(text: &str) -> Option<String> {
    let rest = text.strip_prefix("Task #")?;
    let end = rest.find(char::is_whitespace)?;
    let id = &rest[..end];
    (!id.is_empty() && rest[end..].starts_with(" created successfully")).then(|| id.to_string())
}

fn task_calls(rows: &[Value], older: &dyn Fn(&Value, usize) -> bool) -> Vec<Call> {
    struct Asked {
        name: String,
        input: Value,
        response: String,
        asked_earlier: bool,
    }
    let mut asked: IndexMap<String, Asked> = IndexMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let response = row
            .pointer("/message/id")
            .and_then(Value::as_str)
            .or_else(|| row.get("uuid").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| format!("row {index}"));
        for block in row.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let name = block.get("name").and_then(Value::as_str).unwrap_or_default();
            if name != TASK_CREATE && name != TASK_UPDATE {
                continue;
            }
            let Some(id) = block.get("id").and_then(Value::as_str) else { continue };
            asked.insert(id.to_string(), Asked {
                name: name.to_string(),
                input: block.get("input").cloned().unwrap_or(Value::Null),
                response: response.clone(),
                asked_earlier: older(row, index),
            });
        }
    }
    let mut calls = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if row.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else { continue };
            let Some(call) = asked.shift_remove(id) else { continue };
            let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
            if is_error {
                continue;
            }
            let text = result_text(block.get("content").unwrap_or(&Value::Null));
            let (kind, task_id) = if call.name == TASK_CREATE {
                match created_id(&text) {
                    Some(task_id) => (Kind::Create, task_id),
                    None => continue,
                }
            } else if text.starts_with(UPDATED_PREFIX) {
                (Kind::Update, call.input.get("taskId").and_then(Value::as_str).unwrap_or_default().to_string())
            } else {
                continue;
            };
            calls.push(Call {
                kind,
                task_id,
                use_id: id.to_string(),
                named: named(&call.input),
                input: call.input,
                result_text: text,
                result_is_error: is_error,
                response: call.response,
                asked_earlier: call.asked_earlier,
                answered_earlier: older(row, index),
            });
        }
    }
    calls
}

#[derive(Default)]
struct Highest {
    by_response: IndexMap<String, u64>,
    leader: Option<String>,
    highest: Option<u64>,
    runner_up: Option<u64>,
}

impl Highest {
    fn add(&mut self, response: &str, id: u64) {
        if self.by_response.get(response).is_some_and(|seen| id <= *seen) {
            return;
        }
        self.by_response.insert(response.to_string(), id);
        if self.highest.is_none_or(|highest| id > highest) {
            if self.leader.as_deref() != Some(response) {
                self.runner_up = self.highest;
            }
            self.leader = Some(response.to_string());
            self.highest = Some(id);
        } else {
            self.runner_up = Some(self.runner_up.map_or(id, |runner_up| runner_up.max(id)));
        }
    }

    fn by_others_than(&self, response: &str) -> Option<u64> {
        if self.leader.as_deref() == Some(response) { self.runner_up } else { self.highest }
    }

    fn keep_only(&mut self, response: &str) {
        let kept = self.by_response.get(response).copied();
        *self = Highest::default();
        if let Some(id) = kept {
            self.add(response, id);
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    content: String,
    active_form: String,
    status: String,
}

#[derive(Clone, Debug, Default)]
struct Details {
    description: String,
    owner: Option<String>,
    metadata: Option<Map<String, Value>>,
    blocks: Vec<String>,
    blocked_by: Vec<String>,
}

fn merge_metadata(base: Option<&Map<String, Value>>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut out = base.cloned().unwrap_or_default();
    for (key, value) in patch {
        if value.is_null() {
            out.shift_remove(key);
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

struct State {
    pending: IndexMap<String, Entry>,
    tasks: IndexMap<String, Entry>,
}

impl State {
    fn observe_use(&mut self, call: &Call) {
        match call.kind {
            Kind::Create => {
                let Some(subject) = call.input.get("subject").and_then(Value::as_str) else { return };
                let active = match call.input.get("activeForm") {
                    None => subject.to_string(),
                    Some(Value::String(text)) => text.clone(),
                    Some(_) => return,
                };
                self.pending.insert(call.use_id.clone(), Entry { content: subject.to_string(), active_form: active, status: "pending".into() });
            }
            Kind::Update => {
                let input = &call.input;
                let Some(task_id) = input.get("taskId").and_then(Value::as_str) else { return };
                let optional = |key: &str| -> Result<Option<String>, ()> {
                    match input.get(key) {
                        None => Ok(None),
                        Some(Value::String(text)) => Ok(Some(text.clone())),
                        Some(_) => Err(()),
                    }
                };
                let (Ok(status), Ok(subject), Ok(active)) = (optional("status"), optional("subject"), optional("activeForm")) else { return };
                if status.as_deref().is_some_and(|status| !valid_status(status) && status != "deleted") {
                    return;
                }
                if status.as_deref() == Some("deleted") {
                    self.tasks.shift_remove(task_id);
                    return;
                }
                let existing = self.tasks.get(task_id).cloned();
                let entry = Entry {
                    content: subject.clone().or_else(|| existing.as_ref().map(|entry| entry.content.clone())).unwrap_or_else(|| task_id.to_string()),
                    active_form: active
                        .or_else(|| existing.as_ref().map(|entry| entry.active_form.clone()))
                        .or(subject)
                        .unwrap_or_else(|| task_id.to_string()),
                    status: status.or_else(|| existing.as_ref().map(|entry| entry.status.clone())).unwrap_or_else(|| "pending".into()),
                };
                self.tasks.insert(task_id.to_string(), entry);
            }
        }
    }

    fn observe_result(&mut self, call: &Call) {
        let Some(pending) = self.pending.get(&call.use_id).cloned() else { return };
        if call.result_is_error {
            self.pending.shift_remove(&call.use_id);
            return;
        }
        let Some(id) = created_id(&call.result_text) else { return };
        self.pending.shift_remove(&call.use_id);
        if !self.tasks.contains_key(&id) {
            self.tasks.insert(id, pending);
        }
    }
}

fn replay(rows: &[Value], fate: &Fate) -> Rebuilt {
    let mut state = State { pending: IndexMap::new(), tasks: IndexMap::new() };
    let mut owner: IndexMap<String, Option<String>> = IndexMap::new();
    let mut highest = Highest::default();
    let mut current: Option<String> = None;
    let mut current_ids: Vec<String> = Vec::new();
    let mut details: IndexMap<String, Details> = IndexMap::new();
    let mut highest_id = match fate {
        Fate::Used { highest_id, .. } => *highest_id,
        Fate::HighestIdOnly(highest_id) => *highest_id,
        _ => 0,
    };
    let carried_highest = match fate {
        Fate::Used { highest_id, .. } => *highest_id,
        _ => 0,
    };
    let used = matches!(fate, Fate::Used { .. });
    if let Fate::Used { tasks, .. } = fate {
        for task in tasks {
            state.tasks.insert(task.id.clone(), Entry {
                content: task.subject.clone(),
                active_form: task.active_form.clone().unwrap_or_else(|| task.subject.clone()),
                status: task.status.clone(),
            });
            owner.insert(task.id.clone(), Some(CARRIED.to_string()));
            details.insert(task.id.clone(), Details {
                description: task.description.clone().unwrap_or_default(),
                owner: task.owner.clone(),
                metadata: task.metadata.clone(),
                blocks: task.blocks.clone(),
                blocked_by: task.blocked_by.clone(),
            });
        }
    }
    let older: Box<dyn Fn(&Value, usize) -> bool> = match fate {
        Fate::Used { boundary, kept, .. } => {
            let boundary = *boundary;
            let kept = kept.clone();
            Box::new(move |row: &Value, index: usize| index < boundary || kept.contains(&row_uuid(row)))
        }
        _ => Box::new(|_: &Value, _: usize| false),
    };
    let link = |state: &State, details: &mut IndexMap<String, Details>, from: &str, to: &str| {
        if !(state.tasks.contains_key(from) && state.tasks.contains_key(to) && details.contains_key(from) && details.contains_key(to)) {
            return;
        }
        if let Some(entry) = details.get_mut(from) {
            if !entry.blocks.iter().any(|id| id == to) {
                entry.blocks.push(to.to_string());
            }
        }
        if let Some(entry) = details.get_mut(to) {
            if !entry.blocked_by.iter().any(|id| id == from) {
                entry.blocked_by.push(from.to_string());
            }
        }
    };
    for call in task_calls(rows, older.as_ref()) {
        let number = numeric_id(&call.task_id);
        highest_id = highest_id.max(number.unwrap_or(0));
        if call.answered_earlier {
            continue;
        }
        if call.kind == Kind::Update {
            state.observe_use(&call);
            if !owner.contains_key(&call.task_id) {
                owner.insert(call.task_id.clone(), None);
                current_ids.push(call.task_id.clone());
            }
            let mut entry = details.get(&call.task_id).cloned().unwrap_or_default();
            if let Some(description) = &call.named.description {
                entry.description = description.clone();
            }
            if let Some(task_owner) = &call.named.owner {
                entry.owner = Some(task_owner.clone());
            }
            if let Some(patch) = &call.named.metadata {
                entry.metadata = Some(merge_metadata(entry.metadata.as_ref(), patch));
            }
            details.insert(call.task_id.clone(), entry);
            for to in &call.named.add_blocks {
                link(&state, &mut details, &call.task_id, to);
            }
            for from in &call.named.add_blocked_by {
                link(&state, &mut details, from, &call.task_id);
            }
            continue;
        }
        if call.asked_earlier
            && owner.get(&call.task_id).and_then(Option::as_deref) == Some(CARRIED)
            && state.tasks.get(&call.task_id).map(|entry| entry.content.as_str()) == call.named.subject.as_deref()
        {
            continue;
        }
        if let Some(number) = number {
            let restarted = (used && number <= carried_highest) || highest.by_others_than(&call.response).is_some_and(|others| number <= others);
            if restarted {
                if used {
                    crate::skills::debug_log_line(&format!(
                        "[Tasks] rebuild: a create after the compaction marker got id {}, no higher than one already given out, so the id counter restarted; dropping the marker's list (highest id {carried_highest})",
                        call.task_id
                    ));
                    return Rebuilt { tasks: Vec::new(), highest_id: carried_highest, older_tasks: 0, carried_tasks: 0, carried: Carried::DroppedOnRestart };
                }
                let candidates: Vec<String> = if current.as_deref() == Some(call.response.as_str()) {
                    current_ids.clone()
                } else {
                    owner.keys().cloned().collect()
                };
                for id in candidates {
                    if owner.get(&id).and_then(Option::as_deref) != Some(call.response.as_str()) {
                        owner.shift_remove(&id);
                        state.tasks.shift_remove(&id);
                        details.shift_remove(&id);
                    }
                }
                highest.keep_only(&call.response);
                current = Some(call.response.clone());
                current_ids.clear();
            }
        }
        if owner.get(&call.task_id).is_none_or(Option::is_none) {
            state.tasks.shift_remove(&call.task_id);
        }
        state.observe_use(&call);
        state.observe_result(&call);
        owner.insert(call.task_id.clone(), Some(call.response.clone()));
        current_ids.push(call.task_id.clone());
        if let Some(number) = number {
            if call.response != CARRIED {
                highest.add(&call.response, number);
            }
        }
        details.insert(call.task_id.clone(), Details {
            description: call.named.description.clone().unwrap_or_default(),
            owner: None,
            metadata: call.named.metadata.clone(),
            blocks: Vec::new(),
            blocked_by: Vec::new(),
        });
    }
    let mut tasks = Vec::new();
    for (id, entry) in &state.tasks {
        if owner.get(id).is_none_or(Option::is_none) || numeric_id(id).is_none() {
            continue;
        }
        let detail = details.get(id).cloned().unwrap_or_default();
        tasks.push(Task {
            id: id.clone(),
            subject: entry.content.clone(),
            description: detail.description,
            active_form: entry.active_form.clone(),
            owner: detail.owner,
            status: entry.status.clone(),
            blocks: detail.blocks,
            blocked_by: detail.blocked_by,
            metadata: detail.metadata,
        });
    }
    // A link stands only where both ends name each other.
    let snapshot: Vec<(String, Vec<String>, Vec<String>)> =
        tasks.iter().map(|task| (task.id.clone(), task.blocks.clone(), task.blocked_by.clone())).collect();
    let find = |id: &str| snapshot.iter().find(|(task, _, _)| task == id);
    for task in tasks.iter_mut() {
        let id = task.id.clone();
        task.blocks.retain(|other| find(other).is_some_and(|(_, _, blocked_by)| blocked_by.contains(&id)));
    }
    let snapshot: Vec<(String, Vec<String>)> = tasks.iter().map(|task| (task.id.clone(), task.blocks.clone())).collect();
    for task in tasks.iter_mut() {
        let id = task.id.clone();
        task.blocked_by.retain(|other| snapshot.iter().any(|(task, blocks)| task == other && blocks.contains(&id)));
    }
    for id in state.tasks.keys() {
        highest_id = highest_id.max(numeric_id(id).unwrap_or(0));
    }
    Rebuilt {
        older_tasks: state.tasks.len() - tasks.len(),
        carried_tasks: match fate {
            Fate::Used { tasks, .. } => tasks.len(),
            _ => 0,
        },
        tasks,
        highest_id,
        carried: fate.carried(),
    }
}

pub(crate) fn is_resume_row(row: &Value) -> bool {
    match row.get("type").and_then(Value::as_str) {
        Some("user") => row.get("toolUseResult").is_some_and(|value| !value.is_null()),
        _ => !is_boundary(row) || row.pointer("/compactMetadata/durationMs").is_some_and(|value| !value.is_null()),
    }
}

pub fn rebuild(rows: &[Value]) -> Rebuilt {
    let fate = marker_fate(rows);
    let first = replay(rows, &fate);
    if first.carried != Carried::DroppedOnRestart {
        return first;
    }
    let again = replay(rows, &Fate::None);
    Rebuilt { highest_id: again.highest_id.max(first.highest_id), carried: Carried::DroppedOnRestart, ..again }
}

pub(crate) struct RestorePlan {
    pub list: Rebuilt,
    pub restore_empty: bool,
    pub reserve_existing_ids: bool,
}

pub(crate) fn restore_plan(mut rows: Vec<Value>, worker: &Value, self_hosted: bool, rollout: bool) -> Option<RestorePlan> {
    if !worker.is_object() || worker.get("readFailed") == Some(&Value::Bool(true)) {
        return None;
    }
    let request = worker.pointer("/worker/external_metadata/task_list_restore").and_then(Value::as_object);
    if request.is_none() && !self_hosted && !rollout {
        return None;
    }
    let floor = request.map_or(0, |value| {
        ["highest_id", "count"].into_iter().filter_map(|key| value.get(key)?.as_u64())
            .filter(|id| *id <= MAX_ID).max().unwrap_or(0)
    });
    if request.is_none() {
        rows.retain(is_resume_row);
    }
    let mut list = rebuild(&rows);
    let incomplete = list.highest_id == 0 || list.highest_id < floor || list.older_tasks != 0;
    let has_boundary = rows.iter().any(is_boundary);
    // A request may reserve ids in an existing store. It does not authorize
    // reconstructing a missing list from insufficient, uncompacted history.
    let restore_empty = request.is_none() || !incomplete || has_boundary;
    list.highest_id = list.highest_id.max(floor);
    (list.highest_id != 0).then_some(RestorePlan { list, restore_empty, reserve_existing_ids: self_hosted || request.is_some() })
}

impl Task {
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), Value::String(self.id.clone()));
        map.insert("subject".into(), Value::String(self.subject.clone()));
        map.insert("description".into(), Value::String(self.description.clone()));
        map.insert("activeForm".into(), Value::String(self.active_form.clone()));
        if let Some(owner) = &self.owner {
            map.insert("owner".into(), Value::String(owner.clone()));
        }
        map.insert("status".into(), Value::String(self.status.clone()));
        map.insert("blocks".into(), Value::Array(self.blocks.iter().cloned().map(Value::String).collect()));
        map.insert("blockedBy".into(), Value::Array(self.blocked_by.iter().cloned().map(Value::String).collect()));
        if let Some(metadata) = &self.metadata {
            map.insert("metadata".into(), Value::Object(metadata.clone()));
        }
        Value::Object(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create(response: &str, use_id: &str, subject: &str) -> Value {
        json!({"type": "assistant", "uuid": format!("a-{use_id}"), "message": {"id": response, "content": [
            {"type": "tool_use", "id": use_id, "name": TASK_CREATE, "input": {"subject": subject, "description": format!("{subject} desc")}}
        ]}})
    }

    fn created(use_id: &str, task_id: &str) -> Value {
        json!({"type": "user", "uuid": format!("r-{use_id}"), "toolUseResult": {}, "message": {"content": [
            {"type": "tool_result", "tool_use_id": use_id, "content": format!("Task #{task_id} created successfully: x")}
        ]}})
    }

    fn update(response: &str, use_id: &str, input: Value) -> Value {
        json!({"type": "assistant", "uuid": format!("a-{use_id}"), "message": {"id": response, "content": [
            {"type": "tool_use", "id": use_id, "name": TASK_UPDATE, "input": input}
        ]}})
    }

    fn updated(use_id: &str, task_id: &str) -> Value {
        json!({"type": "user", "uuid": format!("r-{use_id}"), "toolUseResult": {}, "message": {"content": [
            {"type": "tool_result", "tool_use_id": use_id, "content": format!("Updated task #{task_id} status")}
        ]}})
    }

    #[test]
    fn creates_and_updates_replay_into_a_list() {
        let rows = vec![
            create("m1", "t1", "One"),
            created("t1", "1"),
            create("m2", "t2", "Two"),
            created("t2", "2"),
            update("m3", "t3", json!({"taskId": "1", "status": "completed"})),
            updated("t3", "1"),
        ];
        let rebuilt = rebuild(&rows);
        assert_eq!(rebuilt.carried, Carried::None);
        assert_eq!(rebuilt.highest_id, 2);
        let ids: Vec<(&str, &str)> = rebuilt.tasks.iter().map(|task| (task.id.as_str(), task.status.as_str())).collect();
        assert_eq!(ids, [("1", "completed"), ("2", "pending")]);
        assert_eq!(rebuilt.tasks[1].description, "Two desc");
    }

    #[test]
    fn a_restarted_counter_drops_the_earlier_responses_tasks() {
        let rows = vec![
            create("m1", "t1", "One"),
            created("t1", "1"),
            create("m2", "t2", "Again"),
            created("t2", "1"),
        ];
        let rebuilt = rebuild(&rows);
        assert_eq!(rebuilt.tasks.len(), 1);
        assert_eq!(rebuilt.tasks[0].subject, "Again");
    }

    #[test]
    fn a_marker_list_is_the_starting_point_and_a_low_id_drops_it() {
        let marker = json!({"type": "system", "subtype": "compact_boundary", "uuid": "b1", "compactMetadata": {
            "durationMs": 5,
            "preCompactTaskList": {"tasks": [{"id": "3", "subject": "Kept", "status": "in_progress"}], "highestId": 3}
        }});
        let rows = vec![marker.clone(), create("m1", "t1", "Four"), created("t1", "4")];
        let rebuilt = rebuild(&rows);
        assert_eq!(rebuilt.carried, Carried::Used);
        assert_eq!(rebuilt.carried_tasks, 1);
        let subjects: Vec<&str> = rebuilt.tasks.iter().map(|task| task.subject.as_str()).collect();
        assert_eq!(subjects, ["Kept", "Four"]);
        assert_eq!(rebuilt.highest_id, 4);

        let restarted = vec![marker, create("m1", "t1", "Low"), created("t1", "2")];
        let rebuilt = rebuild(&restarted);
        assert_eq!(rebuilt.carried, Carried::DroppedOnRestart);
        assert_eq!(rebuilt.tasks.iter().map(|task| task.subject.as_str()).collect::<Vec<_>>(), ["Low"]);
        assert_eq!(rebuilt.highest_id, 3);
    }

    #[test]
    fn a_malformed_marker_list_is_ignored() {
        let marker = json!({"type": "system", "subtype": "compact_boundary", "uuid": "b1", "compactMetadata": {
            "preCompactTaskList": {"tasks": [{"id": "01", "subject": "Bad", "status": "pending"}], "highestId": 1}
        }});
        assert_eq!(rebuild(&[marker]).carried, Carried::Malformed);
    }

    #[test]
    fn rows_for_rebuild_skip_prompts_and_replayed_markers() {
        let rows = vec![
            json!({"type": "user", "message": {"content": "hi"}}),
            json!({"type": "user", "toolUseResult": {}, "message": {"content": []}}),
            json!({"type": "system", "subtype": "compact_boundary", "compactMetadata": {}}),
            json!({"type": "system", "subtype": "compact_boundary", "compactMetadata": {"durationMs": 1}}),
        ];
        let kept: Vec<_> = rows.iter().filter(|row| is_resume_row(row)).collect();
        assert_eq!(kept, [&rows[1], &rows[3]]);
    }
}
