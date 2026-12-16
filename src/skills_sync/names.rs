use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

pub(super) const SYNCED: &str = "synced";
pub(super) const TRASH: &str = ".trash";
pub(super) const STAGING: &str = ".staging";
pub(super) const MANIFEST: &str = "manifest.json";
pub(super) const STAMP: &str = ".last-complete-round";
pub(super) const MARKER_PREFIX: &str = ".bucket-";
pub(super) const UNBOUND: &str = "unbound";
const SIDECAR: &str = ".meta.json";

static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$").expect("valid regex"));
static GENERATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~g(?:[2-9]|[1-9]\d+)$").expect("valid regex"));
static DEVICE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(con|prn|aux|nul|com[0-9\x{B9}\x{B2}\x{B3}]|lpt[0-9\x{B9}\x{B2}\x{B3}])$").expect("valid regex"));
static HAZARD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]+").expect("valid regex"));
static SHORT_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~\d").expect("valid regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NameError {
    Invalid(&'static str),
    LegacyReserved,
}

pub(super) fn is_uuid(text: &str) -> bool {
    UUID.is_match(text)
}

fn trim_end_of<'a>(text: &'a str, chars: &str) -> &'a str {
    text.trim_end_matches(|c| chars.contains(c))
}

fn is_invisible(c: char) -> bool {
    matches!(c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)
}

pub(super) fn fold(text: &str) -> String {
    let visible: String = text.chars().filter(|c| !is_invisible(*c)).map(|c| if c == '\u{1e9e}' { '\u{df}' } else { c }).collect();
    crate::unicode_norm::nfd(&visible).to_uppercase().to_lowercase()
}

pub(super) fn stored_name(text: &str) -> String {
    let lowered = text.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let visible: String = lowered.chars().filter(|c| !is_invisible(*c)).collect();
    let line_start = ['\n', '\r', '\u{2028}', '\u{2029}'].iter().filter_map(|c| visible.rfind(*c).map(|at| at + c.len_utf8())).max().unwrap_or(0);
    let stream_cut = visible[line_start..].find(':').map_or(visible.as_str(), |at| &visible[..line_start + at]);
    let trimmed = trim_end_of(stream_cut, ". ");
    if trimmed.is_empty() { lowered } else { trimmed.to_string() }
}

pub(super) fn dot_entry(name: &str) -> bool {
    stored_name(name).starts_with('.')
}

pub(super) fn bucket_parts(name: &str) -> Option<(&str, &str)> {
    let mut parts = name.split('_');
    let (org, account) = (parts.next()?, parts.next()?);
    (parts.next().is_none() && is_uuid(org) && (account == UNBOUND || is_uuid(account))).then_some((org, account))
}

pub(super) fn is_bucket(name: &str) -> bool {
    bucket_parts(name).is_some()
}

pub(super) fn bucket(org: &str, account: Option<&str>) -> String {
    format!("{}_{}", org.to_lowercase(), account.map_or_else(|| UNBOUND.to_string(), str::to_lowercase))
}

fn sanitized(name: &str) -> Result<String, NameError> {
    let replaced: String = name.chars().map(|c| if "<>:\"|?*\\/".contains(c) { '_' } else { c }).collect();
    let trimmed = trim_end_of(&replaced, ". ");
    if trimmed.is_empty() {
        return Err(NameError::Invalid("synced item name resolves to sync root"));
    }
    Ok(trimmed.to_string())
}

fn device_like(text: &str) -> bool {
    let stem = text.split('.').next().unwrap_or(text);
    SHORT_NAME.is_match(text) || DEVICE.is_match(trim_end_of(stem, " "))
}

pub(super) fn listed_dir(name: &str, root: &Path) -> Result<PathBuf, NameError> {
    let safe = sanitized(name)?;
    let stored = fold(&stored_name(&safe));
    if stored == MANIFEST || stored == STAGING {
        let lower = safe.to_lowercase();
        if lower == MANIFEST || lower == STAGING {
            return Err(NameError::Invalid("synced item name resolves to reserved path"));
        }
        return Err(NameError::LegacyReserved);
    }
    if device_like(&stored) {
        if device_like(&safe.to_lowercase()) {
            return Err(NameError::Invalid("synced item name resolves to reserved path"));
        }
        return Err(NameError::LegacyReserved);
    }
    Ok(root.join(safe))
}

pub(super) fn dir_for(root: &Path, name: &str) -> Result<PathBuf, NameError> {
    let safe = sanitized(name)?;
    if HAZARD.replace_all(&safe, " ") != safe {
        return Err(NameError::Invalid("synced item name contains display-hazard characters"));
    }
    let folded = fold(&safe);
    if dot_entry(&safe) || folded.ends_with(SIDECAR) || GENERATION.is_match(&folded) || is_bucket(&folded) {
        return Err(NameError::Invalid("synced item name resolves to reserved path"));
    }
    listed_dir(name, root)
}

pub(super) fn dir_name(root: &Path, name: &str) -> Option<String> {
    dir_for(root, name).ok().and_then(|dir| dir.file_name().map(|name| name.to_string_lossy().into_owned()))
}

pub(super) fn claim(folder: &str, pid: u32, proc_start: Option<&str>) -> String {
    format!("{pid}:{}/{folder}", proc_start.unwrap_or(""))
}

pub(super) struct Claim {
    pub name: String,
    pub owner_pid: Option<u32>,
    pub owner_start: Option<String>,
}

pub(super) fn parse_claim(entry: &str) -> Claim {
    let Some(slash) = entry.find('/') else {
        return Claim { name: entry.to_string(), owner_pid: None, owner_start: None };
    };
    let head = &entry[..slash];
    let (pid, start) = head.split_once(':').unwrap_or((head, ""));
    let owner_pid = pid.parse::<u32>().ok().filter(|pid| *pid > 0);
    Claim { name: entry[slash + 1..].to_string(), owner_pid, owner_start: (!start.is_empty()).then(|| start.to_string()) }
}
