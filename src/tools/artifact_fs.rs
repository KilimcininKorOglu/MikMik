use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use crate::platform::{MetadataExt, OpenOptionsExt, Stat};

use base64::Engine;
use serde_json::{json, Value};

const O_WRONLY: i64 = 1;
const O_RDWR: i64 = 2;
const O_NONBLOCK: i64 = 4;
const O_APPEND: i64 = 8;
const O_NOFOLLOW: i64 = 0x100;
const O_CREAT: i64 = 0x200;
const O_TRUNC: i64 = 0x400;
const O_EXCL: i64 = 0x800;
const O_SYNC: i64 = 0x80;
const O_NOCTTY: i64 = 0x20000;
const O_DIRECTORY: i64 = 0x100000;
const O_CLOEXEC: i64 = 0x1000000;

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

fn code_of(error: &std::io::Error) -> &'static str {
    match crate::platform::errno(&error) {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EEXIST) => "EEXIST",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::ENOTEMPTY) => "ENOTEMPTY",
        Some(libc::EXDEV) => "EXDEV",
        Some(libc::EINVAL) => "EINVAL",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::EBUSY) => "EBUSY",
        Some(libc::EMFILE) => "EMFILE",
        Some(libc::ENOSPC) => "ENOSPC",
        Some(libc::EROFS) => "EROFS",
        Some(libc::EBADF) => "EBADF",
        Some(libc::EAGAIN) => "EAGAIN",
        _ => match error.kind() {
            std::io::ErrorKind::NotFound => "ENOENT",
            std::io::ErrorKind::AlreadyExists => "EEXIST",
            std::io::ErrorKind::PermissionDenied => "EACCES",
            _ => "EIO",
        },
    }
}

fn describe(code: &str) -> &'static str {
    match code {
        "ENOENT" => "no such file or directory",
        "EEXIST" => "file already exists",
        "EACCES" => "permission denied",
        "EPERM" => "operation not permitted",
        "ENOTDIR" => "not a directory",
        "EISDIR" => "illegal operation on a directory",
        "ELOOP" => "too many symbolic links encountered",
        "ENOTEMPTY" => "directory not empty",
        "EXDEV" => "cross-device link not permitted",
        "EINVAL" => "invalid argument",
        "ENAMETOOLONG" => "name too long",
        "EBUSY" => "resource busy or locked",
        "EMFILE" => "too many open files",
        "ENOSPC" => "no space left on device",
        "EROFS" => "read-only file system",
        "EBADF" => "bad file descriptor",
        "EAGAIN" => "resource temporarily unavailable",
        _ => "i/o error",
    }
}

fn failed(error: &std::io::Error, syscall: &str, path: &str, dest: Option<&str>) -> Value {
    let code = code_of(error);
    let target = match dest {
        Some(dest) => format!(" '{path}' -> '{dest}'"),
        None if path.is_empty() => String::new(),
        None => format!(" '{path}'"),
    };
    json!({"error": {"code": code, "message": format!("{code}: {}, {syscall}{target}", describe(code))}})
}

fn coded(code: &str, syscall: &str, path: &str) -> Value {
    json!({"error": {"code": code, "message": format!("{code}: {}, {syscall} '{path}'", describe(code))}})
}

fn kind_of(meta: &fs::Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_symlink() {
        "symlink"
    } else if kind.is_dir() {
        "dir"
    } else if kind.is_file() {
        "file"
    } else {
        special_kind(&kind)
    }
}

#[cfg(unix)]
fn special_kind(kind: &fs::FileType) -> &'static str {
    if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else if kind.is_block_device() {
        "block"
    } else {
        "char"
    }
}

#[cfg(windows)]
fn special_kind(_kind: &fs::FileType) -> &'static str {
    "char"
}

fn millis(seconds: i64, nanos: i64) -> f64 {
    seconds as f64 * 1000.0 + nanos as f64 / 1_000_000.0
}

fn stat_value(meta: &Stat) -> Value {
    json!({
        "kind": kind_of(meta),
        "dev": meta.dev().to_string(),
        "ino": meta.ino().to_string(),
        "mode": meta.mode(),
        "nlink": meta.nlink(),
        "uid": meta.uid(),
        "gid": meta.gid(),
        "size": meta.size(),
        "mtimeMs": millis(meta.mtime(), meta.mtime_nsec()),
        "ctimeMs": millis(meta.ctime(), meta.ctime_nsec()),
        "birthtimeMs": meta.created().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64() * 1000.0),
    })
}

