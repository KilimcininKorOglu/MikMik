use std::path::{Component, Path, PathBuf};

use super::format::because;
use super::schema::DEFAULT_EVAL_DIR;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FsError {
    pub(crate) message: String,
    pub(crate) missing: bool,
    pub(crate) code: Option<String>,
}

impl FsError {
    pub(crate) fn io(error: &std::io::Error, syscall: &str, path: &Path) -> FsError {
        FsError {
            message: crate::plugin_eval::io_message(error, syscall, path),
            missing: crate::plugin_eval::is_missing(error),
            code: crate::plugin_eval::errno_code(error),
        }
    }

    pub(crate) fn plain(message: impl Into<String>) -> FsError {
        FsError { message: message.into(), missing: false, code: None }
    }

    pub(crate) fn because(&self) -> String {
        because(&self.message)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Place {
    pub(crate) repo_dir: PathBuf,
    pub(crate) eval_dir: PathBuf,
}

pub(crate) fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in shared..from.len() {
        out.push("..");
    }
    for part in &to[shared..] {
        out.push(part.as_os_str());
    }
    out
}

pub(crate) fn within(root: &Path, path: &Path, same: bool) -> bool {
    let rel = relative(root, path);
    if rel.as_os_str().is_empty() {
        return same;
    }
    !matches!(rel.components().next(), Some(Component::ParentDir)) && !rel.is_absolute()
}

fn folded(part: &str) -> String {
    let lower: String = part.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let kept: String = lower.chars().filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')).collect();
    let trimmed = kept.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { lower } else { trimmed.to_string() }
}

pub(crate) fn through_git(root: &Path, path: &Path) -> bool {
    static GIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(\.git|git~\d+)$").expect("git part"));
    relative(root, path).components().any(|part| GIT.is_match(&folded(&part.as_os_str().to_string_lossy())))
}

pub(crate) fn real_or_planned(path: &Path) -> PathBuf {
    match crate::platform::canonicalize(path) {
        Ok(real) => real,
        Err(_) => match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if parent != path => real_or_planned(parent).join(name),
            _ => path.to_path_buf(),
        },
    }
}

pub(crate) fn resolve(base: &Path, rel: &str) -> PathBuf {
    crate::plugin_eval::resolve_lexically(base, rel)
}

pub(crate) fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut dir = Some(cwd);
    while let Some(here) = dir {
        if std::fs::symlink_metadata(here.join(".git")).is_ok() {
            return Some(here.to_path_buf());
        }
        dir = here.parent();
    }
    None
}

pub(crate) fn locate(cwd: &Path, eval_dir: Option<&str>) -> Result<Place, String> {
    let Some(repo) = git_root(cwd) else {
        return Err(format!("{} is not in a git repo. Run this inside the repo that you want to test", cwd.display()));
    };
    let real_repo = real_or_planned(&repo);
    let wanted = match eval_dir {
        None => repo.join(DEFAULT_EVAL_DIR),
        Some(dir) => resolve(cwd, dir),
    };
    let real_eval = real_or_planned(&wanted);
    if !real_eval.is_absolute() || !within(&real_repo, &real_eval, false) || through_git(&real_repo, &real_eval) {
        return Err(match eval_dir {
            None => format!(
                "{} leads out of this repo through a link. An eval set lives in a folder of its own inside the repo that it tests",
                repo.join(DEFAULT_EVAL_DIR).display()
            ),
            Some(_) => format!("--eval-dir must name a folder of its own inside this repo, {}, and outside .git", repo.display()),
        });
    }
    let eval = repo.join(relative(&real_repo, &real_eval));
    let shown = eval.to_string_lossy();
    if shown.chars().any(char::is_control) {
        return Err(format!("The eval folder's path holds a control character: {shown}. Rename the folder whose name holds it"));
    }
    Ok(Place { repo_dir: repo, eval_dir: eval })
}

pub(crate) fn inside_repo(repo: &Path, path: &Path) -> Result<PathBuf, FsError> {
    let real_repo = crate::platform::canonicalize(repo).map_err(|error| FsError::io(&error, "realpath", repo))?;
    let real = crate::platform::canonicalize(path).map_err(|error| FsError::io(&error, "realpath", path))?;
    if !real.is_absolute() || !within(&real_repo, &real, true) {
        return Err(FsError::plain("it is a link that leads out of the repo"));
    }
    if through_git(&real_repo, &real) {
        return Err(FsError::plain("it is a link that leads into .git"));
    }
    Ok(real)
}

pub(crate) const MAX_MIB: u64 = 16;

pub(crate) fn read_plain(path: &Path, mib: u64) -> Result<String, FsError> {
    let cap = mib * 1024 * 1024;
    let bytes = read_capped(path, cap)?;
    match bytes {
        Some(Capped::Whole(bytes)) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Some(Capped::TooLarge) => Err(FsError::plain("it is too large")),
        None => {
            std::fs::symlink_metadata(path).map_err(|error| FsError::io(&error, "lstat", path))?;
            Err(FsError::plain("it is not a plain file that can be read"))
        }
    }
}

enum Capped {
    Whole(Vec<u8>),
    TooLarge,
}

fn read_capped(path: &Path, cap: u64) -> Result<Option<Capped>, FsError> {
    use std::io::Read;
    use crate::platform::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)
        .map_err(|error| FsError::io(&error, "open", path))?;
    let meta = file.metadata().map_err(|error| FsError::io(&error, "fstat", path))?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes).map_err(|error| FsError::io(&error, "read", path))?;
    if bytes.len() as u64 > cap || meta.len() > cap {
        return Ok(Some(Capped::TooLarge));
    }
    Ok(Some(Capped::Whole(bytes)))
}

#[derive(Clone, Debug)]
pub(crate) enum SetFile {
    Text(String),
    Unread { missing: bool, error: String },
}

pub(crate) fn read_set_file(place: &Place, name: &str) -> SetFile {
    let shown = place.eval_dir.display();
    match inside_repo(&place.repo_dir, &place.eval_dir.join(name)).and_then(|real| read_plain(&real, MAX_MIB)) {
        Ok(text) => SetFile::Text(text),
        Err(error) => SetFile::Unread {
            missing: error.missing,
            error: if error.missing {
                format!("{name}: not found in {shown}. Run \"mikmik code-review eval init\" to create it")
            } else {
                format!("{name}: could not be read in {shown} {}", error.because())
            },
        },
    }
}

pub(crate) fn repo_relative(root: &Path, path: &Path) -> Option<String> {
    within(root, path, true).then(|| relative(root, path).to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_dir_must_stay_inside_and_out_of_git() {
        let root = std::env::temp_dir().join(format!("cre-place-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let root = crate::platform::canonicalize(&root).unwrap();
        let place = locate(&root, None).unwrap();
        assert_eq!(place.eval_dir, root.join(DEFAULT_EVAL_DIR));
        assert!(locate(&root, Some(".git/x")).unwrap_err().starts_with("--eval-dir must name a folder of its own inside this repo"));
        assert!(locate(&root, Some(".")).is_err());
        assert!(locate(&root, Some("../elsewhere")).is_err());
        assert_eq!(locate(&root, Some("evals")).unwrap().eval_dir, root.join("evals"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
