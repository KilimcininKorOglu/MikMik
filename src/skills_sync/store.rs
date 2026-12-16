use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::names;

const MANIFEST_LIMIT: u64 = 4_194_304;
const SKILL_FILE_LIMIT: u64 = 1_000_000;
const STAMP_LIMIT: u64 = 1024;

static STAMP_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f-]{36}$").expect("valid regex"));
static STAMP_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]{1,64}$").expect("valid regex"));

pub(super) use crate::util::now_ms_i64 as now_ms;

pub(super) fn code(error: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    if let Some(raw) = error.raw_os_error() {
        #[cfg(unix)]
        {
            let named = match raw {
                libc::ENOENT => "ENOENT",
                libc::EEXIST => "EEXIST",
                libc::ENOTEMPTY => "ENOTEMPTY",
                libc::ENOTDIR => "ENOTDIR",
                libc::EISDIR => "EISDIR",
                libc::EPERM => "EPERM",
                libc::EACCES => "EACCES",
                libc::EXDEV => "EXDEV",
                libc::ENOSPC => "ENOSPC",
                libc::EDQUOT => "EDQUOT",
                libc::EIO => "EIO",
                libc::EROFS => "EROFS",
                libc::EBUSY => "EBUSY",
                libc::EMFILE => "EMFILE",
                libc::ENFILE => "ENFILE",
                libc::EAGAIN => "EAGAIN",
                libc::EINTR => "EINTR",
                _ => "",
            };
            if !named.is_empty() {
                return named.to_string();
            }
        }
        #[cfg(not(unix))]
        let _ = raw;
    }
    match error.kind() {
        NotFound => "ENOENT",
        AlreadyExists => "EEXIST",
        PermissionDenied => "EACCES",
        _ => "unknown",
    }
    .to_string()
}

pub(super) fn synced_root(config_home: &Path) -> PathBuf {
    config_home.join("skills").join(names::SYNCED)
}

pub(super) fn trash_root(config_home: &Path) -> PathBuf {
    config_home.join("skills").join(names::TRASH)
}

pub(super) fn bucket_root(config_home: &Path, bucket: &str) -> PathBuf {
    synced_root(config_home).join(bucket)
}

pub(super) fn staging(root: &Path) -> PathBuf {
    root.join(names::STAGING).join(std::process::id().to_string())
}

