use crate::env_registry::Getter;
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub(crate) const COMPACT_MIN_FILE_BYTES: u64 = 5_242_880;
pub(crate) const BACKSTOP_BYTES: u64 = 20_971_520;
const BACKSTOP_CEILING: u64 = 8 * BACKSTOP_BYTES;
const LOW_YIELD_SHARE: f64 = 0.1;
const KEEP_LOW_YIELD_SHARE: f64 = 0.5;
const SAMPLE_BYTES: u64 = 4096;
const STAGE_FLUSH_BYTES: usize = 65_536;
const DISK_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
const LEDGER_ARTIFACTS: usize = 64;
const SAVED_AT_SKEW_MS: f64 = 300_000.0;
const LEDGER: &str = "artifact-autoreact-ledger";
const OLD_FILE_FOLDER: &str = "before-cleanup";
const LEDGER_OPENING: &[u8] = br#"{"type":"artifact-autoreact-ledger""#;
const NAMED_LEDGER_OPENING: &[u8] = br#"{"type":"artifact-autoreact-ledger","v":1,"sessionId":""#;

static BOUNDARY_MARKER: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new(r#""compact_boundary""#).expect("static pattern"));
static SUPERSEDED_MARKERS: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r#""(?:attribution-snapshot|artifact-autoreact-ledger)""#).expect("static pattern")
});
static MODEL_NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[^\p{Cc}\p{Cf}]+$").expect("static pattern"));
static UUID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").expect("static pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalGc {
    Off,
    On,
    Keep,
}

impl LocalGc {
    fn read(get: Getter<'_>) -> LocalGc {
        match crate::env_registry::env_tri_or_in(get, "CLAUDE_CODE_TRANSCRIPT_LOCAL_GC") {
            Some(Ok(true)) => LocalGc::On,
            Some(Err(_)) => LocalGc::Keep,
            _ => LocalGc::Off,
        }
    }

    pub(crate) fn enabled(self) -> bool {
        self != LocalGc::Off
    }

    fn keep(self) -> bool {
        self == LocalGc::Keep
    }
}

pub(crate) fn launch_gate(non_interactive: bool, sdk_url: bool, get: Getter<'_>) -> LocalGc {
    if !non_interactive || sdk_url || crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE") {
        return LocalGc::Off;
    }
    LocalGc::read(get)
}

