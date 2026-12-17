use std::path::{Path, PathBuf};
use std::time::Duration;

use super::api::{Client, Credentials};
use super::names;
use super::store::{self, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    Download,
    RootRefused,
    Extract,
    Local,
    Deferred,
}

impl Cause {
    pub(super) fn outcome(self) -> Option<&'static str> {
        match self {
            Cause::Download => Some("download_failed"),
            Cause::RootRefused => Some("root_refused"),
            Cause::Extract => Some("extract_failed"),
            Cause::Local => Some("local_failed"),
            Cause::Deferred => None,
        }
    }

    pub(super) fn reason(self) -> &'static str {
        match self {
            Cause::Download => "download failed",
            Cause::RootRefused => "sync root refused (a symlink or stray file is in the way, or it was removed mid-round)",
            Cause::Extract => "archive unusable",
            Cause::Deferred => "another process is landing this skill; retry shortly",
            Cause::Local => "a local filesystem error kept it from being placed on disk",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Failure {
    pub cause: Cause,
    pub reason: String,
    pub step: Option<&'static str>,
    pub code: Option<String>,
    pub occupant: Option<&'static str>,
}

fn failure(cause: Cause, reason: &str, step: Option<&'static str>) -> Failure {
    Failure { cause, reason: reason.to_string(), step, code: None, occupant: None }
}

fn root_refused() -> Failure {
    failure(Cause::RootRefused, "sync root no longer verifies (changed mid-round)", None)
}

pub(super) fn download_failed() -> Failure {
    failure(Cause::Download, "zip fetch failed", None)
}

fn unusable() -> Failure {
    failure(Cause::Extract, "skill archive holds no usable skill", Some("validate"))
}

pub(super) fn unpack_failed() -> Failure {
    failure(Cause::Extract, "skill archive could not be unpacked", Some("unpack"))
}

fn deferred() -> Failure {
    failure(Cause::Deferred, "another process is landing this item", None)
}

fn local(step: &'static str, error: &std::io::Error) -> Failure {
    Failure { code: Some(store::code(error)), ..failure(Cause::Local, "the skill could not be saved or unpacked", Some(step)) }
}

fn disk_error(error: &std::io::Error) -> bool {
    matches!(store::code(error).as_str(), "ENOSPC" | "EDQUOT" | "EIO" | "EROFS" | "EACCES" | "EPERM")
}

fn occupied(code: &str) -> bool {
    matches!(code, "ENOTEMPTY" | "EEXIST" | "ENOTDIR" | "EPERM" | "EACCES")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Occupant {
    Landed,
    AnotherSkills,
    ClaimLapsed,
    Unattributed,
    InFlight,
}

impl Occupant {
    fn label(self) -> Option<&'static str> {
        match self {
            Occupant::Landed => Some("landed"),
            Occupant::AnotherSkills => Some("another_skills"),
            Occupant::ClaimLapsed => Some("claim_lapsed"),
            Occupant::Unattributed => Some("unattributed"),
            Occupant::InFlight => None,
        }
    }
}

pub(super) struct Job<'a> {
    pub root: &'a Path,
    pub config_home: &'a Path,
    pub client: &'a Client,
    pub credentials: Option<&'a Credentials>,
    pub replaces_own_copy: bool,
    pub target_held_skill_file: bool,
    pub classify: &'a (dyn Fn(&str) -> Occupant + Sync),
    pub mark_target_destroyed: &'a (dyn Fn() + Sync),
    pub note_downloaded_bytes: &'a (dyn Fn(u64) + Sync),
}

pub(super) struct Unexpected;

fn random_suffix(length: usize) -> String {
    uuid::Uuid::new_v4().simple().to_string().chars().take(length).collect()
}

fn unpack(zip: &[u8], into: &Path) -> Result<(), String> {
    crate::plugin_market::extract_plugin_zip(zip, into)?;
    let mut pending = vec![into.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if names::dot_entry(&entry.file_name().to_string_lossy()) {
                let _ = if entry.file_type().is_ok_and(|kind| kind.is_dir()) { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            }
        }
    }
    Ok(())
}

fn git_layout(folder: &Path) -> bool {
    let mut pending = vec![folder.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
        let stored: std::collections::HashSet<String> = entries.iter().map(|entry| names::stored_name(&entry.file_name().to_string_lossy())).collect();
        if stored.contains("head") && (stored.contains("commondir") || stored.contains("refs")) {
            return true;
        }
        pending.extend(entries.iter().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())).map(std::fs::DirEntry::path));
    }
    false
}

fn rename(from: &Path, to: &Path) -> Option<String> {
    std::fs::rename(from, to).err().map(|error| store::code(&error))
}

