use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, SHA256};

const CHUNK: usize = 1_048_576;
#[cfg(target_os = "macos")]
const NO_FOLLOW: i32 = 0x2000_0000;
#[cfg(not(target_os = "macos"))]
const NO_FOLLOW: i32 = libc::O_NOFOLLOW;

#[derive(Clone)]
pub(super) struct StagedCopy {
    ino: u64,
    dev: u64,
    ctime: (i64, i64),
    size: u64,
    pub blob_id: String,
    pub lf_blob_id: Option<String>,
}

pub(super) enum Entry {
    File { path: String, copy: StagedCopy },
    Symlink { path: String, target: Vec<u8> },
    Absent { path: String },
    Hardlinked { path: String },
    Changed { path: String },
}

impl Entry {
    pub(super) fn path(&self) -> &str {
        match self {
            Entry::File { path, .. } | Entry::Symlink { path, .. } | Entry::Absent { path } | Entry::Hardlinked { path } | Entry::Changed { path } => path,
        }
    }
}

pub(super) struct Staged {
    pub entries: Vec<Entry>,
    pub copies: Vec<(String, Option<StagedCopy>)>,
}

pub(super) struct Refused(pub String);

fn sha1_hex(parts: &[&[u8]]) -> String {
    let mut context = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    for part in parts {
        context.update(part);
    }
    hex(context.finish().as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn crlf_pairs(bytes: &[u8]) -> usize {
    bytes.windows(2).filter(|pair| pair == b"\r\n").count()
}

fn lf_blob_id(bytes: &[u8]) -> Option<String> {
    let pairs = crlf_pairs(bytes);
    if pairs == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() - pairs);
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            index += 1;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    Some(sha1_hex(&[format!("blob {}\0", out.len()).as_bytes(), &out]))
}

fn blob_id(bytes: &[u8]) -> String {
    sha1_hex(&[format!("blob {}\0", bytes.len()).as_bytes(), bytes])
}

fn collapse_ident(bytes: &[u8]) -> Option<Vec<u8>> {
    let mark = b"$Id:";
    let first = bytes.windows(mark.len()).position(|window| window == mark)?;
    let mut out = bytes[..first].to_vec();
    let mut index = first;
    while index < bytes.len() {
        let mut end = None;
        if bytes[index..].starts_with(mark) {
            let mut scan = index + mark.len();
            while scan < bytes.len() && bytes[scan] != b'$' && bytes[scan] != b'\n' {
                scan += 1;
            }
            if bytes.get(scan) == Some(&b'$') {
                end = Some(scan);
            }
        }
        match end {
            Some(end) => {
                out.extend_from_slice(b"$Id$");
                index = end + 1;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    (out.len() != bytes.len()).then_some(out)
}

pub(super) fn content_ids(bytes: &[u8]) -> Vec<String> {
    let mut ids = Vec::new();
    for variant in std::iter::once(bytes.to_vec()).chain(collapse_ident(bytes)) {
        ids.push(blob_id(&variant));
        ids.extend(lf_blob_id(&variant));
    }
    ids
}

enum Way {
    Clear,
    Link,
    Unreadable,
}

fn way(root: &Path, path: &str) -> Way {
    let mut at = root.to_path_buf();
    let segments: Vec<&str> = path.split('/').collect();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        at.push(segment);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => return Way::Link,
            Ok(_) => {}
            Err(error) if missing(&error) => return Way::Clear,
            Err(_) => return Way::Unreadable,
        }
    }
    Way::Clear
}

fn missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR)
}

pub(super) fn file_ids(root: &Path, path: &str, cap: u64) -> Option<Vec<String>> {
    if !matches!(way(root, path), Way::Clear) {
        return None;
    }
    let full = root.join(path);
    let before = std::fs::symlink_metadata(&full).ok()?;
    if !before.is_file() || before.nlink() > 1 || before.len() > cap {
        return None;
    }
    let bytes = std::fs::read(&full).ok()?;
    let after = std::fs::symlink_metadata(&full).ok()?;
    if bytes.len() as u64 != before.len() || !after.is_file() || after.nlink() > 1 || after.ino() != before.ino() || after.dev() != before.dev() {
        return None;
    }
    Some(content_ids(&bytes))
}

fn attribute_files(paths: &[String]) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    let asked: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let mut dirs: Vec<String> = Vec::new();
    for path in paths {
        let parts: Vec<&str> = path.split('/').collect();
        for depth in 1..parts.len() {
            let dir = parts[..depth].join("/");
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    std::iter::once(".gitattributes".to_string())
        .chain(dirs.iter().map(|dir| format!("{dir}/.gitattributes")))
        .filter(|path| !asked.contains(path.as_str()))
        .collect()
}

pub(super) fn is_attributes_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    if cfg!(target_os = "macos") { name.eq_ignore_ascii_case(".gitattributes") } else { name == ".gitattributes" }
}