fn custom_flags(flags: i64) -> i32 {
    let mut custom = 0;
    for (bit, native) in [
        (O_NONBLOCK, crate::platform::O_NONBLOCK),
        (O_NOFOLLOW, crate::platform::O_NOFOLLOW),
        (O_DIRECTORY, crate::platform::O_DIRECTORY),
        (O_CLOEXEC, crate::platform::O_CLOEXEC),
        (O_NOCTTY, crate::platform::O_NOCTTY),
        (O_SYNC, crate::platform::O_SYNC),
    ] {
        if flags & bit != 0 {
            custom |= native;
        }
    }
    custom
}

fn open_with(path: &str, flags: i64, mode: u32) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    let access = flags & 3;
    options.read(access == 0 || access == O_RDWR).write(access == O_WRONLY || access == O_RDWR);
    if flags & O_APPEND != 0 {
        options.append(true);
    }
    if flags & O_CREAT != 0 {
        if flags & O_EXCL != 0 {
            options.create_new(true);
        } else {
            options.create(true);
        }
    }
    if flags & O_TRUNC != 0 {
        options.truncate(true);
    }
    options.mode(mode).custom_flags(custom_flags(flags));
    options.open(path)
}

fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key].as_str().unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Files {
    handles: HashMap<i64, File>,
    next: i64,
}

