use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 16 * 1024 * 1024;

pub(super) enum ReadError {
    NotFound,
    Other,
}

pub(super) enum WriteError {
    Conflict,
    Io,
    Damaged,
}

#[derive(Clone, Copy)]
struct Identity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    nlink: u64,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    gid: u32,
    #[cfg(unix)]
    extras: bool,
}

impl Identity {
    #[cfg(unix)]
    fn of(file: &File, meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Identity {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            nlink: meta.nlink(),
            uid: meta.uid(),
            gid: meta.gid(),
            extras: has_extras(file, meta),
        }
    }

    #[cfg(not(unix))]
    fn of(_: &File, _: &fs::Metadata) -> Self {
        Identity {}
    }

    #[cfg(unix)]
    fn in_place(&self) -> bool {
        // SAFETY: geteuid and getegid have no preconditions and cannot fail.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        self.nlink > 1 || self.uid != euid || self.gid != egid || self.extras
    }

    #[cfg(not(unix))]
    fn in_place(&self) -> bool {
        true
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn has_extras(file: &File, meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;
    if meta.st_flags() != 0 {
        return true;
    }
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is open for the call; a null buffer of size 0 only asks
    // for the size of the name list.
    if unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0, 0) } != 0 {
        return true;
    }
    // SAFETY: `fd` is open for the call; a returned ACL is freed once.
    let acl = unsafe { acl_get_fd(fd) };
    if acl.is_null() {
        return crate::platform::errno(&io::Error::last_os_error()) != Some(libc::ENOENT);
    }
    // SAFETY: `acl` came from acl_get_fd and is not used again.
    unsafe { acl_free(acl) };
    true
}

#[cfg(target_os = "linux")]
fn has_extras(file: &File, _: &fs::Metadata) -> bool {
    use std::os::unix::io::AsRawFd;
    // SAFETY: the descriptor is open for the call; a null buffer of size 0
    // only asks for the size of the name list.
    unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0) != 0 }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn has_extras(_: &File, _: &fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(unix)]
fn adopt(file: &File, dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !is_root() {
        return Ok(());
    }
    let owner = fs::metadata(dir)?;
    std::os::unix::fs::fchown(file, Some(owner.uid()), Some(owner.gid()))
}

#[cfg(not(unix))]
fn adopt(_: &File, _: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) struct Snapshot {
    path: PathBuf,
    real: PathBuf,
    pub(super) bytes: Vec<u8>,
    id: Identity,
}

fn read_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        // Non-blocking so a FIFO in the file's place cannot hang the open.
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK | crate::platform::O_CLOEXEC);
    }
    options
}

fn create_options(mode: u32) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(mode).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options
}

fn load(real: &Path) -> io::Result<(Vec<u8>, Identity)> {
    let file = read_options().open(real)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    if meta.len() > MAX_BYTES {
        return Err(io::Error::other("file too large"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("file too large"));
    }
    let id = Identity::of(&file, &meta);
    Ok((bytes, id))
}

pub(super) fn read(path: &Path) -> Result<Snapshot, ReadError> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(ReadError::NotFound),
        Err(_) => return Err(ReadError::Other),
    }
    let real = crate::platform::canonicalize(path).map_err(|_| ReadError::Other)?;
    let (bytes, id) = load(&real).map_err(|_| ReadError::Other)?;
    Ok(Snapshot { path: path.to_path_buf(), real, bytes, id })
}

pub(super) fn make_dirs(dir: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut existing = dir;
    while fs::metadata(existing).is_err() {
        missing.push(existing.to_path_buf());
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if is_root() && !missing.is_empty() {
            let owner = fs::metadata(existing)?;
            for created in missing.iter().rev() {
                std::os::unix::fs::chown(created, Some(owner.uid()), Some(owner.gid()))?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (missing, existing);
    Ok(())
}

pub(super) fn backup_path(path: &Path) -> PathBuf {
    let tag = uuid::Uuid::new_v4();
    let tag = tag.as_bytes();
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{:02x}{:02x}{:02x}{:02x}.bak", tag[0], tag[1], tag[2], tag[3]));
    PathBuf::from(name)
}

pub(super) fn write_backup(snapshot: &Snapshot, backup: &Path) -> io::Result<()> {
    let mut file = create_options(0o600).open(backup)?;
    let result = (|| {
        #[cfg(unix)]
        let mode = {
            let owner = if is_root() { Some(snapshot.id.uid) } else { None };
            match std::os::unix::fs::fchown(&file, owner, Some(snapshot.id.gid)) {
                Ok(()) => snapshot.id.mode & 0o777,
                Err(error) if is_root() => return Err(error),
                Err(_) => snapshot.id.mode & 0o707,
            }
        };
        file.write_all(&snapshot.bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(backup);
    }
    result
}

fn unchanged(snapshot: &Snapshot) -> Result<Identity, WriteError> {
    match crate::platform::canonicalize(&snapshot.path) {
        Ok(real) if real == snapshot.real => {}
        Ok(_) => return Err(WriteError::Conflict),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(WriteError::Conflict),
        Err(_) => return Err(WriteError::Io),
    }
    match load(&snapshot.real) {
        Ok((bytes, id)) if bytes == snapshot.bytes => Ok(id),
        Ok(_) => Err(WriteError::Conflict),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(WriteError::Conflict),
        Err(_) => Err(WriteError::Io),
    }
}

#[cfg(unix)]
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the call's duration.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn writable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| !meta.permissions().readonly())
}

fn sync_dir(dir: &Path) {
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

fn temp_beside(target: &Path) -> Option<PathBuf> {
    let dir = target.parent()?;
    let name = target.file_name()?.to_string_lossy();
    Some(dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple())))
}

fn rewrite_in_place(snapshot: &Snapshot, id: &Identity, bytes: &[u8]) -> Result<(), WriteError> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK | crate::platform::O_CLOEXEC);
    }
    let mut file = options.open(&snapshot.real).map_err(|_| WriteError::Io)?;
    let meta = file.metadata().map_err(|_| WriteError::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() || meta.dev() != id.dev || meta.ino() != id.ino {
            return Err(WriteError::Conflict);
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, id);
    let written = file
        .write_all(bytes)
        .and_then(|()| file.set_len(bytes.len() as u64))
        .and_then(|()| file.sync_all());
    if written.is_ok() {
        return Ok(());
    }
    let restored = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&snapshot.bytes))
        .and_then(|()| file.set_len(snapshot.bytes.len() as u64))
        .and_then(|()| file.sync_all());
    Err(if restored.is_ok() { WriteError::Io } else { WriteError::Damaged })
}

