use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotPlain {
    pub target: PathBuf,
}

impl NotPlain {
    pub(crate) fn message(&self) -> String {
        format!(
            "Session path {} exists and is not a plain directory \u{2014} refusing to use it; this session was not started. Remove that entry: an earlier pickup of the session may have left it there, and if you made it yourself, use a plain directory instead. The runner keeps serving other sessions and does not need a restart",
            self.target.display()
        )
    }
}

#[derive(Debug)]
pub(crate) enum Refused {
    NotPlain(NotPlain),
    Io(std::io::Error),
}

fn lstat(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn own(path: &Path) -> Result<(), Refused> {
    let found = match lstat(path).map_err(Refused::Io)? {
        Some(meta) => meta,
        None => match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => lstat(path).map_err(Refused::Io)?.ok_or_else(|| Refused::Io(error))?,
            Err(error) => return Err(Refused::Io(error)),
        },
    };
    if found.is_dir() {
        Ok(())
    } else {
        Err(Refused::NotPlain(NotPlain { target: path.to_path_buf() }))
    }
}

pub(crate) fn check(parent: &Path, owned: &[&Path], present: &[PathBuf]) -> Result<(), Refused> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(Refused::Io)?;
    for path in owned {
        own(path)?;
    }
    for path in present {
        if let Some(meta) = lstat(path).map_err(Refused::Io)? {
            if !meta.is_dir() {
                return Err(Refused::NotPlain(NotPlain { target: path.clone() }));
            }
        }
    }
    Ok(())
}

pub(crate) fn steps(session_dir: &Path, folder: &Path) -> Vec<PathBuf> {
    match folder.strip_prefix(session_dir) {
        Ok(rest) if folder != session_dir => {
            let mut at = session_dir.to_path_buf();
            rest.components().map(|part| {
                at.push(part);
                at.clone()
            }).collect()
        }
        _ => vec![folder.to_path_buf()],
    }
}

pub(crate) fn repository_hint(base_dir: &Path, refused: &NotPlain) -> Option<String> {
    let target = &refused.target;
    let rest = target.strip_prefix(base_dir).ok().filter(|rest| !rest.as_os_str().is_empty())?;
    if target.starts_with(base_dir.join("_sessions")) || target.starts_with(base_dir.join("_repos")) {
        return None;
    }
    let slug = rest.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[\w.@-]+(/[\w.@-]+)+$").expect("static regex"));
    static ADDRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"address-[0-9a-f]{16}").expect("static regex"));
    let shown = if NAMED.is_match(&slug) && !ADDRESS.is_match(&slug) { slug } else { "<owner>/<repo>".to_string() };
    Some(format!(
        "[runner:error] {} is a repository's own path. If you keep the repository in another folder, start the runner with --repository-folder {shown}=<that folder>, mount the folder at this path, or place it with a checkout hook",
        serde_json::Value::from(target.to_string_lossy()).to_string()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        crate::util::test_kit::scratch(&format!("runner-folders-{name}"))
    }

    #[test]
    fn a_symbolic_link_for_a_session_folder_or_repository_path_refuses_the_session() {
        let base = scratch("links");
        let sessions = base.join("_sessions");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let config = sessions.join("cse_1.claude-config");
        let session = sessions.join("cse_1");
        check(&sessions, &[&config, &session], &[sessions.join("cse_1.uploads")]).unwrap();
        assert!(config.is_dir() && session.is_dir());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&session).unwrap().permissions().mode() & 0o777, 0o700);
        let linked = sessions.join("cse_2");
        crate::platform::symlink(&elsewhere, &linked).unwrap();
        match check(&sessions, &[&sessions.join("cse_2.claude-config"), &linked], &[]) {
            Err(Refused::NotPlain(refused)) => {
                assert_eq!(refused.target, linked);
                assert!(refused.message().starts_with(&format!("Session path {} exists and is not a plain directory \u{2014} refusing to use it; this session was not started.", linked.display())));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        let repo = base.join("acme").join("web");
        std::fs::create_dir_all(base.join("acme")).unwrap();
        crate::platform::symlink(&elsewhere, &repo).unwrap();
        let Err(Refused::NotPlain(refused)) = check(&sessions, &[], &[repo.clone()]) else { panic!("a linked repository path is refused") };
        assert_eq!(
            repository_hint(&base, &refused).unwrap(),
            format!("[runner:error] \"{}\" is a repository's own path. If you keep the repository in another folder, start the runner with --repository-folder acme/web=<that folder>, mount the folder at this path, or place it with a checkout hook", repo.display())
        );
        assert_eq!(repository_hint(&base, &NotPlain { target: linked.clone() }), None);
        check(&sessions, &[], &[elsewhere.clone(), base.join("absent")]).unwrap();
        assert_eq!(steps(&session, &session.join("acme-web/sub")), vec![session.join("acme-web"), session.join("acme-web/sub")]);
        assert_eq!(steps(&session, &repo), vec![repo.clone()]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
