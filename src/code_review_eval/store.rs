use std::path::{Path, PathBuf};

use super::format::json_pretty;
use super::place::{read_plain, FsError};
use super::schema::{read_result, RunResult, NAME, RESULTS_DIR, RESULT_FILE};

const RESULT_MIB: u64 = 256;

pub(crate) fn ensure_results(eval_dir: &Path) -> Result<(), FsError> {
    let dir = eval_dir.join(RESULTS_DIR);
    std::fs::create_dir_all(&dir).map_err(|error| FsError::io(&error, "mkdir", &dir))?;
    let meta = std::fs::symlink_metadata(&dir).map_err(|error| FsError::io(&error, "lstat", &dir))?;
    if meta.file_type().is_symlink() {
        return Err(FsError::plain("results is a link: replace it with a folder"));
    }
    Ok(())
}

pub(crate) fn write_atomic(path: &Path, text: &[u8], mode: Option<u32>) -> Result<(), FsError> {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(FsError::io(&crate::platform::errno_error(libc::ELOOP), "open", path));
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = dir.join(format!(".{name}.tmp.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode.unwrap_or(0o666))
            .custom_flags(crate::platform::O_NOFOLLOW)
            .open(&temp)
            .map_err(|error| FsError::io(&error, "open", &temp))?;
        file.write_all(text).map_err(|error| FsError::io(&error, "write", &temp))?;
        if let Some(mode) = mode {
            crate::platform::set_mode(&temp, mode).map_err(|error| FsError::io(&error, "chmod", &temp))?;
        }
        std::fs::rename(&temp, path).map_err(|error| FsError::io(&error, "rename", path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub(crate) fn save(eval_dir: &Path, result: &RunResult) -> Result<PathBuf, Vec<String>> {
    let folder = eval_dir.join(RESULTS_DIR).join(&result.run);
    let attempt = (|| -> Result<(), FsError> {
        ensure_results(eval_dir)?;
        std::fs::create_dir_all(&folder).map_err(|error| FsError::io(&error, "mkdir", &folder))?;
        let real = crate::platform::canonicalize(&folder).map_err(|error| FsError::io(&error, "realpath", &folder))?;
        let expected = crate::platform::canonicalize(eval_dir).map_err(|error| FsError::io(&error, "realpath", eval_dir))?.join(RESULTS_DIR).join(&result.run);
        if real != expected {
            return Err(FsError::plain("its folder is a link: replace it with a folder"));
        }
        write_atomic(&folder.join(RESULT_FILE), format!("{}\n", json_pretty(&result.value())).as_bytes(), None)
    })();
    match attempt {
        Ok(()) => Ok(folder.join(RESULT_FILE)),
        Err(error) => Err(vec![format!("The result could not be saved in {} {}", folder.display(), error.because())]),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Unreadable {
    pub(crate) run: String,
    pub(crate) error: String,
}

pub(crate) fn runs(eval_dir: &Path) -> (Vec<RunResult>, Vec<Unreadable>) {
    let dir = eval_dir.join(RESULTS_DIR);
    let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir());
    let mut names: Vec<String> = if is_dir {
        std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| NAME.is_match(name))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut found = Vec::new();
    let mut unreadable = Vec::new();
    for name in names {
        let shown = format!("{RESULTS_DIR}/{name}/{RESULT_FILE}");
        let path = dir.join(&name).join(RESULT_FILE);
        let read = (|| -> Result<String, FsError> {
            let meta = std::fs::symlink_metadata(&path).map_err(|error| FsError::io(&error, "lstat", &path))?;
            if meta.file_type().is_symlink() {
                return Err(FsError::plain("it is not a plain file that can be read"));
            }
            read_plain(&path, RESULT_MIB)
        })();
        match read {
            Ok(text) => match read_result(&text, &name) {
                Ok(result) if result.run == name => found.push(result),
                Ok(result) => unreadable.push(Unreadable { error: format!("{shown}: is the result of another run, {}", result.run), run: name }),
                Err(errors) => unreadable.push(Unreadable { run: name, error: errors.join("\n") }),
            },
            Err(error) if error.missing => {}
            Err(error) => unreadable.push(Unreadable { error: format!("{shown}: could not be read {}", error.because()), run: name }),
        }
    }
    (found, unreadable)
}