fn stamp(meta: &std::fs::Metadata) -> (u64, u64, i64, i64, i64, i64) {
    (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec())
}

enum Outcome {
    Entry(Entry, Option<StagedCopy>),
    Stop(Refused),
}

fn stage_one(root: &Path, stage: &Path, path: &str, requested: bool, total: &mut u64, largest: &mut (String, u64), cap: u64) -> Outcome {
    if path.split('/').any(|segment| matches!(segment, "" | "." | "..")) {
        return Outcome::Stop(Refused(format!("{path}: not a path git writes")));
    }
    match way(root, path) {
        Way::Link => return Outcome::Entry(Entry::Absent { path: path.into() }, None),
        Way::Unreadable => return Outcome::Stop(Refused(format!("{path}: a directory above it could not be inspected"))),
        Way::Clear => {}
    }
    let full = root.join(path);
    let before = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(error) if missing(&error) => return Outcome::Entry(Entry::Absent { path: path.into() }, None),
        Err(error) => return Outcome::Stop(Refused(format!("{path}: could not be opened ({})", code_name(&error)))),
    };
    if before.file_type().is_symlink() {
        return match std::fs::read_link(&full) {
            Ok(target) => Outcome::Entry(Entry::Symlink { path: path.into(), target: target.as_os_str().as_encoded_bytes().to_vec() }, None),
            Err(_) => Outcome::Stop(Refused(format!("{path}: changed while being read"))),
        };
    }
    if !before.is_file() {
        return if requested {
            Outcome::Stop(Refused(format!("{path}: not a regular file")))
        } else {
            Outcome::Entry(Entry::Absent { path: path.into() }, None)
        };
    }
    if before.nlink() > 1 {
        return Outcome::Entry(Entry::Hardlinked { path: path.into() }, None);
    }
    let size = before.len();
    *total += size;
    if size > largest.1 || largest.0.is_empty() {
        *largest = (path.to_string(), size);
    }
    if *total > cap {
        return Outcome::Stop(Refused(format!("{} (largest, {} bytes): {} bytes of changed files exceed the {cap}-byte cap", largest.0, largest.1, total)));
    }
    let executable = before.permissions().mode() & 0o111 != 0;
    let dest = stage.join(path);
    if let Some(parent) = dest.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return Outcome::Stop(Refused(format!("{path}: could not be staged")));
        }
    }
    let mut copy = match OpenOptions::new().write(true).create_new(true).mode(if executable { 0o755 } else { 0o644 }).open(&dest) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Outcome::Stop(Refused(format!("{path}: collides with another changed path that differs only in case or normalization")))
        }
        Err(error) => return Outcome::Stop(Refused(format!("{path}: could not be staged ({})", code_name(&error)))),
    };
    let Ok(mut source) = OpenOptions::new().read(true).custom_flags(NO_FOLLOW | crate::platform::O_NONBLOCK | crate::platform::O_NOCTTY).open(&full) else {
        let _ = std::fs::remove_file(&dest);
        return Outcome::Entry(Entry::Changed { path: path.into() }, None);
    };
    let Ok(opened) = source.metadata() else { return Outcome::Entry(Entry::Changed { path: path.into() }, None) };
    if !opened.is_file() || opened.ino() != before.ino() || opened.dev() != before.dev() {
        let _ = std::fs::remove_file(&dest);
        return Outcome::Entry(Entry::Changed { path: path.into() }, None);
    }
    let mut digest = Context::new(&SHA256);
    let mut bytes: Vec<u8> = Vec::with_capacity(size as usize);
    let mut buffer = vec![0u8; CHUNK.min(size as usize + 1).max(1)];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(read) => read,
            Err(_) => {
                let _ = std::fs::remove_file(&dest);
                return Outcome::Entry(Entry::Changed { path: path.into() }, None);
            }
        };
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        bytes.extend_from_slice(&buffer[..read]);
        if copy.write_all(&buffer[..read]).is_err() {
            let _ = std::fs::remove_file(&dest);
            return Outcome::Stop(Refused(format!("{path}: could not be staged")));
        }
    }
    let after = source.metadata().ok();
    let unchanged = after.as_ref().is_some_and(|after| stamp(after) == stamp(&opened) && after.len() == bytes.len() as u64);
    let reread_same = {
        let mut again = Context::new(&SHA256);
        let mut file = File::open(&full).ok();
        let mut count = 0usize;
        let ok = file.as_mut().is_some_and(|file| {
            let mut chunk = vec![0u8; CHUNK];
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break true,
                    Ok(n) => {
                        again.update(&chunk[..n]);
                        count += n;
                        if count > bytes.len() {
                            break false;
                        }
                    }
                    Err(_) => break false,
                }
            }
        });
        ok && count == bytes.len() && again.finish().as_ref() == digest.clone().finish().as_ref()
    };
    if !unchanged || !reread_same {
        let _ = std::fs::remove_file(&dest);
        return Outcome::Entry(Entry::Changed { path: path.into() }, None);
    }
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_file() && meta.nlink() > 1 => {
            let _ = std::fs::remove_file(&dest);
            return Outcome::Entry(Entry::Hardlinked { path: path.into() }, None);
        }
        Ok(meta) if meta.is_file() && meta.ino() == opened.ino() && meta.dev() == opened.dev() => {}
        _ => {
            let _ = std::fs::remove_file(&dest);
            return Outcome::Entry(Entry::Changed { path: path.into() }, None);
        }
    }
    if let Ok(modified) = opened.modified() {
        let _ = copy.set_modified(modified);
    }
    drop(copy);
    let Ok(copied) = std::fs::symlink_metadata(&dest) else { return Outcome::Stop(Refused(format!("{path}: could not be staged"))) };
    let record = StagedCopy {
        ino: copied.ino(),
        dev: copied.dev(),
        ctime: (copied.ctime(), copied.ctime_nsec()),
        size: copied.len(),
        blob_id: blob_id(&bytes),
        lf_blob_id: lf_blob_id(&bytes),
    };
    Outcome::Entry(Entry::File { path: path.into(), copy: record.clone() }, Some(record))
}