fn marker(synced: &Path, bucket: &str) -> PathBuf {
    synced.join(format!("{}{bucket}", names::MARKER_PREFIX))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Row {
    pub skill_id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub updated_at: Option<String>,
    pub requested_version: Option<String>,
    pub backing_plugin_id: Option<String>,
    pub is_own: Option<bool>,
    pub user_invocable: Option<bool>,
    pub disable_model_invocation: Option<bool>,
}

pub(super) const COLLISION_LOSER: &str = "collision-loser";

impl Row {
    pub(super) fn parse(value: &Value) -> Option<Row> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| value.get(key).and_then(Value::as_bool);
        Some(Row {
            skill_id: text("skillId")?,
            name: text("name")?,
            description: text("description").unwrap_or_default(),
            source: text("source").unwrap_or_default(),
            updated_at: text("updatedAt"),
            requested_version: text("requestedVersion"),
            backing_plugin_id: text("backingPluginId"),
            is_own: (value.get("isOwn") == Some(&Value::Bool(true))).then_some(true),
            user_invocable: flag("userInvocable"),
            disable_model_invocation: flag("disableModelInvocation"),
        })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("skillId".into(), Value::String(self.skill_id.clone()));
        map.insert("name".into(), Value::String(self.name.clone()));
        map.insert("description".into(), Value::String(self.description.clone()));
        map.insert("source".into(), Value::String(self.source.clone()));
        map.insert("updatedAt".into(), self.updated_at.clone().map_or(Value::Null, Value::String));
        if let Some(version) = &self.requested_version {
            map.insert("requestedVersion".into(), Value::String(version.clone()));
        }
        if let Some(id) = &self.backing_plugin_id {
            map.insert("backingPluginId".into(), Value::String(id.clone()));
        }
        if let Some(own) = self.is_own {
            map.insert("isOwn".into(), Value::Bool(own));
        }
        if let Some(on) = self.user_invocable {
            map.insert("userInvocable".into(), Value::Bool(on));
        }
        if let Some(off) = self.disable_model_invocation {
            map.insert("disableModelInvocation".into(), Value::Bool(off));
        }
        Value::Object(map)
    }

    pub(super) fn collision_loser(&self) -> bool {
        self.updated_at.as_deref() == Some(COLLISION_LOSER)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Manifest {
    pub last_updated: f64,
    pub skills: Vec<Row>,
    pub stale_dirs: Option<Vec<String>>,
    pub pending_claims: Option<Vec<String>>,
    pub extra: Map<String, Value>,
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

fn read_capped(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("ERR_FILE_TOO_LARGE"));
    }
    Ok(bytes)
}

pub(super) fn parse_manifest(text: &str) -> Option<Manifest> {
    let Value::Object(mut map) = serde_json::from_str::<Value>(text).ok()? else { return None };
    let last_updated = map.get("lastUpdated").and_then(Value::as_f64).unwrap_or(0.0);
    let skills = map.get("skills").and_then(Value::as_array).map(|rows| rows.iter().filter_map(Row::parse).collect()).unwrap_or_default();
    let stale_dirs = strings(map.get("staleDirs"));
    let pending_claims = strings(map.get("pendingClaims"));
    for key in ["lastUpdated", "skills", "staleDirs", "pendingClaims"] {
        map.remove(key);
    }
    Some(Manifest { last_updated, skills, stale_dirs, pending_claims, extra: map })
}

pub(super) fn read_manifest(root: &Path) -> Option<Manifest> {
    let bytes = read_capped(&root.join(names::MANIFEST), MANIFEST_LIMIT).ok()?;
    parse_manifest(&String::from_utf8_lossy(&bytes))
}

#[derive(Default)]
pub(super) struct Merge<'a> {
    pub stale_dirs_done: Option<&'a std::collections::HashSet<String>>,
    pub claims_done: Option<&'a std::collections::HashSet<String>>,
    pub removed_ids: Option<&'a std::collections::HashSet<String>>,
    pub deferred_rows: &'a [Row],
    pub only_over_readable: bool,
}

fn merge_rows(new: &[Row], old: Option<&[Row]>, removed: Option<&std::collections::HashSet<String>>, deferred: &[Row]) -> Vec<Row> {
    let mut merged: indexmap::IndexMap<String, Row> = indexmap::IndexMap::new();
    for row in deferred {
        merged.insert(row.skill_id.clone(), row.clone());
    }
    for row in old.unwrap_or_default() {
        if !removed.is_some_and(|removed| removed.contains(&row.skill_id)) {
            merged.insert(row.skill_id.clone(), row.clone());
        }
    }
    for row in new {
        merged.insert(row.skill_id.clone(), row.clone());
    }
    merged.into_values().collect()
}

fn merge_list(new: Option<&[String]>, old: Option<&[String]>, done: Option<&std::collections::HashSet<String>>) -> Option<Vec<String>> {
    let mut out: indexmap::IndexSet<String> = new.unwrap_or_default().iter().cloned().collect();
    out.extend(old.unwrap_or_default().iter().cloned());
    if let Some(done) = done {
        out.retain(|entry| !done.contains(entry));
    }
    (!out.is_empty()).then(|| out.into_iter().collect())
}

pub(super) fn write_manifest(root: &Path, next: &Manifest, merge: &Merge<'_>) -> std::io::Result<()> {
    let old = read_manifest(root);
    if old.is_none() && merge.only_over_readable {
        return Ok(());
    }
    let mut map = old.as_ref().map(|old| old.extra.clone()).unwrap_or_default();
    for (key, value) in &next.extra {
        map.insert(key.clone(), value.clone());
    }
    map.insert("lastUpdated".into(), serde_json::Number::from_f64(next.last_updated).map_or(Value::Null, |number| {
        if next.last_updated.fract() == 0.0 && next.last_updated.abs() < 9.0e15 { Value::from(next.last_updated as i64) } else { Value::Number(number) }
    }));
    let rows = merge_rows(&next.skills, old.as_ref().map(|old| old.skills.as_slice()), merge.removed_ids, merge.deferred_rows);
    map.insert("skills".into(), Value::Array(rows.iter().map(Row::to_json).collect()));
    let stale = merge_list(next.stale_dirs.as_deref(), old.as_ref().and_then(|old| old.stale_dirs.as_deref()), merge.stale_dirs_done);
    if let Some(stale) = stale {
        map.insert("staleDirs".into(), Value::from(stale));
    }
    let claims = merge_list(next.pending_claims.as_deref(), old.as_ref().and_then(|old| old.pending_claims.as_deref()), merge.claims_done);
    if let Some(claims) = claims {
        map.insert("pendingClaims".into(), Value::from(claims));
    }
    let text = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default();
    crate::claudeai_plugins::write_atomic(&root.join(names::MANIFEST), text.as_bytes(), None)
}