pub(crate) fn sdk_resume_gate(get: Getter<'_>) -> LocalGc {
    LocalGc::read(get)
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_GATE: std::cell::Cell<Option<LocalGc>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn session_gate(resumed: bool) -> LocalGc {
    #[cfg(test)]
    if let Some(gate) = TEST_GATE.with(std::cell::Cell::get) {
        return gate;
    }
    let get: Getter<'_> = &|name| crate::runtime_env::var(name).ok();
    if crate::tools::sdk_host() {
        return if resumed { sdk_resume_gate(get) } else { LocalGc::Off };
    }
    launch_gate(crate::builtin_agents::print_mode(), false, get)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Host {
    remote: bool,
    disk_sync: bool,
}

impl Host {
    pub(crate) fn current() -> Host {
        Host::read(&|name| crate::runtime_env::var(name).ok())
    }

    fn read(get: Getter<'_>) -> Host {
        let remote = crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE");
        let kind = crate::env_registry::env_str_in(get, "CLAUDE_CODE_ENVIRONMENT_KIND");
        let self_hosted = crate::env_registry::env_str_in(get, "CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Some("self_hosted");
        let plain = remote && kind.is_none();
        Host {
            remote: plain || (remote && kind.as_deref() == Some("byoc")),
            disk_sync: (plain || (remote && kind.as_deref() == Some("anthropic_cloud"))) && !self_hosted,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Tracker {
    bytes_since_compact: u64,
    backstop: u64,
    awaiting_summary: bool,
    requested: bool,
}

impl Default for Tracker {
    fn default() -> Self {
        Tracker { bytes_since_compact: 0, backstop: BACKSTOP_BYTES, awaiting_summary: false, requested: false }
    }
}

impl Tracker {
    pub(crate) fn note_appended(&mut self, bytes: usize) {
        self.bytes_since_compact += bytes as u64;
    }

    pub(crate) fn note_row(&mut self, row: &Value) -> bool {
        if is_boundary(Some(row)) {
            self.awaiting_summary = true;
            self.backstop = BACKSTOP_BYTES;
            return false;
        }
        if self.awaiting_summary && matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant")) {
            self.awaiting_summary = false;
            return true;
        }
        false
    }

    pub(crate) fn request(&mut self) {
        self.requested = true;
    }

    pub(crate) fn take_request(&mut self) -> bool {
        std::mem::take(&mut self.requested)
    }

    pub(crate) fn take_backstop(&mut self, gate: LocalGc) -> bool {
        if !gate.enabled() || self.awaiting_summary || self.bytes_since_compact < self.backstop {
            return false;
        }
        self.bytes_since_compact = 0;
        true
    }

    fn skip_low_yield(&mut self, size: u64, reclaimable: i64, gate: LocalGc) -> bool {
        if !low_yield(size, reclaimable, gate) {
            return false;
        }
        self.record_yield(size, reclaimable, gate);
        true
    }

    fn record_yield(&mut self, size: u64, reclaimable: i64, gate: LocalGc) {
        self.bytes_since_compact = 0;
        self.backstop = if low_yield(size, reclaimable, gate) { (self.backstop * 2).min(BACKSTOP_CEILING) } else { BACKSTOP_BYTES };
    }
}

fn low_yield(size: u64, reclaimable: i64, gate: LocalGc) -> bool {
    let share = if gate.keep() { KEEP_LOW_YIELD_SHARE } else { LOW_YIELD_SHARE };
    (reclaimable as f64) < size as f64 * share
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    TooSmall,
    NoBoundary,
    LowYield,
    Rewritten,
    DiskSyncAbandoned,
    Failed(&'static str),
}

enum Failure {
    Io(std::io::Error),
    Plan(&'static str),
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Failure::Io(error)
    }
}

struct Attempt {
    staged: PathBuf,
    linking: bool,
    renaming: bool,
    renamed: bool,
    old: Option<OldFile>,
}

pub(crate) fn compact(path: &Path, gate: LocalGc, host: Host, tracker: &mut Tracker) -> Outcome {
    let mut attempt = Attempt {
        staged: PathBuf::from(format!("{}.compact.tmp.{}", path.display(), random_hex())),
        linking: false,
        renaming: false,
        renamed: false,
        old: None,
    };
    let result = rewrite(path, gate, host, tracker, &mut attempt);
    if !attempt.renamed {
        let _ = std::fs::remove_file(&attempt.staged);
        if let Some(old) = &attempt.old {
            release_old_file(path, old);
        }
    }
    match result {
        Ok(outcome) => outcome,
        Err(failure) => {
            let (code, message) = match &failure {
                Failure::Io(error) => (crate::node_path::error_code(error), error.to_string()),
                Failure::Plan(message) => ("undefined".to_string(), (*message).to_string()),
            };
            let reason = if attempt.linking {
                "old_file_link_failed"
            } else if attempt.renaming && matches!(code.as_str(), "EXDEV" | "EPERM" | "EEXIST" | "EBUSY") {
                "rename_fallback"
            } else {
                "io"
            };
            crate::skills::debug_log_at("WARN", &format!("Transcript compact failed ({code}): {message}"));
            Outcome::Failed(reason)
        }
    }
}

fn rewrite(path: &Path, gate: LocalGc, host: Host, tracker: &mut Tracker, attempt: &mut Attempt) -> Result<Outcome, Failure> {
    use crate::platform::MetadataExt;
    let before = crate::platform::stat(path)?;
    let size = before.len();
    if size < COMPACT_MIN_FILE_BYTES {
        return Ok(Outcome::TooSmall);
    }
    let ranges = sample_ranges(size);
    let samples = read_samples(path, &ranges)?;
    if samples[2].last() != Some(&b'\n') {
        return Ok(Outcome::Failed("snapshot_mid_line"));
    }
    let bound = reclaimable_upper_bound(path, size)?;
    if bound == 0 || tracker.skip_low_yield(size, bound as i64, gate) {
        return Ok(if bound == 0 { Outcome::NoBoundary } else { Outcome::LowYield });
    }
    let mut lines = Lines::open(path, size)?;
    let planned = plan(&mut lines, host.remote, now_ms())?;
    let mut short = lines.short();
    let (plan, reclaimable) = match planned {
        Planned::Skip => return Ok(Outcome::NoBoundary),
        Planned::Abort(reason) => return Ok(Outcome::Failed(reason)),
        Planned::Plan(plan, reclaimable) => (plan, reclaimable),
    };
    if tracker.skip_low_yield(size, reclaimable, gate) {
        return Ok(Outcome::LowYield);
    }
    let mut staged = {
        use crate::platform::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&attempt.staged)?
    };
    let mut written = 0u64;
    let mut chunk = String::new();
    lines = Lines::open(path, size)?;
    let mut index = 0;
    while let Some(line) = lines.next_line()? {
        for row in plan.rows(index, &line) {
            chunk.push_str(row.trim_start_matches('\0'));
            chunk.push('\n');
            if chunk.len() >= STAGE_FLUSH_BYTES {
                staged.write_all(chunk.as_bytes())?;
                written += chunk.len() as u64;
                chunk.clear();
            }
        }
        index += 1;
    }
    short |= lines.short();
    drop(lines);
    staged.write_all(chunk.as_bytes())?;
    written += chunk.len() as u64;
    if gate.keep() {
        attempt.linking = true;
        attempt.old = Some(keep_old_file(path)?);
        attempt.linking = false;
    }
    if host.disk_sync {
        tracker.bytes_since_compact = 0;
        if let Err(detail) = disk_sync(&attempt.staged, path) {
            crate::skills::debug_log_line(&format!("Transcript rewrite given up, the disk's sync: {detail}"));
            return Ok(Outcome::DiskSyncAbandoned);
        }
    } else if let Some(old) = &attempt.old {
        sync_folder(old.path.parent().unwrap_or(Path::new(".")));
    }
    let now = crate::platform::stat(path)?;
    if now.ino() != before.ino() || now.len() < size || samples_changed(path, &ranges, &samples)? {
        return Ok(Outcome::Failed("source_changed"));
    }
    if now.len() > size {
        let mut appended = vec![0u8; (now.len() - size) as usize];
        let mut source = std::fs::File::open(path)?;
        source.seek(SeekFrom::Start(size))?;
        let read = read_full(&mut source, &mut appended)?;
        if read < appended.len() {
            return Ok(Outcome::Failed("appended_rows_unread"));
        }
        let whole = appended.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
        staged.write_all(&appended[..whole])?;
        written += whole as u64;
    }
    staged.sync_all()?;
    let staged_bytes = staged.metadata()?.len();
    if staged_bytes != written {
        return Ok(Outcome::Failed("staged_size_mismatch"));
    }
    if crate::platform::stat(path)?.ino() != before.ino() || samples_changed(path, &ranges, &samples)? {
        return Ok(Outcome::Failed("source_changed"));
    }
    if short {
        return Ok(Outcome::Failed("snapshot_rows_unread"));
    }
    drop(staged);
    // A hosted container keeps the old file open across the rename.
    let _held = if host.disk_sync { Some(std::fs::File::open(path)?) } else { None };
    attempt.renaming = true;
    std::fs::rename(&attempt.staged, path)?;
    attempt.renamed = true;
    tracker.record_yield(size, reclaimable, gate);
    if host.disk_sync {
        sync_folder(path.parent().unwrap_or(Path::new(".")));
    }
    Ok(Outcome::Rewritten)
}

fn sample_ranges(size: u64) -> [(u64, usize); 3] {
    let len = SAMPLE_BYTES.min(size) as usize;
    [(0, len), ((size / 2).saturating_sub(SAMPLE_BYTES / 2), len), (size.saturating_sub(SAMPLE_BYTES), len)]
}

fn read_samples(path: &Path, ranges: &[(u64, usize); 3]) -> std::io::Result<Vec<Vec<u8>>> {
    let mut file = std::fs::File::open(path)?;
    ranges
        .iter()
        .map(|&(start, len)| {
            let mut sample = vec![0u8; len];
            file.seek(SeekFrom::Start(start))?;
            let read = read_full(&mut file, &mut sample)?;
            sample.truncate(read);
            Ok(sample)
        })
        .collect()
}

fn samples_changed(path: &Path, ranges: &[(u64, usize); 3], samples: &[Vec<u8>]) -> std::io::Result<bool> {
    Ok(read_samples(path, ranges)? != samples)
}

fn read_full(file: &mut std::fs::File, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn reclaimable_upper_bound(path: &Path, size: u64) -> std::io::Result<u64> {
    let mut reader = BufReader::new(std::fs::File::open(path)?.take(size));
    let mut line = Vec::new();
    let mut offset = 0u64;
    let mut boundary: Option<u64> = None;
    let mut superseded = 0u64;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if let Some(found) = BOUNDARY_MARKER.find_iter(&line).last() {
            boundary = Some(offset + found.start() as u64);
        }
        if SUPERSEDED_MARKERS.is_match(&line) {
            superseded += read as u64;
        }
        offset += read as u64;
    }
    Ok(boundary.map_or(0, |at| size.min(at + superseded)))
}

struct Lines {
    reader: BufReader<std::io::Take<std::fs::File>>,
    buffer: Vec<u8>,
    read: u64,
    size: u64,
}

impl Lines {
    fn open(path: &Path, size: u64) -> std::io::Result<Lines> {
        Ok(Lines { reader: BufReader::new(std::fs::File::open(path)?.take(size)), buffer: Vec::new(), read: 0, size })
    }

    fn next_line(&mut self) -> std::io::Result<Option<String>> {
        self.buffer.clear();
        let read = self.reader.read_until(b'\n', &mut self.buffer)?;
        self.read += read as u64;
        if read == 0 {
            return Ok(None);
        }
        if self.buffer.last() == Some(&b'\n') {
            self.buffer.pop();
        }
        let mut line = match String::from_utf8(std::mem::take(&mut self.buffer)) {
            Ok(line) => line,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        if line.ends_with('\r') {
            line.pop();
        }
        Ok(Some(line))
    }

    fn short(&self) -> bool {
        self.read < self.size
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Transcript,
    BoundaryCleared,
    Accumulate,
    LastWins,
    Inherited,
}

fn class_of(kind: Option<&Value>) -> Class {
    if let Some(Value::String(kind)) = kind {
        match kind.as_str() {
            "host-row" => return Class::BoundaryCleared,
            "repl-mode" | "hybrid-organization" => return Class::LastWins,
            _ => {}
        }
    }
    match js_string(kind).as_str() {
        "user" | "assistant" | "system" | "attachment" => Class::Transcript,
        "progress" | "file-history-snapshot" | "file-history-delta" | "last-prompt" | "continued-in" | "resume-head-vouch"
        | "api-request-shape" | "api-request-blob" | "api-request" | "api-request-resumed" => Class::BoundaryCleared,
        "derived-from" | "summary" | "custom-title" | "ended-by-model" | "ai-title" | "tag" | "relocated" | "agent-name"
        | "agent-color" | "agent-setting" | "pr-link" | "artifact-autoreact-ledger" | "bridge-session"
        | "history-suppression" | "attribution-snapshot" | "mode" | "permission-mode" | "isolation-latch"
        | "session-owner" | "api-request-route" | "dev-mods" | "atis-latch" | "denial-counts" | "tools-used"
        | "worktree-state" | "cost-state" | "queue-operation" | "observer-ref" => Class::LastWins,
        "constructor" | "__defineGetter__" | "__defineSetter__" | "hasOwnProperty" | "__lookupGetter__"
        | "__lookupSetter__" | "isPrototypeOf" | "propertyIsEnumerable" | "toString" | "valueOf" | "__proto__"
        | "toLocaleString" => Class::Inherited,
        _ => Class::Accumulate,
    }
}

fn is_boundary(row: Option<&Value>) -> bool {
    field(row, "type").and_then(Value::as_str) == Some("system")
        && field(row, "subtype").and_then(Value::as_str) == Some("compact_boundary")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Undefined,
    Null,
    Bool(bool),
    Number(u64),
    Text(String),
    Object(usize),
}

#[derive(Default)]
struct Keys(usize);

impl Keys {
    fn of(&mut self, value: Option<&Value>) -> Key {
        match value {
            None => Key::Undefined,
            Some(Value::Null) => Key::Null,
            Some(Value::Bool(flag)) => Key::Bool(*flag),
            Some(Value::Number(number)) => {
                let number = number.as_f64().unwrap_or(0.0);
                Key::Number(if number == 0.0 { 0 } else { number.to_bits() })
            }
            Some(Value::String(text)) => Key::Text(text.clone()),
            Some(_) => {
                self.0 += 1;
                Key::Object(self.0)
            }
        }
    }
}

struct Node {
    parent: Option<Value>,
    idx: usize,
    dated_after_boundary: bool,
}

struct LastMeta {
    idx: usize,
    line: String,
    attribution: bool,
}

struct Plan {
    last_boundary: usize,
    last_non_preserved_boundary: Option<usize>,
    keep: HashSet<usize>,
    superseded: HashSet<usize>,
    last_meta: IndexMap<String, LastMeta>,
    ledger_substitutes: HashMap<usize, String>,
}

impl Plan {
    fn keeps(&self, idx: usize) -> bool {
        (idx >= self.last_boundary || self.keep.contains(&idx)) && !self.superseded.contains(&idx)
    }

    fn moves(&self, meta: &LastMeta) -> bool {
        meta.idx < self.last_boundary
            && (!meta.attribution || self.last_non_preserved_boundary.is_none_or(|boundary| meta.idx > boundary))
    }

    fn rows<'a>(&'a self, idx: usize, line: &'a str) -> Vec<&'a str> {
        let mut rows = Vec::new();
        if self.keeps(idx) {
            rows.push(self.ledger_substitutes.get(&idx).map_or(line, String::as_str));
        }
        if idx == self.last_boundary {
            rows.extend(self.last_meta.values().filter(|meta| self.moves(meta)).map(|meta| meta.line.as_str()));
        }
        rows
    }
}

enum Planned {
    Skip,
    Abort(&'static str),
    Plan(Plan, i64),
}

fn parse_line(line: &str) -> Option<Value> {
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line.trim_start_matches('\0')).ok()
}

fn last_wins_key(row: &Value) -> String {
    let kind = row.get("type");
    let owner = if kind.and_then(Value::as_str) == Some("summary") { row.get("leafUuid") } else { row.get("sessionId") };
    let suffix = match kind.and_then(Value::as_str) {
        Some("hybrid-organization") => match row.get("organizationUuid") {
            Some(Value::String(organization)) => format!(":{}", organization.to_lowercase()),
            _ => String::new(),
        },
        Some("session-owner") if restricted_owner(row) => ":restricted".to_string(),
        Some("api-request-route") => format!(":{}:{}", js_string(row.get("provider")), js_string(row.get("credential"))),
        _ => String::new(),
    };
    let owner = match owner {
        None | Some(Value::Null) => String::new(),
        owner => js_string(owner),
    };
    format!("{}:{owner}{suffix}", js_string(kind))
}

fn restricted_owner(row: &Value) -> bool {
    row.get("accountUuid").and_then(Value::as_str).is_some_and(|account| !account.is_empty())
        && row.get("restricted").and_then(Value::as_array).is_some_and(|names| names.iter().any(|name| name == "ldr"))
}

fn plan(lines: &mut Lines, remote: bool, now: f64) -> Result<Planned, Failure> {
    let mut keys = Keys::default();
    let mut idx = 0usize;
    let mut last_boundary: Option<usize> = None;
    let mut boundary_meta: Option<Value> = None;
    let mut last_non_preserved_boundary: Option<usize> = None;
    let mut boundary_time: Option<Value> = Some(Value::String(String::new()));
    let mut nodes: HashMap<Key, Node> = HashMap::new();
    let mut snapshots: HashMap<Key, usize> = HashMap::new();
    let mut deltas: HashMap<Key, Vec<usize>> = HashMap::new();
    let mut keep: HashSet<usize> = HashSet::new();
    let mut last_meta: IndexMap<String, LastMeta> = IndexMap::new();
    let mut superseded: HashSet<usize> = HashSet::new();
    let mut ledgers = Ledgers::new();
    let mut torn_tail = false;
    let mut sizes: Vec<u64> = Vec::new();
    while let Some(line) = lines.next_line()? {
        sizes.push(line.len() as u64 + 1);
        let parsed = parse_line(&line).filter(|value| truthy(Some(value)));
        if let Some(row) = &parsed {
            let kind = field(Some(row), "type");
            match kind.and_then(Value::as_str) {
                Some("file-history-snapshot") => {
                    snapshots.insert(keys.of(row.get("messageId")), idx);
                }
                Some("file-history-delta") => deltas.entry(keys.of(row.get("messageId"))).or_default().push(idx),
                _ => {}
            }
            match class_of(kind) {
                Class::Transcript => {
                    let uuid = keys.of(row.get("uuid"));
                    let dated_after_boundary = js_greater(row.get("timestamp"), boundary_time.as_ref());
                    nodes.insert(uuid, Node { parent: row.get("parentUuid").cloned(), idx, dated_after_boundary });
                    if is_boundary(Some(row)) {
                        last_boundary = Some(idx);
                        boundary_meta = row.get("compactMetadata").cloned();
                        boundary_time = row.get("timestamp").cloned();
                        let metadata = row.get("compactMetadata");
                        if !truthy(field(metadata, "preservedSegment")) && !truthy(field(metadata, "preservedMessages")) {
                            last_non_preserved_boundary = Some(idx);
                        }
                    }
                }
                Class::Accumulate => {
                    keep.insert(idx);
                }
                Class::LastWins => {
                    if kind.and_then(Value::as_str) == Some("cost-state") && !valid_cost_state(row) {
                        keep.insert(idx);
                    } else {
                        let key = last_wins_key(row);
                        let kind = kind.and_then(Value::as_str);
                        if let Some(previous) = last_meta.get(&key) {
                            if matches!(kind, Some("attribution-snapshot" | LEDGER)) {
                                superseded.insert(previous.idx);
                            }
                        }
                        if kind == Some(LEDGER) {
                            ledgers.add(row, idx, now);
                        }
                        last_meta.insert(key, LastMeta { idx, line: line.clone(), attribution: kind == Some("attribution-snapshot") });
                    }
                }
                Class::BoundaryCleared | Class::Inherited => {}
            }
            torn_tail = false;
        } else if !line.is_empty() {
            keep.insert(idx);
            let bytes = line.as_bytes();
            let bytes = &bytes[bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len())..];
            let ledger = bytes.starts_with(LEDGER_OPENING);
            let named = if ledger { ledger_session(bytes) } else { None };
            if ledger {
                ledgers.torn(named.clone(), idx);
            }
            torn_tail = named.is_none();
        }
        idx += 1;
    }
    let mut ledger_substitutes = HashMap::new();
    for (session, merged) in ledgers.finish(torn_tail, now) {
        if let Some(meta) = last_meta.get_mut(&format!("{LEDGER}:{session}")) {
            meta.line = serde_json::to_string(&js_reorder(merged)).unwrap_or_default();
            ledger_substitutes.insert(meta.idx, meta.line.clone());
        }
    }
    let Some(last_boundary) = last_boundary else {
        return Ok(Planned::Skip);
    };
    let metadata = boundary_meta.as_ref();
    let preserved_messages = field(metadata, "preservedMessages");
    let preserved_segment = field(metadata, "preservedSegment");
    let keep_with_checkpoints = |keep: &mut HashSet<usize>, key: &Key, at: usize| {
        keep.insert(at);
        if let Some(snapshot) = snapshots.get(key) {
            keep.insert(*snapshot);
        }
        if let Some(rows) = deltas.get(key) {
            keep.extend(rows.iter().copied());
        }
    };
    if truthy(preserved_messages) {
        let uuids: Vec<Value> = match field(preserved_messages, "uuids") {
            Some(Value::Array(uuids)) => uuids.clone(),
            Some(Value::String(text)) => text.chars().map(|c| Value::String(c.to_string())).collect(),
            _ => return Err(Failure::Plan("compactMetadata.preservedMessages.uuids is not iterable")),
        };
        for uuid in &uuids {
            let key = keys.of(Some(uuid));
            let Some(node) = nodes.get(&key) else {
                return Ok(Planned::Abort("preserved_uuid_missing"));
            };
            keep_with_checkpoints(&mut keep, &key, node.idx);
        }
    } else if truthy(preserved_segment) {
        let head = field(preserved_segment, "headUuid");
        let mut current = field(preserved_segment, "tailUuid").cloned();
        let mut walked = HashSet::new();
        while truthy(current.as_ref()) {
            let key = keys.of(current.as_ref());
            if !walked.insert(key.clone()) {
                break;
            }
            let node = nodes.get(&key);
            if let Some(node) = node {
                keep_with_checkpoints(&mut keep, &key, node.idx);
                if js_strict_eq(current.as_ref(), head) {
                    break;
                }
            }
            current = node.and_then(|node| node.parent.clone());
        }
        if !js_strict_eq(current.as_ref(), head) {
            return Ok(Planned::Abort("preserved_walk_broken"));
        }
    }
    // Rows after the boundary keep the row they hang off. A remote session
    // with a plain boundary leaves that to rows dated before the boundary.
    let dated_only = !truthy(preserved_messages) && !truthy(preserved_segment) && remote;
    let mut parents = Vec::new();
    for node in nodes.values() {
        if !truthy(node.parent.as_ref()) || node.idx < last_boundary || (dated_only && node.dated_after_boundary) {
            continue;
        }
        if let Some(parent) = nodes.get(&keys.of(node.parent.as_ref())) {
            if parent.idx < last_boundary && !keep.contains(&parent.idx) {
                parents.push(parent.idx);
            }
        }
    }
    keep.extend(parents);
    let plan = Plan { last_boundary, last_non_preserved_boundary, keep, superseded, last_meta, ledger_substitutes };
    let mut reclaimable: i64 = sizes.iter().enumerate().filter(|(idx, _)| !plan.keeps(*idx)).map(|(_, size)| *size as i64).sum();
    for meta in plan.last_meta.values().filter(|meta| plan.moves(meta)) {
        reclaimable -= meta.line.len() as i64 + 1;
    }
    Ok(Planned::Plan(plan, reclaimable))
}

fn ledger_session(bytes: &[u8]) -> Option<String> {
    let start = NAMED_LEDGER_OPENING.len();
    if bytes.len() < start + 36 || !bytes.starts_with(NAMED_LEDGER_OPENING) {
        return None;
    }
    let id: String = bytes[start..start + 36].iter().map(|byte| *byte as char).collect();
    UUID.is_match(&id).then_some(id)
}

fn valid_cost_state(row: &Value) -> bool {
    const AMOUNT: f64 = 1e15;
    fn amount(value: Option<&Value>, max: f64) -> bool {
        value.and_then(Value::as_f64).is_some_and(|number| number.is_finite() && number >= 0.0 && number <= max)
    }
    let Some(map) = row.as_object() else { return false };
    let usage_valid = match map.get("modelUsage") {
        Some(Value::Object(models)) => {
            models.iter().all(|(name, usage)| {
                MODEL_NAME.is_match(name)
                    && usage.as_object().is_some_and(|usage| {
                        ["inputTokens", "outputTokens", "cacheReadInputTokens", "cacheCreationInputTokens", "webSearchRequests", "costUSD"]
                            .iter()
                            .all(|key| amount(usage.get(*key), AMOUNT))
                            && ["thinkingTokens", "cacheCreationEphemeral5mInputTokens", "cacheCreationEphemeral1hInputTokens"]
                                .iter()
                                .all(|key| usage.get(*key).is_none_or(|value| amount(Some(value), AMOUNT)))
                    })
            }) && ["inputTokens", "outputTokens", "cacheReadInputTokens", "cacheCreationInputTokens"].iter().all(|key| {
                models.values().map(|usage| usage.get(*key).and_then(Value::as_f64).unwrap_or(0.0)).sum::<f64>() <= AMOUNT
            })
        }
        _ => false,
    };
    map.get("type").and_then(Value::as_str) == Some("cost-state")
        && map.get("sessionId").is_some_and(Value::is_string)
        && amount(map.get("totalCostUSD"), 1e9)
        && [
            "totalAPIDuration",
            "totalAPIDurationWithoutRetries",
            "totalToolDuration",
            "totalLinesAdded",
            "totalLinesRemoved",
            "totalDuration",
            "startTime",
        ]
        .iter()
        .all(|key| amount(map.get(*key), AMOUNT))
        && usage_valid
        && map.get("hasUnknownModelCost").is_none_or(Value::is_boolean)
}

struct LedgerSession {
    envelope: Map<String, Value>,
    account: Option<String>,
    records: IndexMap<String, (Value, usize)>,
    torn_before: i64,
}

struct Ledgers {
    sessions: IndexMap<String, LedgerSession>,
    unnamed_torn_before: i64,
}

impl Ledgers {
    fn new() -> Ledgers {
        Ledgers { sessions: IndexMap::new(), unnamed_torn_before: -1 }
    }

    fn add(&mut self, row: &Value, src: usize, now: f64) {
        let Some(Value::String(session_id)) = row.get("sessionId") else { return };
        let account = row.get("accountUuid").and_then(Value::as_str).map(str::to_lowercase);
        let session = self.sessions.entry(session_id.clone()).or_insert_with(|| LedgerSession {
            envelope: Map::new(),
            account: None,
            records: IndexMap::new(),
            torn_before: -1,
        });
        if session.account.is_some() && account.is_some() && account != session.account {
            session.records.clear();
        }
        let mut envelope = row.as_object().cloned().unwrap_or_default();
        let artifacts = envelope.shift_remove("artifacts");
        session.envelope = envelope;
        if account.is_some() {
            session.account = account;
        }
        let Some(Value::Object(artifacts)) = artifacts else { return };
        for (name, record) in artifacts {
            if let Some((old, _)) = session.records.get(&name) {
                let (old_at, new_at) = (saved_at(old, now), saved_at(&record, now));
                if new_at < old_at || (new_at == old_at && fresh_rank(&record) < fresh_rank(old)) {
                    continue;
                }
            }
            session.records.insert(name, (record, src));
        }
    }

    fn torn(&mut self, session: Option<String>, idx: usize) {
        match session {
            None => self.unnamed_torn_before = idx as i64,
            Some(session) => {
                if let Some(session) = self.sessions.get_mut(&session) {
                    session.torn_before = idx as i64;
                }
            }
        }
    }

    fn finish(self, reset: bool, now: f64) -> Vec<(String, Value)> {
        let unnamed = self.unnamed_torn_before;
        self.sessions
            .into_iter()
            .map(|(session_id, session)| {
                let mut records: Vec<(String, (Value, usize))> = session.records.into_iter().collect();
                records.sort_by(|(_, (a, _)), (_, (b, _))| {
                    interrupted(b).cmp(&interrupted(a)).then(saved_at(b, now).partial_cmp(&saved_at(a, now)).unwrap_or(std::cmp::Ordering::Equal))
                });
                records.truncate(LEDGER_ARTIFACTS);
                let torn_before = session.torn_before.max(unnamed);
                let artifacts: Map<String, Value> = records
                    .into_iter()
                    .map(|(name, (record, src))| {
                        let record = if (src as i64) < torn_before {
                            reset_record(&record, true)
                        } else if reset {
                            reset_record(&record, false)
                        } else {
                            record
                        };
                        (name, record)
                    })
                    .collect();
                let mut merged = session.envelope;
                merged.insert("type".into(), Value::String(LEDGER.into()));
                merged.insert("sessionId".into(), Value::String(session_id.clone()));
                merged.insert("accountUuid".into(), session.account.map_or(Value::Null, Value::String));
                merged.insert("artifacts".into(), Value::Object(artifacts));
                (session_id, Value::Object(merged))
            })
            .collect()
    }
}

fn saved_at(record: &Value, now: f64) -> f64 {
    record
        .get("savedAt")
        .and_then(Value::as_f64)
        .filter(|at| at.is_finite() && *at <= now + SAVED_AT_SKEW_MS)
        .unwrap_or(0.0)
}

fn interrupted(record: &Value) -> bool {
    record.get("interrupted") == Some(&Value::Bool(true))
}

fn fresh_rank(record: &Value) -> u8 {
    let Some(map) = record.as_object() else { return 0 };
    if map.get("interrupted") == Some(&Value::Bool(true)) {
        return 2;
    }
    let no_threads = match map.get("threads") {
        None => true,
        Some(Value::Array(threads)) => threads.is_empty(),
        Some(_) => false,
    };
    u8::from(map.get("stampHighWater") == Some(&Value::Null) && no_threads && map.get("everBaselined") == Some(&Value::Bool(false)))
}

fn reset_record(record: &Value, interrupted: bool) -> Value {
    let Some(map) = record.as_object() else { return record.clone() };
    let mut map = map.clone();
    map.insert("stampHighWater".into(), Value::Null);
    map.insert("everBaselined".into(), Value::Bool(false));
    map.insert("threads".into(), Value::Array(Vec::new()));
    if interrupted {
        map.insert("interrupted".into(), Value::Bool(true));
    }
    Value::Object(map)
}

fn js_reorder(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let (mut indices, named): (Vec<_>, Vec<_>) = map.into_iter().map(|(key, value)| (key, js_reorder(value))).partition(|(key, _)| array_index(key).is_some());
            indices.sort_by_key(|(key, _)| array_index(key));
            Value::Object(indices.into_iter().chain(named).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(js_reorder).collect()),
        other => other,
    }
}

fn array_index(key: &str) -> Option<u32> {
    let index: u32 = key.parse().ok()?;
    (index != u32::MAX && index.to_string() == key).then_some(index)
}

fn field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value?.as_object()?.get(key)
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

fn js_strict_eq(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (None, None) | (Some(Value::Null), Some(Value::Null)) => true,
        (Some(Value::Bool(a)), Some(Value::Bool(b))) => a == b,
        (Some(Value::Number(a)), Some(Value::Number(b))) => a.as_f64() == b.as_f64(),
        (Some(Value::String(a)), Some(Value::String(b))) => a == b,
        _ => false,
    }
}

fn js_greater(left: Option<&Value>, right: Option<&Value>) -> bool {
    if let (Some(Value::String(a)), Some(Value::String(b))) = (left, right) {
        return a.encode_utf16().cmp(b.encode_utf16()) == std::cmp::Ordering::Greater;
    }
    match (js_number(left), js_number(right)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn js_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Null => Some(0.0),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                Some(0.0)
            } else {
                text.parse::<f64>().ok().filter(|number| !number.is_nan())
            }
        }
        _ => None,
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number_string(number),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { js_string(Some(item)) })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

fn js_number_string(number: &serde_json::Number) -> String {
    if number.is_i64() || number.is_u64() {
        return number.to_string();
    }
    let value = number.as_f64().unwrap_or(0.0);
    if value == 0.0 {
        return "0".into();
    }
    if value == value.trunc() && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    if value.abs() >= 1e21 || value.abs() < 1e-6 {
        let text = format!("{value:e}");
        return match text.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
            _ => text,
        };
    }
    value.to_string()
}

struct OldFile {
    path: PathBuf,
    folders_made: Vec<PathBuf>,
}

fn keep_old_file(path: &Path) -> std::io::Result<OldFile> {
    use crate::platform::DirBuilderExt;
    let text = path.to_string_lossy();
    if !text.ends_with(".jsonl") || !std::fs::symlink_metadata(path)?.is_file() {
        return Err(crate::platform::errno_error(libc::EINVAL));
    }
    let session = PathBuf::from(&text[..text.len() - ".jsonl".len()]);
    let folder = session.join(OLD_FILE_FOLDER);
    let mut folders_made = Vec::new();
    let linked = (|| {
        for dir in [&session, &folder] {
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => folders_made.insert(0, dir.clone()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if !std::fs::symlink_metadata(dir)?.is_dir() {
                        return Err(crate::platform::errno_error(libc::ENOTDIR));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let link = folder.join(format!("{}-{}.jsonl.replaced", now_ms() as u64, random_hex()));
        std::fs::hard_link(path, &link)?;
        Ok(link)
    })();
    match linked {
        Ok(link) => Ok(OldFile { path: link, folders_made }),
        Err(error) => {
            for dir in &folders_made {
                let _ = std::fs::remove_dir(dir);
            }
            Err(error)
        }
    }
}

fn release_old_file(path: &Path, old: &OldFile) {
    use crate::platform::MetadataExt;
    let current = match crate::platform::stat(path) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let Ok(link) = crate::platform::stat(&old.path) else { return };
    if let Some(current) = current {
        if matches!(link.ino(), 0 | u64::MAX) || current.ino() != link.ino() || current.dev() != link.dev() {
            return;
        }
    }
    let _ = std::fs::remove_file(&old.path);
    for dir in &old.folders_made {
        let _ = std::fs::remove_dir(dir);
    }
}

fn sync_folder(folder: &Path) {
    use crate::platform::OpenOptionsExt;
    let Ok(dir) = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NONBLOCK | crate::platform::O_NOFOLLOW).open(folder) else {
        return;
    };
    if let Err(error) = dir.sync_all() {
        crate::skills::debug_log_at("ERROR", &format!("Transcript flush of a folder failed ({}), ignored", crate::node_path::error_code(&error)));
    }
}

fn disk_sync(staged: &Path, transcript: &Path) -> Result<(), String> {
    let mut child = crate::platform::command("/usr/bin/sync")
        .arg("-f")
        .arg(staged)
        .current_dir(transcript.parent().unwrap_or(Path::new(".")))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(status.code().map_or_else(|| "code null".to_string(), |code| format!("code {code}")));
            }
            Ok(None) if started.elapsed() >= DISK_SYNC_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("late".to_string());
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(error) => return Err(error.to_string()),
        }
    }
}

use crate::util::now_ms_f64 as now_ms;

fn random_hex() -> String {
    uuid::Uuid::new_v4().as_bytes()[..4].iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SESSION: &str = "4f1c2a9e-1b2c-4d3e-8f90-0a1b2c3d4e5f";

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("transcript-gc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir.join(format!("{}.jsonl", uuid::Uuid::new_v4()))
    }

    fn write(path: &Path, lines: &[String]) -> Vec<u8> {
        let text = lines.iter().map(|line| format!("{line}\n")).collect::<String>();
        std::fs::write(path, &text).unwrap();
        text.into_bytes()
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path).unwrap().lines().map(str::to_string).collect()
    }

    fn padding(prefix: &str, parent: &str) -> Vec<String> {
        let text = "x".repeat(100_000);
        (0..60)
            .map(|n| {
                let parent = if n == 0 { parent.to_string() } else { format!("{prefix}{}", n - 1) };
                json!({"type": "user", "uuid": format!("{prefix}{n}"), "parentUuid": parent, "message": {"role": "user", "content": text}}).to_string()
            })
            .collect()
    }

    fn row(value: Value) -> String {
        value.to_string()
    }

    fn boundary(metadata: Value) -> String {
        row(json!({"type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null, "compactMetadata": metadata, "timestamp": "2026-12-01T00:00:00.000Z"}))
    }

    #[test]
    fn rewrite_drops_dead_rows_and_moves_newest_state_behind_the_boundary() {
        let path = fixture();
        let old_title = row(json!({"type": "custom-title", "customTitle": "old", "sessionId": "s"}));
        let first = row(json!({"type": "user", "uuid": "a1", "parentUuid": null, "message": {"role": "user", "content": "hi"}}));
        let snapshot = row(json!({"type": "file-history-snapshot", "messageId": "a1", "snapshot": {}}));
        let answer = row(json!({"type": "assistant", "uuid": "a2", "parentUuid": "a1", "message": {"role": "assistant", "content": []}}));
        let replacement = row(json!({"type": "content-replacement", "sessionId": "s", "replacements": []}));
        let torn = "{\"type\":\"user\",\"uuid\":\"cut".to_string();
        let old_attribution = row(json!({"type": "attribution-snapshot", "messageId": "m1", "sessionId": "s"}));
        let new_title = row(json!({"type": "custom-title", "customTitle": "new", "sessionId": "s"}));
        let new_attribution = row(json!({"type": "attribution-snapshot", "messageId": "m2", "sessionId": "s"}));
        let request = row(json!({"type": "api-request", "id": "r"}));
        let old_mode = row(json!({"type": "permission-mode", "permissionMode": "default", "sessionId": "s"}));
        let mark = boundary(json!({"trigger": "auto"}));
        let summary = row(json!({"type": "user", "uuid": "sum", "parentUuid": "b", "message": {"role": "user", "content": "summary"}}));
        let tail = row(json!({"type": "assistant", "uuid": "tail", "parentUuid": "a2", "message": {"role": "assistant", "content": []}}));
        let new_mode = row(json!({"type": "permission-mode", "permissionMode": "plan", "sessionId": "s"}));
        let mut rows = vec![old_title, first, snapshot, answer.clone(), replacement.clone(), torn.clone(), old_attribution, new_title.clone()];
        rows.extend(padding("p", "a2"));
        rows.extend([new_attribution, request, old_mode, mark.clone(), summary.clone(), tail.clone(), new_mode.clone()]);
        write(&path, &rows);
        let mut tracker = Tracker { backstop: 2 * BACKSTOP_BYTES, ..Tracker::default() };
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut tracker), Outcome::Rewritten);
        assert_eq!(lines(&path), [answer, replacement, torn, mark, new_title, summary, tail, new_mode]);
        assert_eq!(tracker.backstop, BACKSTOP_BYTES);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no staged file stays behind");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn keep_links_the_replaced_file_before_cleanup() {
        let path = fixture();
        let mut rows = padding("p", "");
        rows.push(boundary(json!({})));
        rows.push(row(json!({"type": "user", "uuid": "sum", "parentUuid": "b"})));
        let original = write(&path, &rows);
        assert_eq!(compact(&path, LocalGc::Keep, Host::default(), &mut Tracker::default()), Outcome::Rewritten);
        assert_eq!(lines(&path), rows[60..]);
        let stem = path.with_extension("");
        let kept: Vec<PathBuf> = std::fs::read_dir(stem.join(OLD_FILE_FOLDER)).unwrap().map(|entry| entry.unwrap().path()).collect();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].to_string_lossy().ends_with(".jsonl.replaced"));
        assert_eq!(std::fs::read(&kept[0]).unwrap(), original);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_preserved_segment_keeps_its_chain_and_a_broken_one_leaves_the_file() {
        let path = fixture();
        let head = row(json!({"type": "user", "uuid": "k1", "parentUuid": "p59"}));
        let snapshot = row(json!({"type": "file-history-snapshot", "messageId": "k2", "snapshot": {}}));
        let tail = row(json!({"type": "assistant", "uuid": "k2", "parentUuid": "k1"}));
        let summary = row(json!({"type": "user", "uuid": "sum", "parentUuid": "b"}));
        let mut rows = padding("p", "");
        rows.extend([head.clone(), snapshot.clone(), tail.clone()]);
        let mut broken = rows.clone();
        let mark = boundary(json!({"preservedSegment": {"headUuid": "k1", "anchorUuid": "sum", "tailUuid": "k2"}}));
        rows.extend([mark.clone(), summary.clone()]);
        write(&path, &rows);
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut Tracker::default()), Outcome::Rewritten);
        assert_eq!(lines(&path), [head, snapshot, tail, mark, summary.clone()]);

        broken.extend([boundary(json!({"preservedSegment": {"headUuid": "gone", "tailUuid": "k2"}})), summary]);
        let original = write(&path, &broken);
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut Tracker::default()), Outcome::Failed("preserved_walk_broken"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn ledgers_merge_into_one_row_behind_the_boundary() {
        let path = fixture();
        let ledger = |artifacts: Value| row(json!({"type": LEDGER, "v": 1, "sessionId": SESSION, "artifacts": artifacts}));
        let mut rows = vec![ledger(json!({"a": {"savedAt": 1}})), ledger(json!({"b": {"savedAt": 2}, "a": {"savedAt": 0}}))];
        rows.extend(padding("p", ""));
        rows.push(boundary(json!({})));
        write(&path, &rows);
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut Tracker::default()), Outcome::Rewritten);
        let merged = json!({"type": LEDGER, "v": 1, "sessionId": SESSION, "accountUuid": null, "artifacts": {"b": {"savedAt": 2}, "a": {"savedAt": 1}}});
        assert_eq!(lines(&path), [rows[62].clone(), merged.to_string()]);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn small_low_yield_and_boundless_files_are_left_alone() {
        let path = fixture();
        let small = vec![row(json!({"type": "user", "uuid": "u"})), boundary(json!({}))];
        let original = write(&path, &small);
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut Tracker::default()), Outcome::TooSmall);
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let mut late = vec![row(json!({"type": "user", "uuid": "u"})), boundary(json!({}))];
        late.extend(padding("p", "b"));
        let original = write(&path, &late);
        let mut tracker = Tracker { bytes_since_compact: 7, ..Tracker::default() };
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut tracker), Outcome::LowYield);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!((tracker.bytes_since_compact, tracker.backstop), (0, 2 * BACKSTOP_BYTES));

        let original = write(&path, &padding("p", ""));
        assert_eq!(compact(&path, LocalGc::On, Host::default(), &mut Tracker::default()), Outcome::NoBoundary);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_gate_needs_a_local_print_run_and_true_or_keep() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        let on = env(&[("CLAUDE_CODE_TRANSCRIPT_LOCAL_GC", "1")]);
        let keep = env(&[("CLAUDE_CODE_TRANSCRIPT_LOCAL_GC", " KEEP ")]);
        let off = env(&[("CLAUDE_CODE_TRANSCRIPT_LOCAL_GC", "false")]);
        let remote = env(&[("CLAUDE_CODE_TRANSCRIPT_LOCAL_GC", "keep"), ("CLAUDE_CODE_REMOTE", "1")]);
        assert_eq!(launch_gate(true, false, &on), LocalGc::On);
        assert_eq!(launch_gate(true, false, &keep), LocalGc::Keep);
        assert_eq!(launch_gate(true, false, &off), LocalGc::Off);
        assert_eq!(launch_gate(true, false, &env(&[])), LocalGc::Off);
        assert_eq!(launch_gate(false, false, &on), LocalGc::Off);
        assert_eq!(launch_gate(true, true, &on), LocalGc::Off);
        assert_eq!(launch_gate(true, false, &remote), LocalGc::Off);
        assert_eq!(sdk_resume_gate(&remote), LocalGc::Keep);
    }

    fn session(path: &Path) -> super::super::Session {
        let id = path.file_stem().unwrap().to_string_lossy().into_owned();
        let file = std::fs::OpenOptions::new().create_new(true).append(true).open(path).unwrap();
        super::super::Session {
            id: id.clone(), path: path.to_path_buf(), cwd: std::env::temp_dir(), model: "synthetic".into(), name: None,
            had_prompt: false, record: crate::transcript::Recorder::new(&id), branch: String::new(),
            _safety_lock: None, file: Some(file), io_failed: false, uuid_count: 0, turn_uuid: None, last_prompt: Some("go".into()), api_request_routes: Vec::new(), restored_request_routes_may_be_unwritten: false, in_meta_save: false, bytes_since_save: 0, drain_armed: None, held_queue: Vec::new(),
            queued_bytes: 0, mode_set: false, conversation_latch: false, closed: false, relocated_cwd: None,
            worktree_state: None, resumed: false, plan_slug: None, plan_copy_from: None, recorded_prompt: false, unsaved: Vec::new(), permission_mode: None, agent_color: None, agent_color_restated: false, fork_color: None, fork_pending_records: Vec::new(), fork_copy: Vec::new(), fork_guard: None, titles: super::super::Titles::default(), names_owed: false, carried_next: None, synced_len: 0,
            gc: Tracker::default(),
        }
    }

    fn record_compaction(session: &mut super::super::Session) {
        let text = "x".repeat(100_000);
        for n in 0..60 {
            session.append_raw(json!({"type": "user", "uuid": format!("p{n}"), "message": {"role": "user", "content": text}}));
        }
        session.append_raw(json!({"type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null, "compactMetadata": {}}));
        session.append_raw(json!({"type": "user", "uuid": "sum", "parentUuid": "b", "message": {"role": "user", "content": "summary"}}));
    }

    #[test]
    fn gate_off_leaves_the_session_file_untouched() {
        TEST_GATE.with(|gate| gate.set(Some(LocalGc::Off)));
        let path = fixture();
        let mut session = session(&path);
        record_compaction(&mut session);
        let before = std::fs::read(&path).unwrap();
        session.drain();
        let after = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(after[..before.len()], before[..]);
        assert!(!session.gc.requested);
    }

    #[test]
    fn the_summary_rewrites_the_session_file_and_appends_continue_in_it() {
        TEST_GATE.with(|gate| gate.set(Some(LocalGc::On)));
        let path = fixture();
        let mut session = session(&path);
        record_compaction(&mut session);
        assert!(session.gc.requested);
        session.drain();
        session.append_raw(json!({"type": "user", "uuid": "after", "parentUuid": "sum"}));
        let rows: Vec<Value> = lines(&path).iter().map(|line| serde_json::from_str(line).unwrap()).collect();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        let labels: Vec<&str> = rows.iter().map(|row| row["uuid"].as_str().unwrap_or_else(|| row["type"].as_str().unwrap())).collect();
        assert_eq!(labels.first(), Some(&"b"));
        assert_eq!(labels[1], "sum");
        assert!(labels.contains(&"last-prompt"));
        assert_eq!(labels.last(), Some(&"after"));
        assert!(!labels.contains(&"p0"));
    }

    #[test]
    fn a_file_rewritten_by_another_process_reads_as_changed() {
        let dir = std::env::temp_dir().join(format!("gc-source-changed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let body: String = (0..2000).map(|n| format!("{{\"uuid\":\"u{n:05}\"}}\n")).collect();
        std::fs::write(&path, &body).unwrap();
        let ranges = sample_ranges(body.len() as u64);
        let samples = read_samples(&path, &ranges).unwrap();
        assert!(!samples_changed(&path, &ranges, &samples).unwrap());
        let rewritten = body.replacen("\"u01000\"", "\"x01000\"", 1);
        assert_eq!(rewritten.len(), body.len());
        std::fs::write(&path, &rewritten).unwrap();
        assert!(samples_changed(&path, &ranges, &samples).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