fn code_name(error: &std::io::Error) -> String {
    match crate::platform::errno(&error) {
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG".into(),
        Some(libc::ENOTDIR) => "ENOTDIR".into(),
        Some(libc::EISDIR) => "EISDIR".into(),
        Some(libc::EINVAL) => "EINVAL".into(),
        Some(libc::ELOOP) => "ELOOP".into(),
        Some(libc::EACCES) => "EACCES".into(),
        Some(libc::EPERM) => "EPERM".into(),
        _ => error.to_string(),
    }
}

pub(super) fn stage(root: &Path, stage: &Path, paths: &[String], cap: u64) -> Result<Staged, Refused> {
    let asked: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let mut total = 0u64;
    let mut largest = (String::new(), 0u64);
    let mut entries = Vec::new();
    let mut copies = Vec::new();
    for path in paths.iter().cloned().chain(attribute_files(paths)) {
        let requested = asked.contains(path.as_str());
        match stage_one(root, stage, &path, requested, &mut total, &mut largest, cap) {
            Outcome::Stop(refused) => return Err(refused),
            Outcome::Entry(entry, copy) => {
                match (&entry, &copy) {
                    (Entry::File { .. }, Some(copy)) => copies.push((path.clone(), Some(copy.clone()))),
                    (Entry::Absent { .. }, _) if is_attributes_file(&path) => copies.push((path.clone(), None)),
                    _ => {}
                }
                if requested || matches!(entry, Entry::Hardlinked { .. } | Entry::Changed { .. }) {
                    entries.push(entry);
                }
            }
        }
    }
    Ok(Staged { entries, copies })
}

pub(super) fn copies_unchanged(stage: &Path, copies: &[(String, Option<StagedCopy>)]) -> bool {
    copies.iter().all(|(path, copy)| {
        let meta = std::fs::symlink_metadata(stage.join(path));
        match copy {
            None => matches!(&meta, Err(error) if missing(error)),
            Some(copy) => meta.is_ok_and(|meta| {
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.ino() == copy.ino
                    && meta.dev() == copy.dev
                    && (meta.ctime(), meta.ctime_nsec()) == copy.ctime
                    && meta.len() == copy.size
            }),
        }
    })
}

pub(super) struct Scratch(pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ids_cover_line_ends_and_ident() {
        assert_eq!(content_ids(b"a\n"), vec![blob_id(b"a\n")]);
        assert_eq!(content_ids(b"a\r\n").len(), 2);
        assert_eq!(collapse_ident(b"x $Id: abc $ y").as_deref(), Some(&b"x $Id$ y"[..]));
    }

    #[test]
    fn attribute_files_above_changed_paths() {
        assert_eq!(attribute_files(&["a/b/c.txt".to_string()]), vec![".gitattributes", "a/.gitattributes", "a/b/.gitattributes"]);
    }
}