pub(super) fn touch_manifest(root: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(root.join(names::MANIFEST)) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

pub(super) fn skill_file(dir: &Path) -> Option<String> {
    let path = dir.join("SKILL.md");
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > SKILL_FILE_LIMIT {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

pub(super) fn has_skill_file(dir: &Path) -> bool {
    std::fs::metadata(dir.join("SKILL.md")).is_ok_and(|meta| meta.is_file())
}

pub(super) fn skill_file_gone(dir: &Path) -> bool {
    match std::fs::metadata(dir.join("SKILL.md")) {
        Ok(_) => false,
        Err(error) => matches!(code(&error).as_str(), "ENOENT" | "ENOTDIR"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stamp {
    pub token: String,
    pub listed_for: Vec<String>,
}

fn stamp_path(root: &Path) -> PathBuf {
    root.join(names::STAMP)
}

pub(super) fn read_stamp(root: &Path) -> Option<Stamp> {
    let bytes = read_capped(&stamp_path(root), STAMP_LIMIT).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut parts = text.splitn(3, ' ');
    let token = parts.next().unwrap_or("");
    let labels = parts.next().unwrap_or("");
    if !STAMP_TOKEN.is_match(token) {
        return None;
    }
    Some(Stamp { token: token.to_string(), listed_for: labels.split(',').filter(|label| STAMP_LABEL.is_match(label)).map(str::to_string).collect() })
}

pub(super) fn stamp_age(root: &Path, within: Option<i64>, now: i64) -> Option<i64> {
    let within = within.filter(|within| *within > 0)?;
    let meta = std::fs::symlink_metadata(stamp_path(root)).ok().filter(std::fs::Metadata::is_file)?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let age = now - modified;
    (0..within).contains(&age).then_some(age)
}

fn serialize(stamp: &Stamp) -> String {
    format!("{} {}", stamp.token, stamp.listed_for.join(","))
}

fn create_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())
}

fn write_stamp(root: &Path, previous: Option<&Stamp>, label: &str) -> Option<Stamp> {
    let path = stamp_path(root);
    let written = (|| -> std::io::Result<Stamp> {
        if let Some(previous) = previous {
            let mut listed_for = previous.listed_for.clone();
            if !listed_for.iter().any(|known| known == label) && STAMP_LABEL.is_match(label) {
                listed_for.push(label.to_string());
            }
            let stamp = Stamp { token: previous.token.clone(), listed_for };
            match create_new(&path, &serialize(&stamp)) {
                Ok(()) => return Ok(stamp),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                        let _ = file.set_modified(std::time::SystemTime::now());
                    }
                    return read_stamp(root).ok_or_else(|| std::io::Error::other("unreadable"));
                }
                Err(error) => return Err(error),
            }
        }
        let stamp = Stamp { token: uuid::Uuid::new_v4().to_string(), listed_for: if STAMP_LABEL.is_match(label) { vec![label.to_string()] } else { Vec::new() } };
        let text = serialize(&stamp);
        let _ = std::fs::remove_file(&path);
        if let Err(error) = create_new(&path, &text) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            let _ = std::fs::remove_file(&path);
            create_new(&path, &text)?;
        }
        Ok(stamp)
    })();
    written.ok()
}

pub(super) fn take_stamp(root: &Path) -> Option<Stamp> {
    let stamp = read_stamp(root);
    let _ = std::fs::remove_file(stamp_path(root));
    stamp
}

pub(super) fn finish_stamp(root: &Path, complete: bool, previous: Option<&Stamp>, label: &str) -> Option<Stamp> {
    if complete {
        return write_stamp(root, previous, label);
    }
    take_stamp(root);
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MarkerState {
    Marked,
    Unmarked,
    Unreadable(String),
}

pub(super) fn marker_state(synced: &Path, bucket: &str) -> MarkerState {
    match std::fs::symlink_metadata(marker(synced, bucket)) {
        Ok(meta) if meta.is_file() => MarkerState::Marked,
        Ok(_) => MarkerState::Unmarked,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MarkerState::Unmarked,
        Err(error) => MarkerState::Unreadable(code(&error)),
    }
}

pub(super) fn ensure_marker(synced: &Path, bucket: &str) -> std::io::Result<()> {
    match create_new(&marker(synced, bucket), "") {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

pub(super) fn remove_marker(synced: &Path, bucket: &str) {
    let _ = std::fs::remove_file(marker(synced, bucket));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RootKind {
    Real,
    Absent,
    Redirected,
    NotADirectory,
}

pub(super) fn root_kind(dir: &Path, config_home: &Path) -> RootKind {
    let Ok(relative) = dir.strip_prefix(config_home) else { return RootKind::Redirected };
    let mut at = config_home.to_path_buf();
    for (index, part) in relative.components().enumerate() {
        at.push(part);
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return RootKind::Absent,
            Err(_) => return RootKind::NotADirectory,
        };
        if meta.file_type().is_symlink() {
            if index > 0 {
                return RootKind::Redirected;
            }
            match std::fs::metadata(&at) {
                Ok(target) if target.is_dir() => continue,
                Ok(_) => return RootKind::NotADirectory,
                Err(_) => return RootKind::Redirected,
            }
        }
        if !meta.is_dir() {
            return RootKind::NotADirectory;
        }
    }
    RootKind::Real
}

fn entry_kind(path: &Path) -> RootKind {
    match std::fs::symlink_metadata(path) {
        Err(_) => RootKind::Absent,
        Ok(meta) if meta.file_type().is_symlink() => RootKind::Redirected,
        Ok(meta) if meta.is_dir() => RootKind::Real,
        Ok(_) => RootKind::NotADirectory,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refused(pub String);

pub(super) fn check_root(root: &Path, trash: &Path, config_home: &Path) -> Result<(), Refused> {
    for parent in [trash.parent(), root.parent()].into_iter().flatten() {
        match root_kind(parent, config_home) {
            RootKind::Redirected => return Err(Refused("parent_symlink".into())),
            RootKind::NotADirectory => return Err(Refused("parent_not_a_directory".into())),
            _ => {}
        }
    }
    let root_entry = entry_kind(root);
    let mut chain = vec![("root", root_entry), ("trash_root", entry_kind(trash))];
    if root_entry == RootKind::Real {
        let staging_root = root.join(names::STAGING);
        for (path, label) in [(staging_root.clone(), "staging"), (staging_root.join(std::process::id().to_string()), "staging_pid")] {
            let kind = entry_kind(&path);
            chain.push((label, kind));
            if kind != RootKind::Real {
                break;
            }
        }
    }
    for (label, kind) in chain {
        let label = if label == "staging_pid" { "staging" } else { label };
        match kind {
            RootKind::Redirected => return Err(Refused(format!("{label}_symlink"))),
            RootKind::NotADirectory => return Err(Refused(format!("{label}_not_a_directory"))),
            _ => {}
        }
    }
    if root_entry != RootKind::Real {
        std::fs::create_dir_all(root).map_err(|error| Refused(format!("unverified:{}", code(&error))))?;
    }
    Ok(())
}

pub(super) fn verify_root(root: &Path, config_home: &Path) -> bool {
    if root_kind(root, config_home) != RootKind::Real {
        return false;
    }
    let staging_root = root.join(names::STAGING);
    for path in [staging_root.clone(), staging_root.join(std::process::id().to_string())] {
        match entry_kind(&path) {
            RootKind::Absent => break,
            RootKind::Real => continue,
            _ => return false,
        }
    }
    true
}

pub(super) fn trash(dir: &Path, config_home: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(parent) = dir.parent() {
        match root_kind(parent, config_home) {
            RootKind::Redirected => return Err("source_root_redirected".into()),
            RootKind::NotADirectory => return Err("source_root_not_a_directory".into()),
            _ => {}
        }
    }
    let trash = trash_root(config_home);
    match root_kind(&trash, config_home) {
        RootKind::Redirected => return Err("trash_root_redirected".into()),
        RootKind::NotADirectory => return Err("trash_root_not_a_directory".into()),
        RootKind::Absent => std::fs::create_dir_all(&trash).map_err(|error| code(&error))?,
        RootKind::Real => {}
    }
    let relative = dir.strip_prefix(config_home).unwrap_or(dir).to_string_lossy().into_owned();
    let hash = format!("{:x}", Sha256::digest(relative.as_bytes()));
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(6).collect();
    let batch = trash.join(format!("{}-{}-{}-{suffix}", now_ms(), std::process::id(), &hash[..32]));
    std::fs::create_dir(&batch).map_err(|error| code(&error))?;
    let to = batch.join(dir.file_name().unwrap_or_default());
    match std::fs::rename(dir, &to) {
        Ok(()) => {
            queue_trim(&trash, batch.file_name().unwrap_or_default().to_string_lossy().into_owned());
            Ok(Some(to))
        }
        Err(error) => {
            let _ = std::fs::remove_dir(&batch);
            if error.kind() == std::io::ErrorKind::NotFound {
                return match std::fs::symlink_metadata(dir) {
                    Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    _ => Err("batch_dir_vanished".into()),
                };
            }
            Err(code(&error))
        }
    }
}

pub(super) fn trashed(dir: &Path, config_home: &Path) -> bool {
    trash(dir, config_home).is_ok()
}

const TRIM_FLAG: &str = "tengu_linked_cocoa";
const KEEP_PER_PATH: usize = 3;
const MOST_BATCHES: usize = 1024;
const YOUNG_MS: f64 = 604_800_000.0;
const ATTEMPTS: u32 = 5;
const ATTEMPT_STEP_MS: u64 = 100;
const IN_USE: &str = ".in_use";

static BATCH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)-\d+-(?:([0-9a-f]{32})-)?[^-]+$").expect("valid regex"));

static TRIMS: LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Option<std::collections::HashSet<String>>>>> = LazyLock::new(Default::default);

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Trimmed {
    pub removed: usize,
    pub errors: usize,
    pub failure: Option<String>,
}

struct Batch {
    name: String,
    moved_at: f64,
    just_moved: bool,
}

fn young(batch: &Batch, now: f64) -> bool {
    batch.moved_at.is_finite() && (now - batch.moved_at).abs() < YOUNG_MS
}

fn newest_first(a: &Batch, b: &Batch) -> std::cmp::Ordering {
    b.just_moved.cmp(&a.just_moved).then(b.moved_at.total_cmp(&a.moved_at))
}

fn note(out: &mut Trimmed, error: &std::io::Error) {
    if error.kind() != std::io::ErrorKind::NotFound {
        out.errors += 1;
        out.failure = Some(code(error));
    }
}

fn attempt<T>(out: &Trimmed, mut step: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 1;
    loop {
        match step() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let code = code(&error);
                let transient = matches!(code.as_str(), "ENOTEMPTY" | "EBUSY" | "EMFILE" | "ENFILE" | "EAGAIN" | "EINTR") || cfg!(windows) && code == "EPERM";
                if tries == ATTEMPTS || out.failure.is_some() || !transient {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(u64::from(tries) * ATTEMPT_STEP_MS));
                tries += 1;
            }
        }
    }
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn in_use(root: &Path, name: &str) -> std::io::Result<bool> {
    let dir = root.join(name);
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        return Ok(false);
    }
    for child in std::fs::read_dir(&dir)? {
        let child = child?;
        if !child.file_type()?.is_dir() {
            continue;
        }
        match crate::skills::prune_leases(&child.path().join(IN_USE)) {
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(true) | Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

pub(super) fn trim(root: &Path, just_moved: &std::collections::HashSet<String>) -> Trimmed {
    let mut out = Trimmed::default();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            note(&mut out, &error);
            return out;
        }
    };
    let mut groups: std::collections::HashMap<String, Vec<Batch>> = std::collections::HashMap::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                note(&mut out, &error);
                return out;
            }
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(found) = BATCH.captures(&name) else { continue };
        let Some(hash) = found.get(2).map(|hash| hash.as_str().to_string()) else { continue };
        let moved_at = found[1].parse::<f64>().unwrap_or(f64::NAN);
        groups.entry(hash).or_default().push(Batch { just_moved: just_moved.contains(&name), name, moved_at });
    }
    let now = now_ms() as f64;
    let (mut kept, mut spare) = (Vec::new(), Vec::new());
    for mut group in groups.into_values() {
        let crowded = group.len() > KEEP_PER_PATH;
        group.sort_by(newest_first);
        let mut extras = Vec::new();
        let mut held = 0;
        for batch in group {
            let path = root.join(&batch.name);
            if held >= KEEP_PER_PATH {
                let spared = young(&batch, now)
                    || match attempt(&out, || in_use(root, &batch.name)) {
                        Ok(busy) => busy,
                        Err(error) => {
                            note(&mut out, &error);
                            continue;
                        }
                    };
                if spared {
                    extras.push(batch);
                } else {
                    match attempt(&out, || remove(&path)) {
                        Ok(()) => out.removed += 1,
                        Err(error) => note(&mut out, &error),
                    }
                }
                continue;
            }
            if crowded {
                match attempt(&out, || std::fs::symlink_metadata(&path)) {
                    Ok(meta) if !meta.is_dir() => continue,
                    Ok(_) => {}
                    Err(error) => {
                        note(&mut out, &error);
                        continue;
                    }
                }
                match attempt(&out, || std::fs::read_dir(&path).map(|mut held| held.next().is_none())) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        note(&mut out, &error);
                        continue;
                    }
                }
            }
            held += 1;
            if held == 1 {
                kept.push(batch);
            } else {
                extras.push(batch);
            }
        }
        let last_young = extras.iter().rposition(|batch| young(batch, now));
        for (index, batch) in extras.into_iter().enumerate() {
            if Some(index) == last_young {
                kept.push(batch);
            } else {
                spare.push(batch);
            }
        }
    }
    let mut over = (kept.len() + spare.len()).saturating_sub(MOST_BATCHES);
    let mut old: Vec<Batch> = kept.into_iter().filter(|batch| !batch.just_moved && !young(batch, now)).collect();
    spare.sort_by(newest_first);
    old.sort_by(newest_first);
    let mut busy = Vec::new();
    for batch in spare.into_iter().rev().chain(old.into_iter().rev()) {
        if over == 0 {
            break;
        }
        match attempt(&out, || in_use(root, &batch.name)) {
            Ok(true) => {
                busy.push(batch);
                continue;
            }
            Ok(false) => match attempt(&out, || remove(&root.join(&batch.name))) {
                Ok(()) => out.removed += 1,
                Err(error) => note(&mut out, &error),
            },
            Err(error) => note(&mut out, &error),
        }
        over -= 1;
    }
    for batch in busy.into_iter().take(over) {
        match attempt(&out, || remove(&root.join(&batch.name))) {
            Ok(()) => out.removed += 1,
            Err(error) => note(&mut out, &error),
        }
    }
    out
}

fn trim_enabled() -> bool {
    match crate::config::growthbook_feature(TRIM_FLAG) {
        None => true,
        Some(Value::Bool(on)) => on,
        Some(Value::Null) => false,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn queue_trim(root: &Path, moved: String) {
    let mut trims = TRIMS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(queued) = trims.get_mut(root) {
        queued.get_or_insert_with(Default::default).insert(moved);
        return;
    }
    trims.insert(root.to_path_buf(), Some(std::collections::HashSet::from([moved])));
    drop(trims);
    let owned = root.to_path_buf();
    let spawned = std::thread::Builder::new().name("skills-sync-trash-trim".into()).spawn(move || loop {
        let next = {
            let mut trims = TRIMS.lock().unwrap_or_else(|error| error.into_inner());
            match trims.get_mut(&owned).and_then(Option::take) {
                Some(next) => next,
                None => {
                    trims.remove(&owned);
                    return;
                }
            }
        };
        if trim_enabled() {
            trim(&owned, &next);
        }
    });
    if spawned.is_err() {
        TRIMS.lock().unwrap_or_else(|error| error.into_inner()).remove(root);
    }
}