impl Files {
    pub(super) fn call(&mut self, args: &Value) -> Value {
        let op = text(args, "op");
        let path = text(args, "path");
        let missing_ok = args["missingOk"] == Value::Bool(true);
        let fd = args["fd"].as_i64().unwrap_or(-1);
        match op {
            "lstat" | "stat" => {
                let meta = if op == "lstat" { crate::platform::lstat(path) } else { crate::platform::stat(path) };
                match meta {
                    Ok(meta) => stat_value(&meta),
                    Err(error) if missing_ok && matches!(code_of(&error), "ENOENT" | "ENOTDIR") => Value::Null,
                    Err(error) => failed(&error, op, path, None),
                }
            }
            "realpath" => match crate::platform::canonicalize(path) {
                Ok(real) => json!(real.to_string_lossy()),
                Err(error) => failed(&error, "realpath", path, None),
            },
            "readlink" => match fs::read_link(path) {
                Ok(target) => json!(target.to_string_lossy()),
                Err(error) => failed(&error, "readlink", path, None),
            },
            "readdir" => match fs::read_dir(path) {
                Ok(entries) => {
                    let mut names: Vec<String> = entries.filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned())).collect();
                    names.sort();
                    json!(names)
                }
                Err(error) => failed(&error, "scandir", path, None),
            },
            "readFile" => match fs::read(path) {
                Ok(bytes) => json!(b64().encode(bytes)),
                Err(error) => failed(&error, "open", path, None),
            },
            "writeFile" => {
                let bytes = b64().decode(text(args, "data")).unwrap_or_default();
                let flags = args["flags"].as_i64().unwrap_or(O_WRONLY | O_CREAT | O_TRUNC);
                let mode = args["mode"].as_u64().unwrap_or(0o666) as u32;
                match open_with(path, flags, mode).and_then(|mut file| file.write_all(&bytes)) {
                    Ok(()) => Value::Null,
                    Err(error) => failed(&error, "open", path, None),
                }
            }
            "open" => {
                let flags = args["flags"].as_i64().unwrap_or(0);
                let mode = args["mode"].as_u64().unwrap_or(0o666) as u32;
                match open_with(path, flags, mode) {
                    Ok(file) => {
                        self.next += 1;
                        self.handles.insert(self.next, file);
                        json!(self.next)
                    }
                    Err(error) => failed(&error, "open", path, None),
                }
            }
            "fstat" => match self.handles.get(&fd).map(crate::platform::fstat) {
                Some(Ok(meta)) => stat_value(&meta),
                Some(Err(error)) => failed(&error, "fstat", "", None),
                None => coded("EBADF", "fstat", ""),
            },
            "readFd" => {
                let Some(file) = self.handles.get_mut(&fd) else {
                    return coded("EBADF", "read", "");
                };
                let mut bytes = Vec::new();
                let read = match (args["length"].as_u64(), args["position"].as_u64()) {
                    (Some(length), Some(position)) => {
                        bytes.resize(length as usize, 0);
                        crate::platform::read_at(file, &mut bytes, position).map(|got| bytes.truncate(got))
                    }
                    (Some(length), None) => {
                        bytes.resize(length as usize, 0);
                        file.read(&mut bytes).map(|got| bytes.truncate(got))
                    }
                    (None, _) => file.read_to_end(&mut bytes).map(|_| ()),
                };
                match read {
                    Ok(()) => json!(b64().encode(bytes)),
                    Err(error) => failed(&error, "read", "", None),
                }
            }
            "writeFd" => {
                let Some(file) = self.handles.get_mut(&fd) else {
                    return coded("EBADF", "write", "");
                };
                let bytes = b64().decode(text(args, "data")).unwrap_or_default();
                let written = match args["position"].as_u64() {
                    Some(position) => crate::platform::write_all_at(file, &bytes, position),
                    None => file.write_all(&bytes),
                };
                match written {
                    Ok(()) => json!(bytes.len()),
                    Err(error) => failed(&error, "write", "", None),
                }
            }
            "fsync" => match self.handles.get(&fd).map(File::sync_all) {
                Some(Ok(())) => Value::Null,
                Some(Err(error)) => failed(&error, "fsync", "", None),
                None => coded("EBADF", "fsync", ""),
            },
            "close" => match self.handles.remove(&fd) {
                Some(_) => Value::Null,
                None => coded("EBADF", "close", ""),
            },
            "rename" => match fs::rename(path, text(args, "to")) {
                Ok(()) => Value::Null,
                Err(error) => failed(&error, "rename", path, Some(text(args, "to"))),
            },
            "link" => match fs::hard_link(path, text(args, "to")) {
                Ok(()) => Value::Null,
                Err(error) => failed(&error, "link", path, Some(text(args, "to"))),
            },
            "copyFile" => {
                let to = text(args, "to");
                if args["exclusive"] == Value::Bool(true) && fs::symlink_metadata(to).is_ok() {
                    return coded("EEXIST", "copyfile", to);
                }
                match fs::copy(path, to) {
                    Ok(_) => Value::Null,
                    Err(error) => failed(&error, "copyfile", path, Some(to)),
                }
            }
            "unlink" => match fs::remove_file(path) {
                Ok(()) => Value::Null,
                Err(error) => failed(&error, "unlink", path, None),
            },
            "rmdir" => match fs::remove_dir(path) {
                Ok(()) => Value::Null,
                Err(error) => failed(&error, "rmdir", path, None),
            },
            "rm" => {
                let removed = match fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_dir() && args["recursive"] == Value::Bool(true) => fs::remove_dir_all(path),
                    Ok(meta) if meta.is_dir() => return coded("EISDIR", "rm", path),
                    Ok(_) => fs::remove_file(path),
                    Err(error) => Err(error),
                };
                match removed {
                    Ok(()) => Value::Null,
                    Err(error) if args["force"] == Value::Bool(true) && code_of(&error) == "ENOENT" => Value::Null,
                    Err(error) => failed(&error, "rm", path, None),
                }
            }
            "mkdir" => {
                let recursive = args["recursive"] == Value::Bool(true);
                if recursive {
                    let first = Path::new(path).ancestors().filter(|dir| !dir.as_os_str().is_empty() && fs::symlink_metadata(dir).is_err()).last().map(Path::to_path_buf);
                    match fs::create_dir_all(path) {
                        Ok(()) => first.map_or(Value::Null, |dir| json!(dir.to_string_lossy())),
                        Err(error) => failed(&error, "mkdir", path, None),
                    }
                } else {
                    match fs::create_dir(path) {
                        Ok(()) => Value::Null,
                        Err(error) => failed(&error, "mkdir", path, None),
                    }
                }
            }
            other => json!({"error": {"code": "ENOSYS", "message": format!("ENOSYS: function not implemented, {other}")}}),
        }
    }
}

pub(super) fn spellings(path: &str) -> Value {
    let requested = expand_home(path);
    let mut spellings = vec![requested.clone()];
    let leaf_is_symlink = fs::symlink_metadata(&requested).is_ok_and(|meta| meta.file_type().is_symlink());
    let landing = landing(Path::new(&requested)).map(|landing| landing.to_string_lossy().into_owned()).unwrap_or_else(|| requested.clone());
    if landing != requested {
        spellings.push(landing.clone());
    }
    json!({
        "unresolved": false,
        "requested": requested,
        "spellings": spellings,
        "landing": landing,
        "leafIsSymlink": leaf_is_symlink,
    })
}

fn landing(path: &Path) -> Option<PathBuf> {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(real) = crate::platform::canonicalize(at) {
            return Some(rest.iter().rev().fold(real, |built: PathBuf, part| built.join(part)));
        }
        rest.push(at.file_name()?.to_os_string());
        at = at.parent()?;
    }
}

fn expand_home(path: &str) -> String {
    let home = crate::platform::home_string;
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{rest}", home())
    } else {
        path.to_string()
    }
}

