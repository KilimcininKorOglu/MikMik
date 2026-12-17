use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const GATE: &str = "bot_protected_tengu_frolicking_pelican";

#[derive(Debug, PartialEq, Eq)]
enum Checkout {
    None,
    Unexaminable,
    At(PathBuf),
}

fn absent(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || crate::platform::errno(error) == Some(libc::ENOTDIR)
}

fn walk(dir: &Path) -> Checkout {
    match std::fs::symlink_metadata(dir.join(".git")) {
        Ok(_) => return Checkout::At(dir.to_path_buf()),
        Err(error) if !absent(&error) => return Checkout::Unexaminable,
        Err(_) => {}
    }
    let Some(parent) = dir.parent() else { return Checkout::None };
    if std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Checkout::Unexaminable;
    }
    walk(parent)
}

fn same_file(a: &Path, b: &Path) -> bool {
    use crate::platform::MetadataExt as _;
    match (crate::platform::stat(a), crate::platform::stat(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn checkout_of(dir: &Path, may_be_gone: bool) -> Checkout {
    match crate::platform::canonicalize(dir) {
        Ok(real) if real == dir || same_file(dir, &real) => walk(&real),
        Ok(_) => Checkout::Unexaminable,
        Err(error) => match dir.parent() {
            Some(parent) if may_be_gone && absent(&error) => checkout_of(parent, true),
            _ => Checkout::Unexaminable,
        },
    }
}

fn known(checkout: &Path, project: &Path, trusted: &dyn Fn(&Path) -> bool, added: &[PathBuf]) -> bool {
    let same = |other: &Path| other == checkout || same_file(other, checkout);
    let project = match checkout_of(project, false) {
        Checkout::At(project) => Some(project),
        _ => None,
    };
    if project.as_deref().is_some_and(same) {
        return true;
    }
    // Only the repository's own worktree registration can confer trust.
    let common = crate::config::checkout_common_dir(checkout);
    let matches = |other: &Path| same(other) || crate::config::checkout_common_dir(other) == common;
    project.as_deref().is_some_and(matches)
        || added.iter().any(|dir| matches!(checkout_of(dir, false), Checkout::At(repository) if matches(&repository)))
        || std::fs::symlink_metadata(checkout.join(".git")).is_ok_and(|meta| meta.is_dir() || meta.is_file()) && trusted(checkout)
}

fn shown_folder(checkout: &Path) -> String {
    static UNSHOWN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[^\p{Lu}\p{Ll}\p{Lo}A-Za-z0-9_ ./\\:@+~#,()=&'\x{30FC}-]| {2,}|'{2,}").expect("folder pattern"));
    UNSHOWN.replace_all(&checkout.to_string_lossy(), "?").into_owned()
}

fn trusted_folder(dir: &Path, project: &Path) -> bool {
    if crate::config::env_flag("CLAUDE_CODE_SANDBOXED") == Some(true) {
        return crate::config::project_trusted(project);
    }
    crate::config::persisted_project_trust(dir)
}

pub fn reason(cwd: &Path, project: &Path) -> Option<String> {
    let remote = crate::config::env_flag("CLAUDE_CODE_REMOTE") == Some(true);
    if remote && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").is_ok_and(|kind| kind == "anthropic_cloud") {
        return None;
    }
    let local = !remote && !crate::argv_fast::ignoring_persisted_trust();
    let added = if local { crate::config::add_dir_plugins::launch_dirs() } else { Vec::new() };
    reason_with(cwd, project, &|dir| trusted_folder(dir, project), local, &added)
}

fn reason_with(cwd: &Path, project: &Path, trusted: &dyn Fn(&Path) -> bool, local: bool, added: &[PathBuf]) -> Option<String> {
    if cwd == project || !crate::config::growthbook_safe_gate(GATE, true) {
        return None;
    }
    let checkout = match checkout_of(cwd, true) {
        Checkout::Unexaminable => return Some("Claude Code cannot tell which repository git would use here, and a repository's settings can make git run programs.".into()),
        Checkout::None => return None,
        Checkout::At(checkout) => checkout,
    };
    if known(&checkout, project, trusted, added) {
        return None;
    }
    let remedy = if local {
        let trust = if trusted(&checkout) { "" } else { "start Claude Code there once and accept the trust dialog, or " };
        format!("If you trust it, {trust}name it with --add-dir at the start, which also loads its skills and commands.")
    } else {
        "An allow rule for git would apply in every repository.".to_string()
    };
    Some(format!(
        "Git would use a repository that Claude Code cannot match to this project or to one you trusted. Its settings can make git run programs. {remedy} Its folder: \"{}\"",
        shown_folder(&checkout)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(dir: &Path) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }

    fn folder() -> PathBuf {
        let root = std::env::temp_dir().join(format!("untrusted-checkout-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        crate::platform::canonicalize(&root).unwrap()
    }

    #[test]
    fn a_read_only_git_command_asks_in_a_repository_that_is_not_the_projects() {
        let base = folder();
        let project = base.join("project");
        let other = base.join("other");
        repo(&project);
        repo(&other);
        std::fs::create_dir_all(project.join("src")).unwrap();
        let never = |_: &Path| false;
        assert_eq!(reason_with(&project.join("src"), &project, &never, true, &[]), None);
        let refused = reason_with(&other, &project, &never, true, &[]).expect("another repository asks");
        assert_eq!(
            refused,
            format!(
                "Git would use a repository that Claude Code cannot match to this project or to one you trusted. Its settings can make git run programs. If you trust it, start Claude Code there once and accept the trust dialog, or name it with --add-dir at the start, which also loads its skills and commands. Its folder: \"{}\"",
                other.display()
            )
        );
        assert_eq!(reason_with(&other, &project, &|dir| dir == other, true, &[]), None);
        assert!(reason_with(&other, &project, &never, false, &[]).unwrap().contains("An allow rule for git would apply in every repository. Its folder:"));
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(reason_with(&plain, &project, &never, true, &[]), None);
    }

    #[test]
    fn a_repository_named_with_add_dir_runs_read_only_git_without_asking() {
        let base = folder();
        let project = base.join("project");
        let other = base.join("other");
        repo(&project);
        repo(&other);
        std::fs::create_dir_all(other.join("docs")).unwrap();
        let never = |_: &Path| false;
        assert_eq!(reason_with(&other, &project, &never, true, &[other.join("docs")]), None);
        assert_eq!(reason_with(&other.join("docs"), &project, &never, true, &[other.clone()]), None);
        assert!(reason_with(&other, &project, &never, true, &[project.clone()]).is_some());
    }

    #[test]
    fn unregistered_common_directory_does_not_inherit_trust() {
        let base = folder();
        let project = base.join("project");
        let other = base.join("other");
        repo(&project);
        repo(&other);
        for target in [".git", ".git/modules/lib", ".git/worktrees/other"] {
            let admin = project.join(target);
            std::fs::create_dir_all(&admin).unwrap();
            std::fs::write(other.join(".git/commondir"), format!("{}\n", admin.display())).unwrap();
            assert!(reason_with(&other, &project, &|_| false, true, &[]).is_some());
            assert!(!known(&other, &base, &|_| false, std::slice::from_ref(&project)));
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_linked_worktree_of_the_project_counts_as_the_project() {
        let base = folder();
        let project = base.join("project");
        repo(&project);
        let admin = project.join(".git/worktrees/side");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let side = base.join("side");
        std::fs::create_dir_all(&side).unwrap();
        std::fs::write(side.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert!(reason_with(&side, &project, &|_| false, true, &[]).is_some());
        std::fs::write(admin.join("gitdir"), format!("{}\n", side.join(".git").display())).unwrap();
        assert_eq!(reason_with(&side, &project, &|_| false, true, &[]), None);
        assert_eq!(reason_with(&project, &side, &|_| false, true, &[]), None);
        let impostor = base.join("impostor");
        std::fs::create_dir(&impostor).unwrap();
        std::fs::copy(side.join(".git"), impostor.join(".git")).unwrap();
        assert!(reason_with(&impostor, &project, &|_| false, true, &[]).is_some());
        assert_eq!(shown_folder(Path::new("/tmp/a  b\u{1}c")), "/tmp/a?b?c");
    }
}
