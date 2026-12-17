use super::Deleted;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

#[cfg(unix)]
fn owned(meta: &fs::Metadata) -> bool {
    Some(meta.uid()) == crate::platform::getuid()
}

fn prepare(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(denied)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(parent)?;
    #[cfg(unix)]
    {
        let dir = fs::symlink_metadata(parent)?;
        if !dir.is_dir() || !owned(&dir) || dir.mode() & 0o022 != 0 {
            return Err(denied());
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() { return Err(denied()); }
            #[cfg(unix)]
            if !owned(&meta) || meta.nlink() != 1 { return Err(denied()); }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn same_file(path: &Path, file: &File) -> io::Result<bool> {
    let entry = fs::symlink_metadata(path)?;
    let opened = file.metadata()?;
    Ok(entry.dev() == opened.dev() && entry.ino() == opened.ino())
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<File> {
    let temp = path.with_file_name(format!(".credentials.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    // Do not unlink anything unless this writer actually created the file.
    let mut file = options.open(&temp)?;
    let result = (|| {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        if !same_file(&temp, &file)? || file.metadata()?.nlink() != 1 { return Err(denied()); }
        fs::rename(&temp, path)
    })();
    if let Err(error) = result {
        #[cfg(unix)]
        if !same_file(&temp, &file).unwrap_or(false) { return Err(error); }
        let _ = fs::remove_file(temp);
        return Err(error);
    }
    Ok(file)
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    prepare(path)?;
    replace(path, bytes).map(drop)
}

/// Publish the fallback before deleting the old secure copy. If deletion
/// is refused, undo only this publication, not a later writer's login.
pub(super) fn migrate(path: &Path, bytes: &[u8], delete: impl FnOnce() -> Deleted) -> io::Result<Deleted> {
    prepare(path)?;
    let before = match fs::read(path) {
        Ok(previous) => Some(previous),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let published = replace(path, bytes)?;
    let result = delete();
    // A timed-out delete might have succeeded: don't lose the only copy.
    if !matches!(result, Deleted::Refused) { return Ok(result); }
    #[cfg(unix)]
    if !same_file(path, &published)? { return Ok(result); }
    #[cfg(not(unix))]
    if fs::read(path)? != bytes { return Ok(result); }
    drop(published);
    match before {
        Some(previous) => write(path, &previous)?,
        None => fs::remove_file(path)?,
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> std::path::PathBuf {
        std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()).join(".credentials.json")
    }

    #[test]
    fn separate_private_staging_and_rollback() {
        let path = fixture();
        let dir = path.parent().unwrap();
        let old_temp = path.with_extension("json.tmp");
        write(&path, b"old").unwrap();
        fs::write(&old_temp, b"another writer").unwrap();
        assert!(matches!(migrate(&path, b"new", || {
            assert_eq!(fs::read(&path).unwrap(), b"new");
            Deleted::Refused
        }).unwrap(), Deleted::Refused));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read(&old_temp).unwrap(), b"another writer");
        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o077, 0);
        }
        fs::remove_file(&path).unwrap();
        migrate(&path, b"new", || Deleted::Refused).unwrap();
        assert!(!path.exists());
        migrate(&path, b"only copy", || Deleted::CutShort).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"only copy");
        migrate(&path, b"new", || {
            write(&path, b"other").unwrap();
            Deleted::Refused
        }).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_publication_cleans_up_its_staging_file() {
        let path = fixture();
        fs::create_dir_all(&path).unwrap();
        assert!(replace(&path, b"secret").is_err());
        let dir = path.parent().unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        assert!(path.is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_writes_reject_links_and_shared_writable_directories() {
        let path = fixture();
        let dir = path.parent().unwrap();
        let victim = dir.join("victim");
        write(&victim, b"original").unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        assert!(write(&path, b"secret").is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&victim, &path).unwrap();
        assert!(write(&path, b"secret").is_err());
        fs::remove_file(&path).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(write(&path, b"secret").is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"original");
        fs::remove_dir_all(dir).unwrap();
    }
}
