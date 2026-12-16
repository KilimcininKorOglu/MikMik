use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{json, Value};

use crate::config;

const CHUNK: usize = 64 * 1024;

pub(super) fn prompts(limit: usize) -> Vec<(String, Value)> {
    prompts_in(&config::history_path(), &config::config_dir(), limit, CHUNK)
}

fn prompts_in(path: &Path, config_dir: &Path, limit: usize, chunk: usize) -> Vec<(String, Value)> {
    let mut newest_first: Vec<(String, Value)> = Vec::new();
    if limit == 0 {
        return newest_first;
    }
    let Ok(mut file) = File::open(path) else {
        return newest_first;
    };
    let Ok(mut end) = file.seek(SeekFrom::End(0)) else {
        return newest_first;
    };
    // The bytes after the last newline read so far: the start of a row
    // whose head is still to be read (the whole row once `end` is 0).
    let mut pending: Vec<u8> = Vec::new();
    let take = |line: &[u8], out: &mut Vec<(String, Value)>| -> bool {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(row) = row(line, config_dir) {
            if out.last() != Some(&row) {
                out.push(row);
            }
        }
        out.len() >= limit
    };
    while end > 0 {
        let start = end.saturating_sub(chunk as u64);
        let mut read = vec![0u8; (end - start) as usize];
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut read).is_err() {
            return Vec::new();
        }
        read.extend_from_slice(&pending);
        end = start;
        let mut tail = read.len();
        while let Some(newline) = read[..tail].iter().rposition(|byte| *byte == b'\n') {
            if take(&read[newline + 1..tail], &mut newest_first) {
                newest_first.reverse();
                return newest_first;
            }
            tail = newline;
        }
        read.truncate(tail);
        pending = read;
    }
    take(&pending, &mut newest_first);
    newest_first.reverse();
    newest_first
}

fn row(line: &[u8], config_dir: &Path) -> Option<(String, Value)> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let display = value.get("display")?.as_str().filter(|text| !text.trim().is_empty() && !text.starts_with('/'))?;
    let pasted = value.get("pastedContents").map_or_else(|| json!({}), |pasted| crate::paste_store::resolve(config_dir, pasted));
    Some((display.to_string(), pasted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(path: &Path, config_dir: &Path, limit: usize) -> Vec<(String, Value)> {
        let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
        let mut out: Vec<(String, Value)> = text.lines().filter_map(|line| row(line.as_bytes(), config_dir)).collect();
        out.dedup();
        let start = out.len().saturating_sub(limit);
        out.split_off(start)
    }

    fn entry(display: &str, paste: Option<&str>) -> String {
        let pasted = match paste {
            Some(text) => json!({"1": {"id": 1, "type": "text", "content": text}}),
            None => json!({}),
        };
        json!({"display": display, "pastedContents": pasted, "timestamp": 1, "project": "/p"}).to_string()
    }

    #[test]
    fn reading_from_the_end_keeps_what_reading_the_whole_file_does() {
        let dir = std::env::temp_dir().join(format!("history-tail-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        let mut rows = Vec::new();
        for index in 0..400 {
            let display = format!("prompt {} ✓ {}", index / 3, "x".repeat(index % 17));
            rows.push(entry(&display, (index % 5 == 0).then_some("pasted")));
            if index % 7 == 0 {
                rows.push(entry(&display, (index % 5 == 0).then_some("pasted")));
                rows.push(entry("/compact", None));
                rows.push(entry("   ", None));
                rows.push("not json".to_string());
                rows.push(String::new());
            }
            if index % 11 == 0 {
                rows.push(entry(&display, Some("another paste")));
            }
        }
        for (ending, last_newline) in [("\n", true), ("\r\n", true), ("\n", false)] {
            let mut text = rows.join(ending);
            if last_newline {
                text.push_str(ending);
            }
            std::fs::write(&path, &text).unwrap();
            for limit in [0, 1, 2, 7, 200, 1000] {
                let expected = whole(&path, &dir, limit);
                for chunk in [1, 3, 64, 1000, CHUNK] {
                    assert_eq!(prompts_in(&path, &dir, limit, chunk), expected, "limit {limit} chunk {chunk} ending {ending:?} {last_newline}");
                }
            }
        }
        assert!(!whole(&path, &dir, 200).is_empty());
        assert!(prompts_in(&dir.join("absent.jsonl"), &dir, 200, CHUNK).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