fn land_once(item: &Row, job: &Job<'_>) -> Result<Result<(), Failure>, Unexpected> {
    let root = job.root;
    let Ok(target) = names::dir_for(root, &item.name) else { return Err(Unexpected) };
    let folder = target.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let unpack_dir = store::staging(root).join(&folder);
    let archive = crate::runtime_env::temp_dir().join(format!("claude-skill-{}-{}.zip", std::process::id(), random_suffix(11)));
    let outcome = (|| -> Result<Result<(), Failure>, Unexpected> {
        if !store::verify_root(root, job.config_home) {
            return Ok(Err(root_refused()));
        }
        if !job.replaces_own_copy && job.target_held_skill_file && (job.classify)(&folder) == Occupant::InFlight {
            return Ok(Err(deferred()));
        }
        let Some(bytes) = job.client.download(job.credentials, &item.skill_id, item.requested_version.as_deref()) else {
            return Ok(Err(download_failed()));
        };
        if let Err(error) = std::fs::write(&archive, &bytes) {
            return Ok(Err(local("save_zip", &error)));
        }
        (job.note_downloaded_bytes)(bytes.len() as u64);
        if !store::verify_root(root, job.config_home) {
            return Ok(Err(root_refused()));
        }
        let _ = std::fs::remove_dir_all(&unpack_dir);
        if let Err(error) = std::fs::create_dir_all(store::staging(root)) {
            return Ok(Err(local("staging", &error)));
        }
        if let Err(error) = unpack(&bytes, &unpack_dir) {
            let io = std::io::Error::other(error.clone());
            if disk_error(&io) {
                return Ok(Err(local("unpack", &io)));
            }
            crate::skills::debug_log_at("WARN", &format!("{}: {error}", item.name));
            return Err(Unexpected);
        }
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&unpack_dir).map_err(|_| Unexpected)?.flatten().collect();
        let mut skill_dir = unpack_dir.clone();
        if !entries.iter().any(|entry| entry.file_name() == "SKILL.md") {
            if let [only] = entries.as_slice() {
                if only.file_type().is_ok_and(|kind| kind.is_dir()) {
                    skill_dir = only.path();
                }
            }
        }
        match std::fs::metadata(skill_dir.join("SKILL.md")) {
            Ok(meta) if meta.is_file() => {}
            Err(error) if disk_error(&error) => return Ok(Err(local("unpack", &error))),
            _ => return Ok(Err(unusable())),
        }
        if git_layout(&skill_dir) {
            return Ok(Err(unusable()));
        }
        if !store::verify_root(root, job.config_home) {
            return Ok(Err(root_refused()));
        }
        Ok(promote(&skill_dir, &target, &folder, job))
    })();
    let _ = std::fs::remove_file(&archive);
    if store::verify_root(root, job.config_home) {
        let _ = std::fs::remove_dir_all(&unpack_dir);
    }
    outcome
}

fn promote(skill_dir: &Path, target: &Path, folder: &str, job: &Job<'_>) -> Result<(), Failure> {
    let mut occupant: Option<&'static str> = job.replaces_own_copy.then_some("own");
    let mut moved_in = None;
    if !job.replaces_own_copy {
        moved_in = rename(skill_dir, target);
        match moved_in.as_deref() {
            None => return Ok(()),
            Some(code) if occupied(code) => {
                let found = (job.classify)(folder);
                if found == Occupant::InFlight {
                    return Err(deferred());
                }
                occupant = found.label();
            }
            Some(_) => {}
        }
    }
    let mut aside: Option<PathBuf> = None;
    let mut destroyed = false;
    let lapsed = matches!(occupant, Some("claim_lapsed" | "unattributed"));
    if let Some(label) = occupant {
        let mut refused = None;
        if lapsed {
            match store::trash(target, job.config_home) {
                Ok(to) => aside = to,
                Err(code) => refused = Some(code),
            }
        } else {
            let replaced = store::staging(job.root).join(format!(".replaced-{}-{}", std::process::id(), random_suffix(11)));
            match rename(target, &replaced) {
                None => aside = Some(replaced),
                Some(code) if code == "ENOENT" => {}
                Some(code) if cfg!(windows) && matches!(code.as_str(), "EPERM" | "EBUSY" | "EACCES") => {
                    destroyed = true;
                    (job.mark_target_destroyed)();
                    if let Err(error) = std::fs::remove_dir_all(target) {
                        refused = Some(store::code(&error));
                    }
                }
                Some(code) => refused = Some(code),
            }
        }
        if let Some(code) = refused {
            return Err(Failure {
                code: Some(code),
                occupant: Some(label),
                ..failure(Cause::Local, "an existing directory at the target could not be displaced", Some("move_aside"))
            });
        }
        moved_in = rename(skill_dir, target);
    }
    let Some(code) = moved_in else { return Ok(()) };
    let restored = aside.as_ref().is_some_and(|aside| occupant != Some("another_skills") && rename(aside, target).is_none());
    if !restored && aside.is_some() {
        (job.mark_target_destroyed)();
    }
    if restored && lapsed {
        if let Some(batch) = aside.as_ref().and_then(|aside| aside.parent()) {
            let _ = std::fs::remove_dir(batch);
        }
    }
    let shown = aside.is_some() || destroyed;
    Err(Failure {
        code: Some(code.clone()),
        occupant: if shown { occupant } else { None },
        ..failure(Cause::Local, &format!("the downloaded copy could not be moved into place ({code})"), Some("move_in"))
    })
}

pub(super) fn land(item: &Row, job: &Job<'_>) -> Result<(), Failure> {
    match land_once(item, job) {
        Ok(answer) => answer,
        Err(Unexpected) => {
            std::thread::sleep(Duration::from_millis(500));
            land_once(item, job).unwrap_or_else(|Unexpected| Err(unpack_failed()))
        }
    }
}
