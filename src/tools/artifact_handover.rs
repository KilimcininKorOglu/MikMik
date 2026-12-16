use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use sha2::{Digest, Sha256};

use super::artifact_frame::{record_read_through, version_order, viewed_by, viewed_version, Observer};

struct Handover {
    slug: String,
    ver: String,
    mtime_ms: i64,
    total_lines: usize,
    unterminated: bool,
    content_hash: String,
    bytes: usize,
    required_lines: usize,
    lines_returned: HashMap<String, Vec<(usize, usize)>>,
    completed_by: HashSet<String>,
    handed_to: HashSet<String>,
    unrecordable_by: HashSet<String>,
    persist_id: String,
    confirms_resend_for: HashMap<String, String>,
}

impl Handover {
    fn superseded(&self) -> bool {
        viewed_version(&self.slug).is_some_and(|seen| seen != self.ver && version_order(&seen, &self.ver).unwrap_or(0) > 0)
    }
}

static PENDING: LazyLock<Mutex<HashMap<PathBuf, Handover>>> = LazyLock::new(Mutex::default);

fn pending<T>(f: impl FnOnce(&mut HashMap<PathBuf, Handover>) -> T) -> T {
    let mut guard = PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

pub(super) struct Shape {
    pub lines: usize,
    pub unterminated: bool,
    pub overlong: Vec<(usize, usize, usize)>,
}

pub(super) fn shape(html: &str) -> Shape {
    let budget = super::files::read_max_tokens() as f64 / 4.0;
    let mut lines = 0;
    let mut overlong = Vec::new();
    let mut start = 0;
    loop {
        let end = html[start..].find('\n').map_or(html.len(), |at| start + at);
        lines += 1;
        let tokens = (html[start..end].encode_utf16().count() as f64 / 4.0).round();
        if tokens > budget {
            overlong.push((lines, start, end));
        }
        if end == html.len() {
            break;
        }
        start = end + 1;
    }
    Shape { lines, unterminated: !html.ends_with('\n'), overlong }
}

pub(super) fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub(super) use crate::util::plural_s as plural;

pub(super) fn describe(html: &str, ver: &str, shape: &Shape, sent: Option<&str>, recorded: bool, line_count: bool) -> String {
    let counted = if shape.unterminated { shape.lines } else { shape.lines - 1 };
    let base = format!(
        "version {ver}: {} bytes{}",
        grouped(html.len()),
        if line_count { format!(", {} {}", grouped(counted), plural(counted, "line")) } else { String::new() }
    );
    if shape.overlong.is_empty() {
        return format!("{base}, {} short enough to Read with offset/limit", if line_count { "each" } else { "every line" });
    }
    let sent = sent.filter(|_| shape.overlong.len() <= 32).map(|sent| sent.replace("\r\n", "\n"));
    let sent_lines: Option<std::collections::HashSet<String>> = sent.as_ref().map(|sent| {
        let unwrapped = super::artifact_page::unwrap_page(sent).ok();
        sent.split('\n').chain(unwrapped.iter().flat_map(|page| page.split('\n'))).map(str::to_string).collect()
    });
    let verdicts: Vec<(usize, usize, Option<bool>)> = shape
        .overlong
        .iter()
        .map(|&(line, start, end)| {
            let text = &html[start..end];
            let same = sent_lines.as_ref().map(|lines| lines.contains(text.strip_suffix('\r').unwrap_or(text)));
            (line, text.encode_utf16().count(), same)
        })
        .collect();
    let (shown, rest) = verdicts.split_at(verdicts.len().min(3));
    let differing: Vec<usize> = rest.iter().filter(|(_, _, same)| *same == Some(false)).map(|(line, _, _)| *line).collect();
    let all_same = !rest.is_empty() && rest.iter().all(|(_, _, same)| *same == Some(true));
    let named: Vec<String> = differing.iter().take(8).map(|line| grouped(*line)).collect();
    let unnamed = differing.len() - named.len();
    let tally = if differing.is_empty() {
        if all_same { ", none differing from what you sent".to_string() } else { String::new() }
    } else {
        format!(
            ", of which {} {}{} {} from what you sent",
            plural(differing.len(), "line"),
            named.join(", "),
            if unnamed > 0 { format!(" and {} more", grouped(unnamed)) } else { String::new() },
            if differing.len() == 1 { "differs" } else { "differ" }
        )
    };
    let line = |(line, chars, same): &(usize, usize, Option<bool>)| {
        format!(
            "line {} ({} characters{})",
            grouped(*line),
            grouped(*chars),
            match same {
                Some(false) => ", which differs from the content you sent",
                Some(true) => ", identical to a line you sent",
                None => "",
            }
        )
    };
    let more = if rest.is_empty() {
        String::new()
    } else {
        format!(", or {} more such {}{tally}", grouped(rest.len()), plural(rest.len(), "line"))
    };
    format!(
        "{base}; a single Read may not return {}{more}{}",
        shown.iter().map(line).collect::<Vec<_>>().join(", or "),
        if recorded { " \u{2014} no whole Read of it is needed: Read the lines you need with offset/limit, and take those long lines from the saved file, never from your own copy" } else { "" }
    )
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Outcome {
    Held,
    Unexaminable,
    Unverifiable,
    Pending,
}

fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

fn hash(text: &[u8]) -> String {
    format!("{:x}", Sha256::digest(text))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn register(path: &Path, persist_id: &str, html: &str, slug: &str, ver: &str, by: &Observer, held_skips_read: bool, confirms_resend: bool) -> Outcome {
    let agent = by.agent.as_str();
    let shape = shape(html);
    let held = viewed_by(slug, ver, agent) && held_skips_read;
    let fallback = if held { Outcome::Held } else { Outcome::Unverifiable };
    let Some(mtime_ms) = modified_ms(path) else {
        return if held { Outcome::Held } else { Outcome::Unexaminable };
    };
    let content_hash = hash(html.as_bytes());
    pending(|entries| {
        let current = entries.get_mut(path).filter(|entry| entry.slug == slug && entry.ver == ver && entry.content_hash == content_hash);
        if let Some(entry) = current {
            entry.mtime_ms = mtime_ms;
            if !shape.overlong.is_empty() {
                return fallback;
            }
            entry.handed_to.insert(agent.to_string());
            if held {
                entry.completed_by.insert(agent.to_string());
                return Outcome::Held;
            }
            if confirms_resend {
                entry.confirms_resend_for.insert(agent.to_string(), by.batch.clone());
            } else {
                entry.confirms_resend_for.remove(agent);
            }
            entry.completed_by.remove(agent);
            return if entry.unrecordable_by.contains(agent) { Outcome::Unverifiable } else { Outcome::Pending };
        }
        if !shape.overlong.is_empty() {
            return fallback;
        }
        let mut unrecordable_by = HashSet::new();
        entries.retain(|_, entry| {
            if entry.slug != slug {
                return true;
            }
            unrecordable_by.extend(entry.unrecordable_by.drain());
            false
        });
        let unrecordable = unrecordable_by.contains(agent);
        let unterminated = !html.ends_with('\n');
        entries.insert(
            path.to_path_buf(),
            Handover {
                slug: slug.to_string(),
                ver: ver.to_string(),
                mtime_ms,
                total_lines: shape.lines,
                unterminated,
                content_hash,
                bytes: html.len(),
                required_lines: if unterminated { shape.lines } else { shape.lines - 1 },
                lines_returned: HashMap::new(),
                completed_by: if held { HashSet::from([agent.to_string()]) } else { HashSet::new() },
                handed_to: HashSet::from([agent.to_string()]),
                unrecordable_by,
                persist_id: persist_id.to_string(),
                confirms_resend_for: if confirms_resend { HashMap::from([(agent.to_string(), by.batch.clone())]) } else { HashMap::new() },
            },
        );
        if held {
            Outcome::Held
        } else if unrecordable {
            Outcome::Unverifiable
        } else {
            Outcome::Pending
        }
    })
}

pub(super) fn persist_id(slug: &str, ver: &str, base: &str) -> (String, Option<PathBuf>) {
    let found = pending(|entries| {
        entries.iter().find(|(_, entry)| entry.slug == slug && entry.ver == ver).map(|(path, entry)| (path.clone(), entry.mtime_ms, entry.persist_id.clone()))
    });
    let Some((path, mtime_ms, id)) = found else {
        return (base.to_string(), None);
    };
    match modified_ms(&path) {
        Some(now) if now != mtime_ms => {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64);
            (format!("{base}-{}", base36(stamp)), Some(path))
        }
        _ => (id, None),
    }
}

fn base36(mut value: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((value % 36) as u32, 36).expect("base 36 digit"));
        value /= 36;
        if value == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}

pub(super) fn edited_note(edited: Option<&Path>) -> String {
    edited.map_or(String::new(), |path| {
        format!(" (saved afresh: the copy at {} was modified after it was saved, so Reads of it no longer count)", path.display())
    })
}

pub(super) fn refresh(path: &Path, html: &str) {
    let content_hash = hash(html.as_bytes());
    let mtime_ms = modified_ms(path);
    pending(|entries| {
        let Some(entry) = entries.get_mut(path) else {
            return;
        };
        if entry.content_hash != content_hash {
            entries.remove(path);
            return;
        }
        if let Some(mtime_ms) = mtime_ms {
            entry.mtime_ms = mtime_ms;
        }
    });
}

pub(super) fn discard(path: &Path) {
    pending(|entries| entries.remove(path));
    let _ = std::fs::remove_file(path);
}

fn merged(ranges: impl IntoIterator<Item = (usize, usize)>) -> Vec<(usize, usize)> {
    let mut sorted: Vec<(usize, usize)> = ranges.into_iter().collect();
    sorted.sort_by_key(|range| range.0);
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (start, end) in sorted {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

fn covers(ranges: &[(usize, usize)], required: usize) -> bool {
    ranges.first().is_some_and(|first| first.0 == 0 && first.1 >= required)
}

fn unread(ranges: &[(usize, usize)], required: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut reached = 0;
    for &(start, end) in &merged(ranges.iter().copied()) {
        if start > reached {
            out.push((reached + 1, start.min(required)));
        }
        reached = reached.max(end);
        if reached >= required {
            break;
        }
    }
    if reached < required {
        out.push((reached + 1, required));
    }
    out
}

fn coverage(lines: usize, unterminated: bool, unread: &[(usize, usize)]) -> String {
    let missing: usize = unread.iter().map(|(start, end)| end - start + 1).sum();
    let mut text = format!("{lines} {}", plural(lines, "line"));
    if unterminated {
        text.push_str(&format!(
            "; the last has no trailing newline, so `wc -l` reports {} \u{2014} Read through line {lines} and leave the file as it is",
            lines.saturating_sub(1)
        ));
    }
    if missing > 0 && missing < lines {
        let ranges: Vec<String> = unread.iter().map(|&(start, end)| if start == end { start.to_string() } else { format!("{start}-{end}") }).collect();
        text.push_str(&format!("; you have not yet Read {} {}", plural(missing, "line"), ranges.join(", ")));
    }
    text
}

fn handed<'a>(entries: &'a mut HashMap<PathBuf, Handover>, slug: &str, ver: Option<&str>, agent: &str, ignore_hold: bool) -> Option<(&'a PathBuf, &'a mut Handover)> {
    let (path, entry) = entries.iter_mut().find(|(_, entry)| {
        entry.slug == slug
            && ver.map_or(true, |ver| entry.ver == ver)
            && entry.handed_to.contains(agent)
            && !entry.completed_by.contains(agent)
            && !entry.unrecordable_by.contains(agent)
    })?;
    (!entry.superseded() && (ignore_hold || !viewed_by(slug, &entry.ver, agent))).then_some((path, entry))
}

impl Handover {
    fn coverage_for(&self, agent: &str) -> (String, bool) {
        let read = self.lines_returned.get(agent).map_or(&[][..], Vec::as_slice);
        let missing = unread(read, self.required_lines);
        (coverage(self.required_lines, self.unterminated, &missing), !missing.is_empty())
    }
}

pub(super) fn coverage_note(slug: &str, ver: Option<&str>, ignore_hold: bool, agent: &str) -> String {
    pending(|entries| handed(entries, slug, ver, agent, ignore_hold).map_or(String::new(), |(_, entry)| format!(" ({})", entry.coverage_for(agent).0)))
}

pub(super) struct HandedSource {
    pub path: PathBuf,
    pub coverage: String,
    pub unread: bool,
    pub changed: bool,
}

pub(super) fn handed_source(slug: &str, ver: &str, agent: &str) -> Option<HandedSource> {
    let (path, recorded_mtime, (coverage, unread)) =
        pending(|entries| handed(entries, slug, Some(ver), agent, false).map(|(path, entry)| (path.clone(), entry.mtime_ms, entry.coverage_for(agent))))?;
    let changed = match std::fs::metadata(&path) {
        Ok(_) => modified_ms(&path).is_some_and(|now| now != recorded_mtime),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    Some(HandedSource { path, coverage, unread, changed })
}

pub(super) fn confirm_resend(slug: &str, ver: &str, agent: &str, batch: &str) {
    pending(|entries| {
        if let Some((_, entry)) = handed(entries, slug, Some(ver), agent, false) {
            entry.confirms_resend_for.insert(agent.to_string(), batch.to_string());
        }
    });
}

pub(super) fn resend_unconfirmed(slug: &str, ver: &str, agent: &str, refused_batch: Option<&str>) -> bool {
    pending(|entries| {
        handed(entries, slug, Some(ver), agent, false).is_some_and(|(_, entry)| {
            refused_batch.is_none() || entry.confirms_resend_for.get(agent).is_some_and(|batch| Some(batch.as_str()) != refused_batch)
        })
    })
}

pub(crate) struct ReadNote {
    pub viewed: Option<(String, String)>,
    pub note: Option<String>,
}

pub(crate) fn on_read(path: &Path, first_line: usize, line_count: usize, total_lines: usize, mtime_ms: i64, by: &Observer) -> ReadNote {
    let none = ReadNote { viewed: None, note: None };
    let agent = by.agent.as_str();
    let snapshot = pending(|entries| {
        let entry = entries.get(path).filter(|entry| !entry.completed_by.contains(agent))?;
        if entry.superseded() {
            entries.remove(path);
            return None;
        }
        Some((entry.mtime_ms, entry.total_lines, entry.bytes, entry.content_hash.clone()))
    });
    let Some((recorded_mtime, recorded_lines, bytes, content_hash)) = snapshot else {
        return none;
    };
    if line_count == 0 || mtime_ms != recorded_mtime || total_lines != recorded_lines {
        return none;
    }
    let holds = match std::fs::read(path) {
        Ok(data) if data.len() == bytes && hash(&data) == content_hash => true,
        Ok(_) => {
            pending(|entries| entries.remove(path));
            return none;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            pending(|entries| entries.remove(path));
            return none;
        }
        Err(_) => false,
    };
    let outcome = pending(|entries| {
        let entry = entries.get_mut(path)?;
        let read = merged(entry.lines_returned.get(agent).into_iter().flatten().copied().chain([(first_line, first_line + line_count)]));
        let complete = covers(&read, entry.required_lines);
        let recordable = !entry.unrecordable_by.contains(agent);
        let still_asked = recordable && entry.handed_to.contains(agent) && !viewed_by(&entry.slug, &entry.ver, agent);
        let note = (!complete && still_asked).then(|| {
            format!(
                "[This file is the saved source of artifact {} at version {} ({}); that version counts as viewed only once you have Read every line of it.]",
                entry.slug,
                entry.ver,
                coverage(entry.required_lines, entry.unterminated, &unread(&read, entry.required_lines))
            )
        });
        let viewed = (complete && holds && recordable).then(|| (entry.slug.clone(), entry.ver.clone()));
        if holds && complete {
            entry.lines_returned.remove(agent);
            entry.completed_by.insert(agent.to_string());
        } else {
            entry.lines_returned.insert(agent.to_string(), read);
        }
        Some((holds && complete, entry.slug.clone(), entry.ver.clone(), viewed, note, entry.confirms_resend_for.get(agent).cloned()))
    });
    let Some((commit, slug, ver, viewed, note, confirms)) = outcome else {
        return none;
    };
    if commit {
        let superseded = pending(|entries| match entries.get(path) {
            Some(entry) if entry.superseded() => {
                entries.remove(path);
                true
            }
            _ => false,
        });
        if !superseded {
            record_read_through(&slug, &ver, by, confirms.as_deref());
        }
    }
    ReadNote { viewed, note }
}

pub(crate) fn is_pending(path: &Path) -> bool {
    pending(|entries| entries.contains_key(path))
}