pub(super) fn resolve_real(path: &str) -> Value {
    if crate::bash_guards::worktree::paths::network_share(path) {
        return json!({"kind": "network"});
    }
    match crate::platform::canonicalize(path) {
        Ok(real) => {
            let real = real.to_string_lossy().into_owned();
            if crate::bash_guards::worktree::paths::network_share(&real) {
                json!({"kind": "network"})
            } else {
                json!({"kind": "resolved", "real": real})
            }
        }
        Err(error) => {
            let code = code_of(&error);
            json!({"kind": "unresolved", "code": code, "message": format!("{code}: {}, realpath '{path}'", describe(code))})
        }
    }
}

pub(super) fn pin_dir(target: &str, approved: &[String], create_parents: bool) -> Value {
    let target_path = Path::new(target);
    let Some(dir) = target_path.parent() else {
        return json!({"refused": {"code": "EINVAL", "message": format!("Refusing to write {target}: it names no folder.")}});
    };
    let leaf = target_path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if create_parents {
        if let Err(error) = fs::create_dir_all(dir) {
            let code = code_of(&error);
            return json!({"refused": {"code": code, "message": format!("{code}: {}, mkdir '{}'", describe(code), dir.display())}});
        }
    }
    let real = match crate::platform::canonicalize(dir) {
        Ok(real) => real,
        Err(error) => {
            let code = code_of(&error);
            return json!({"refused": {"code": code, "message": format!("{code}: {}, open '{}'", describe(code), dir.display())}});
        }
    };
    if !fs::metadata(&real).is_ok_and(|meta| meta.is_dir()) {
        return json!({"refused": {"code": "ENOTDIR", "message": format!("ENOTDIR: not a directory, open '{}'", dir.display())}});
    }
    let real_target = real.join(&leaf).to_string_lossy().into_owned();
    if !approved.is_empty() && !approved.iter().any(|path| path == target || *path == real_target) {
        return json!({"refused": {"message": format!("Refusing to write {target}: where it resolves changed after the write was approved. Retry so it is checked again.")}});
    }
    json!({"ioPath": target, "canonicalPath": real_target})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_fs_answers_like_node() {
        let dir = scratch();
        let file = dir.join("a.json");
        let shown = file.to_string_lossy().into_owned();
        let mut files = Files::default();
        let missing = files.call(&json!({"op": "lstat", "path": shown}));
        assert_eq!(missing["error"]["code"], json!("ENOENT"));
        assert_eq!(missing["error"]["message"], json!(format!("ENOENT: no such file or directory, lstat '{shown}'")));
        assert_eq!(files.call(&json!({"op": "lstat", "path": shown, "missingOk": true})), Value::Null);
        let data = b64().encode(b"{\"a\":1}\n");
        assert_eq!(files.call(&json!({"op": "writeFile", "path": shown, "data": data, "flags": O_WRONLY | O_CREAT | O_TRUNC | O_EXCL})), Value::Null);
        let again = files.call(&json!({"op": "writeFile", "path": shown, "data": data, "flags": O_WRONLY | O_CREAT | O_TRUNC | O_EXCL}));
        assert_eq!(again["error"]["code"], json!("EEXIST"));
        let fd = files.call(&json!({"op": "open", "path": shown, "flags": O_NOFOLLOW}));
        assert_eq!(files.call(&json!({"op": "fstat", "fd": fd}))["size"], json!(8));
        assert_eq!(files.call(&json!({"op": "readFd", "fd": fd, "length": 4, "position": 2})), json!(b64().encode(b"a\":1")));
        assert_eq!(files.call(&json!({"op": "close", "fd": fd})), Value::Null);
        assert_eq!(files.call(&json!({"op": "readdir", "path": dir.to_string_lossy()})), json!(["a.json"]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn artifact_fs_pins_a_folder_and_makes_it_when_asked() {
        let dir = scratch();
        let target = dir.join("out/*.json").to_string_lossy().into_owned();
        assert_eq!(pin_dir(&target, &[], false)["refused"]["code"], json!("ENOENT"));
        let pinned = pin_dir(&target, &[], true);
        assert_eq!(pinned["ioPath"], json!(target));
        let sep = std::path::MAIN_SEPARATOR;
        assert!(pinned["canonicalPath"].as_str().unwrap().ends_with(&format!("{sep}out{sep}*.json")));
        assert!(dir.join("out").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    fn scratch() -> PathBuf {
        crate::platform::canonicalize(crate::util::test_kit::scratch("artifact-fs")).unwrap()
    }
}
