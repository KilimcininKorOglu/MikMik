use crate::util::string_enum;
use std::io::Read;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{json, Value};

use super::{js, RECORDINGS_DIR};
use crate::plugin_eval::{is_missing, vet_repo_path, Refusal};

pub(crate) const RECORDING_LIMIT: u64 = 262_144;
pub(crate) const ANSWER_LIMIT: usize = 49_152;
pub(crate) const PIN_LIMIT: usize = 2000;
const ADOPT_FILE: &str = "ADOPT.txt";
pub(crate) const ADOPT_EXPLAINER: &str = "To replay one on later runs (no model call), copy the file into the .replay/ directory shown after it - the one beside the mock that produced it. Each line carries the sha256 of the file as written; check the copy you take against the hash printed to the terminal (this file sits where the workload could still write):";

fn recording_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else { return false };
    let Some((tool, hash)) = stem.rsplit_once('-') else { return false };
    !tool.is_empty()
        && tool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && hash.len() == 64
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Verdict {
        Ok = "ok",
        ToolError = "tool_error",
        Abort = "abort",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HistoryEntry {
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) input: Value,
    pub(crate) verdict: Verdict,
    pub(crate) output: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Recording {
    pub(crate) server: String,
    pub(crate) file: String,
    pub(crate) json: String,
    pub(crate) answer_hash: String,
    pub(crate) adopt_dir: PathBuf,
}

impl Recording {
    pub(crate) fn to_json(&self) -> Value {
        json!({"server": self.server, "file": self.file, "json": self.json, "answerHash": self.answer_hash, "adoptDir": self.adopt_dir.to_string_lossy()})
    }
}

fn canonical(value: &Value) -> Result<String, String> {
    js::canonical(value)
}

pub(crate) fn recording_key(server: &str, tool: &str, input: &Value, mock_hash: &str, prompt: &str, history: &[HistoryEntry]) -> Result<String, String> {
    let mut lines = Vec::with_capacity(history.len());
    for entry in history {
        let item = json!([entry.tool, canonical(&entry.input)?, entry.verdict.as_str(), entry.output]);
        lines.push(js::stringify(&item));
    }
    let history_hash = js::sha256_hex(lines.join("\n"));
    let prompt_hash = js::sha256_hex(prompt.replace("\r\n", "\n"));
    Ok(js::sha256_hex([server, tool, &canonical(input)?, mock_hash, &prompt_hash, &history_hash].join(" ")))
}

pub(crate) fn recording_file(tool: &str, hash: &str) -> Result<String, String> {
    let plain_tool = !tool.is_empty() && tool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let plain_hash = !hash.is_empty() && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !plain_tool || !plain_hash {
        return Err("recording name components must be plain segments".into());
    }
    Ok(format!("{tool}-{hash}.json"))
}

pub(crate) fn read_recording(dir: &Path, name: &str) -> Option<Vec<u8>> {
    let mocks_dir = dir.parent().and_then(Path::parent)?;
    let path = dir.join(name);
    let relative = path.strip_prefix(mocks_dir).ok()?.to_string_lossy().into_owned();
    vet_repo_path(mocks_dir, &relative, "mock replay recording", &[]).ok()?;
    use crate::platform::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > RECORDING_LIMIT {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.by_ref().take(meta.len()).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

pub(crate) fn pin_recordings(dir: &Path, notes: &mut Vec<String>) -> IndexMap<String, String> {
    let mut pinned = IndexMap::new();
    let Some(mocks_dir) = dir.parent().and_then(Path::parent) else { return pinned };
    let Ok(relative) = dir.strip_prefix(mocks_dir) else { return pinned };
    if vet_repo_path(mocks_dir, &relative.to_string_lossy(), "mock replay recordings", &[]).is_err() {
        return pinned;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return pinned };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| recording_name(name)).collect();
    names.sort();
    if names.len() > PIN_LIMIT {
        let server = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let parent = dir.parent().and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        notes.push(format!("mocks: {parent}/{server} holds {} recordings; only the first {PIN_LIMIT} are pinned for replay \u{2014} prune ones no case reaches any more", names.len()));
    }
    for name in names.into_iter().take(PIN_LIMIT) {
        if let Some(bytes) = read_recording(dir, &name) {
            pinned.insert(name, js::sha256_hex(&bytes));
        }
    }
    pinned
}

pub(crate) fn replay(dir: &Path, tool: &str, hash: &str, pinned: &IndexMap<String, String>) -> Option<(Verdict, String)> {
    let name = recording_file(tool, hash).ok()?;
    let expected = pinned.get(&name)?;
    let bytes = read_recording(dir, &name)?;
    if &js::sha256_hex(&bytes) != expected {
        return None;
    }
    let value: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    let object = value.as_object()?;
    let output = object.get("output")?.as_str()?;
    let verdict = Verdict::parse(object.get("verdict")?.as_str()?)?;
    object.get("recordedAt")?.as_str()?;
    if !object.get("model").is_some_and(|model| model.is_null() || model.is_string()) {
        return None;
    }
    (js::units(output) <= ANSWER_LIMIT).then(|| (verdict, output.to_string()))
}

pub(crate) fn recording_json(input: &Value, output: &str, verdict: Verdict, recorded_at: &str, model: Option<&str>) -> String {
    let mut object = serde_json::Map::new();
    object.insert("input".into(), input.clone());
    object.insert("output".into(), json!(output));
    object.insert("verdict".into(), json!(verdict.as_str()));
    object.insert("recordedAt".into(), json!(recorded_at));
    object.insert("model".into(), model.map_or(Value::Null, |model| json!(model)));
    format!("{}\n", js::stringify_pretty(&Value::Object(object)))
}

fn only_adoption_files(dir: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(error) if is_missing(&error) => return Ok(false),
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ADOPT_FILE && kind.is_file() {
            continue;
        }
        if !kind.is_dir() {
            return Ok(false);
        }
        for inner in std::fs::read_dir(entry.path())? {
            let inner = inner?;
            if !recording_name(&inner.file_name().to_string_lossy()) || !inner.file_type()?.is_file() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn holds(path: &Path, text: &str) -> bool {
    use crate::platform::OpenOptionsExt;
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW).open(path) else { return false };
    let Ok(meta) = file.metadata() else { return false };
    if !meta.is_file() || meta.len() != text.len() as u64 {
        return false;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).is_ok() && bytes == text.as_bytes()
}

fn io_refusal(error: std::io::Error) -> Refusal {
    Refusal::plain(error.to_string()).with_code(crate::plugin_eval::errno_code(&error))
}

fn escapes(message: String) -> Refusal {
    Refusal::plain(message)
}

pub(crate) fn adopt_recordings(results_dir: &Path, runs: &[&[Recording]], served_mocks: bool, fresh_dir: bool) -> Result<Vec<String>, Refusal> {
    use crate::plugin_eval::trust::display_path;
    let target = results_dir.join(RECORDINGS_DIR);
    vet_repo_path(results_dir, RECORDINGS_DIR, "mock recordings", &[])?;
    if !served_mocks {
        return match std::fs::symlink_metadata(&target) {
            Err(error) if is_missing(&error) => Ok(Vec::new()),
            Err(error) => Err(io_refusal(error)),
            Ok(_) => Err(escapes(format!("{} was not written by this run (it served no mocks) \u{2014} nothing there is to be adopted", display_path(&target.to_string_lossy())))),
        };
    }
    struct Adopted<'a> {
        recording: &'a Recording,
        adopt_dirs: IndexMap<PathBuf, ()>,
    }
    let mut adopted: IndexMap<PathBuf, Adopted> = IndexMap::new();
    for run in runs {
        let mut conflicted = std::collections::HashSet::new();
        for recording in run.iter() {
            if conflicted.contains(&recording.server) {
                continue;
            }
            let relative = Path::new(RECORDINGS_DIR).join(&recording.server).join(&recording.file);
            match adopted.get_mut(&relative) {
                None => {
                    let mut adopt_dirs = IndexMap::new();
                    adopt_dirs.insert(recording.adopt_dir.clone(), ());
                    adopted.insert(relative, Adopted { recording, adopt_dirs });
                }
                Some(existing) if existing.recording.answer_hash == recording.answer_hash => {
                    existing.adopt_dirs.insert(recording.adopt_dir.clone(), ());
                }
                Some(_) => {
                    conflicted.insert(recording.server.clone());
                }
            }
        }
    }
    if !fresh_dir && only_adoption_files(&target).map_err(io_refusal)? {
        std::fs::remove_dir_all(&target).map_err(io_refusal)?;
    }
    {
        use crate::platform::DirBuilderExt;
        if let Err(error) = std::fs::DirBuilder::new().mode(0o755).create(&target) {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                return Err(escapes(format!("{} already exists and was not written by this run \u{2014} nothing there is to be adopted; remove it and rerun", target.display())));
            }
            return Err(io_refusal(error));
        }
    }
    if adopted.is_empty() {
        std::fs::remove_dir(&target).map_err(io_refusal)?;
        return Ok(Vec::new());
    }
    let mut listing = Vec::new();
    for (relative, entry) in &adopted {
        listing.push(format!("{}  sha256={}", display_path(&results_dir.join(relative).to_string_lossy()), js::sha256_hex(&entry.recording.json)));
        for dir in entry.adopt_dirs.keys() {
            listing.push(format!("    -> {}", display_path(&format!("{}{}", dir.to_string_lossy(), std::path::MAIN_SEPARATOR))));
        }
    }
    let write_all = || -> Result<(), Refusal> {
        let mut servers: IndexMap<String, ()> = IndexMap::new();
        for (relative, entry) in &adopted {
            if !servers.contains_key(&entry.recording.server) {
                let mut created = Vec::new();
                let segments = [RECORDINGS_DIR.to_string(), entry.recording.server.clone()];
                crate::plugin_eval::target::make_output_base(results_dir, &segments, &mut created, &mut Default::default())
                    .map_err(|error| Refusal::plain(error.to_string()))?;
                servers.insert(entry.recording.server.clone(), ());
            }
            crate::plugin_eval::results::write_output(&results_dir.join(relative), &entry.recording.json, true)?;
        }
        let mut expected: IndexMap<PathBuf, Vec<String>> = IndexMap::new();
        expected.insert(target.clone(), servers.keys().cloned().collect());
        for (relative, entry) in &adopted {
            let file = relative.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            expected.entry(target.join(&entry.recording.server)).or_default().push(file);
        }
        for (dir, names) in &expected {
            let is_dir = std::fs::symlink_metadata(dir).map_err(io_refusal)?.is_dir();
            if !is_dir {
                return Err(escapes(format!("{} is no longer the directory this run created \u{2014} something else is writing into {}", display_path(&dir.to_string_lossy()), display_path(&target.to_string_lossy()))));
            }
            for found in std::fs::read_dir(dir).map_err(io_refusal)? {
                let found = found.map_err(io_refusal)?.file_name().to_string_lossy().into_owned();
                if !names.contains(&found) {
                    return Err(escapes(format!("{} was not written by this run \u{2014} something else is writing into {}", display_path(&dir.join(&found).to_string_lossy()), display_path(&target.to_string_lossy()))));
                }
            }
        }
        for (relative, entry) in &adopted {
            let path = results_dir.join(relative);
            if !holds(&path, &entry.recording.json) {
                return Err(escapes(format!("{} no longer holds what this run wrote \u{2014} something else is writing into {}", display_path(&path.to_string_lossy()), display_path(&target.to_string_lossy()))));
            }
        }
        crate::plugin_eval::results::write_output(&target.join(ADOPT_FILE), &format!("{ADOPT_EXPLAINER}\n\n{}\n", listing.join("\n")), true)
    };
    if let Err(error) = write_all() {
        let _ = std::fs::remove_dir_all(&target);
        return Err(error);
    }
    let count = adopted.len();
    let mut lines = vec![format!("{count} new agent-mock {} under {} (listed in ADOPT.txt there). {ADOPT_EXPLAINER}", js::plural(count, "recording", "recordings"), target.display())];
    lines.extend(listing.into_iter().map(|line| format!("  {line}")));
    Ok(lines)
}

impl Recording {
    pub(crate) fn from_json(value: &Value) -> Option<Recording> {
        Some(Recording {
            server: value.get("server")?.as_str()?.to_string(),
            file: value.get("file")?.as_str()?.to_string(),
            json: value.get("json")?.as_str()?.to_string(),
            answer_hash: value.get("answerHash")?.as_str()?.to_string(),
            adopt_dir: PathBuf::from(value.get("adoptDir")?.as_str()?),
        })
    }
}

pub(crate) fn adopt_report_recordings(results_dir: &Path, report: &crate::plugin_eval::results::SuiteReport, fresh_dir: bool) -> Result<Vec<String>, Refusal> {
    let runs: Vec<&crate::plugin_eval::results::RunResult> =
        report.cases.iter().flat_map(|case| case.runs.iter().chain(case.runs_without.iter().flatten())).collect();
    let served_mocks = runs.iter().any(|run| {
        run.mocks.as_ref().and_then(|mocks| mocks.get("servers")).and_then(Value::as_array).is_some_and(|servers| servers.iter().any(|server| server.get("withheld") != Some(&Value::Bool(true))))
    });
    let recordings: Vec<Vec<Recording>> = runs
        .iter()
        .map(|run| run.mock_recordings.iter().flatten().filter_map(Recording::from_json).collect())
        .collect();
    let slices: Vec<&[Recording]> = recordings.iter().map(Vec::as_slice).collect();
    adopt_recordings(results_dir, &slices, served_mocks, fresh_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::mocks::load::tests::{put, scratch};

    #[test]
    fn keys_hash_canonical_inputs_and_history() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":[1.0,{"y":2,"x":1}]}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":[1,{"x":1,"y":2}],"b":1.0}"#).unwrap();
        let history = vec![HistoryEntry { server: "gh".into(), tool: "list".into(), input: json!({}), verdict: Verdict::Ok, output: "[]".into() }];
        let key_a = recording_key("gh", "get", &a, "0123456789abcdef", "Prompt\r\nline", &history).unwrap();
        let key_b = recording_key("gh", "get", &b, "0123456789abcdef", "Prompt\nline", &history).unwrap();
        assert_eq!(key_a, key_b);
        assert_ne!(key_a, recording_key("gh", "get", &b, "0123456789abcdef", "Prompt\nline", &[]).unwrap());
        let expected_history = js::sha256_hex(r#"["list","{}","ok","[]"]"#);
        let expected = js::sha256_hex(format!("gh get {} 0123456789abcdef {} {expected_history}", r#"{"a":[1,{"x":1,"y":2}],"b":1}"#, js::sha256_hex("Prompt\nline")));
        assert_eq!(key_a, expected);
        assert_eq!(recording_file("get", &key_a).unwrap(), format!("get-{key_a}.json"));
        assert_eq!(recording_file("../x", "ab").unwrap_err(), "recording name components must be plain segments");
    }

    #[test]
    fn pinned_recordings_replay_only_while_unchanged() {
        let root = scratch("replay");
        let dir = root.join("mocks/.replay/gh");
        let key = "a".repeat(64);
        let file = recording_file("get", &key).unwrap();
        let text = recording_json(&json!({"n": 1}), "{\"ok\":true}", Verdict::Ok, "2026-12-08T00:00:00.000Z", Some("haiku"));
        put(&dir.join(&file), &text);
        put(&dir.join("notes.txt"), "x");
        let mut notes = Vec::new();
        let pinned = pin_recordings(&dir, &mut notes);
        assert_eq!(pinned.keys().collect::<Vec<_>>(), [&file]);
        assert_eq!(replay(&dir, "get", &key, &pinned), Some((Verdict::Ok, "{\"ok\":true}".into())));
        put(&dir.join(&file), &text.replace("true", "false"));
        assert_eq!(replay(&dir, "get", &key, &pinned), None);
        assert!(text.starts_with("{\n  \"input\": {\n    \"n\": 1\n  },\n  \"output\""));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn adoption_refuses_a_directory_this_run_did_not_write() {
        let root = scratch("adopt");
        assert_eq!(adopt_recordings(&root, &[], false, true).unwrap(), Vec::<String>::new());
        std::fs::create_dir_all(root.join(RECORDINGS_DIR)).unwrap();
        let refused = adopt_recordings(&root, &[], false, true).unwrap_err().message;
        assert!(refused.ends_with("mock-recordings was not written by this run (it served no mocks) \u{2014} nothing there is to be adopted"), "{refused}");
        std::fs::remove_dir(root.join(RECORDINGS_DIR)).unwrap();
        assert!(adopt_recordings(&root, &[&[]], true, true).unwrap().is_empty());
        assert!(!root.join(RECORDINGS_DIR).exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