pub(super) fn replace(snapshot: &Snapshot, bytes: &[u8]) -> Result<(), WriteError> {
    let id = unchanged(snapshot)?;
    if !writable(&snapshot.real) {
        return Err(WriteError::Io);
    }
    if id.in_place() {
        return rewrite_in_place(snapshot, &id, bytes);
    }
    let temp = temp_beside(&snapshot.real).ok_or(WriteError::Io)?;
    let Ok(mut file) = create_options(0o600).open(&temp) else {
        return rewrite_in_place(snapshot, &id, bytes);
    };
    let result = (|| {
        #[cfg(unix)]
        std::os::unix::fs::fchown(&file, None, Some(id.gid)).map_err(|_| WriteError::Io)?;
        file.write_all(bytes).map_err(|_| WriteError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(id.mode & 0o7777))
                .map_err(|_| WriteError::Io)?;
        }
        file.sync_all().map_err(|_| WriteError::Io)?;
        drop(file);
        unchanged(snapshot)?;
        fs::rename(&temp, &snapshot.real).map_err(|_| WriteError::Io)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    } else if let Some(dir) = snapshot.real.parent() {
        sync_dir(dir);
    }
    result
}

pub(super) fn create(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    let dir = path.parent().ok_or(WriteError::Io)?;
    let temp = temp_beside(path).ok_or(WriteError::Io)?;
    let staged = (|| {
        let mut file = create_options(0o666).open(&temp)?;
        adopt(&file, dir)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if staged.is_err() {
        let _ = fs::remove_file(&temp);
        return Err(WriteError::Io);
    }
    let result = match fs::hard_link(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(WriteError::Conflict),
        // A filesystem without hard links: an exclusive create instead.
        Err(_) => create_directly(path, dir, bytes),
    };
    let _ = fs::remove_file(&temp);
    if result.is_ok() {
        sync_dir(dir);
    }
    result
}

fn create_directly(path: &Path, dir: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    let mut file = match create_options(0o666).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(WriteError::Conflict),
        Err(_) => return Err(WriteError::Io),
    };
    let written = adopt(&file, dir)
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(WriteError::Io);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("terminal-setup-fsx-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replace_refuses_a_file_changed_after_reading() {
        let dir = temp_dir("conflict");
        let path = dir.join("settings.json");
        fs::write(&path, "{}").unwrap();
        let snapshot = read(&path).ok().unwrap();
        fs::write(&path, "{\"a\": 1}").unwrap();
        assert!(matches!(replace(&snapshot, b"{\"b\": 2}"), Err(WriteError::Conflict)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\": 1}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_writes_through_a_symlink_and_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("symlink");
        let target = dir.join("dotfiles-keymap.json");
        fs::write(&target, "[]").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("keymap.json");
        crate::platform::symlink(&target, &link).unwrap();
        let snapshot = read(&link).ok().unwrap();
        let backup = backup_path(&link);
        write_backup(&snapshot, &backup).unwrap();
        assert!(replace(&snapshot, b"[1]").is_ok());
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "[1]");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "[]");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hard_linked_files_are_rewritten_in_place() {
        let dir = temp_dir("hardlink");
        let path = dir.join("alacritty.toml");
        let other = dir.join("other-name.toml");
        fs::write(&path, "a = 1\n").unwrap();
        fs::hard_link(&path, &other).unwrap();
        let snapshot = read(&path).ok().unwrap();
        assert!(replace(&snapshot, b"a = 2\n").is_ok());
        assert_eq!(fs::read_to_string(&other).unwrap(), "a = 2\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn create_never_replaces_and_dangling_links_are_unreadable() {
        let dir = temp_dir("create");
        let path = dir.join("keymap.json");
        assert!(create(&path, b"[]").is_ok());
        assert!(matches!(create(&path, b"[1]"), Err(WriteError::Conflict)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]");
        let dangling = dir.join("dangling.json");
        crate::platform::symlink(dir.join("missing"), &dangling).unwrap();
        assert!(matches!(read(&dangling), Err(ReadError::Other)));
        assert!(matches!(read(&dir.join("absent.json")), Err(ReadError::NotFound)));
        assert!(matches!(read(&dir), Err(ReadError::Other)));
        let leftovers = fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
