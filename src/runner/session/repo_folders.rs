use std::path::{Path, PathBuf};

const VOLUME_ENTRIES: [&str; 3] = ["lost+found", ".snapshot", ".zfs"];

pub(crate) type Entry = (String, String);

pub(crate) fn shown(entry: &Entry) -> String {
    let (repository, dir) = entry;
    if repository.ends_with("/*") {
        format!("{repository}={}", Path::new(dir).join("*").display())
    } else {
        format!("{repository}={dir}")
    }
}

fn default_ignorable(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
        | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

fn fold(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let folded: Vec<String> = text
        .split('/')
        .map(|segment| {
            let plain: String = segment.chars().filter(|c| !default_ignorable(*c)).collect();
            let folded = crate::unicode_norm::nfc(&plain.to_uppercase()).to_lowercase();
            let trimmed = folded.trim_end_matches(['.', ' ']);
            if trimmed.is_empty() {
                segment.to_string()
            } else {
                trimmed.to_string()
            }
        })
        .collect();
    PathBuf::from(folded.join("/"))
}

fn within(parent: &Path, child: &Path, or_same: bool) -> bool {
    match child.strip_prefix(parent) {
        Ok(rest) => or_same || rest.components().next().is_some(),
        Err(_) => false,
    }
}

fn meet(a: &Path, b: &Path) -> bool {
    within(a, b, true) || within(b, a, true)
}

fn not_found(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

fn real_or_parent(path: &Path) -> Result<PathBuf, std::io::Error> {
    match std::fs::canonicalize(path) {
        Ok(real) => Ok(real),
        Err(error) if not_found(&error) => match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) if parent != path => Ok(real_or_parent(parent)?.join(name)),
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

pub(crate) fn refusal(folder: &Path, why: &str, more: &str) -> String {
    format!("Repository folder {} {why}; this session was not started{more}", folder.display())
}

pub(crate) struct Places {
    pub base_dir: PathBuf,
    pub home_dir: PathBuf,
    pub temporary_dirs: Vec<PathBuf>,
    pub runners_own: Vec<PathBuf>,
    pub programs: Vec<(PathBuf, String)>,
}

pub(crate) fn program_variable(name: &str) -> bool {
    static PROGRAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^((GIT|OPENSSL|SSL|CURL|NODE|BUN|LD|DYLD)_.*|GNUPGHOME|SSH_(ASKPASS|SK_PROVIDER|SK_HELPER)|PATH|XDG_CONFIG_(HOME|DIRS))$").expect("pattern")
    });
    static KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^GIT_(CONFIG_KEY_\d+|CEILING_DIRECTORIES)$").expect("pattern"));
    static VALUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^GIT_CONFIG_VALUE_(\d+)$").expect("pattern"));
    let skipped = match VALUE.captures(name) {
        Some(found) => crate::runtime_env::var(format!("GIT_CONFIG_KEY_{}", &found[1])).is_ok_and(|key| key.to_lowercase() == "safe.directory"),
        None => KEY.is_match(name),
    };
    PROGRAM.is_match(name) && !skipped
}

pub(crate) fn paths_in(value: &str) -> Vec<PathBuf> {
    std::iter::once(value)
        .chain(value.split(':'))
        .chain(value.split_whitespace())
        .filter(|part| part.starts_with('/'))
        .map(PathBuf::from)
        .collect()
}

pub(crate) fn startup_check(entries: &[Entry], places: &Places) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let real = |path: &Path| {
        real_or_parent(path).map_err(|error| format!("--repository-folder cannot be used: {} cannot be looked at ({})", path.display(), super::super::start::errno_name(&error)))
    };
    let base = real(&places.base_dir)?;
    let home = real(&places.home_dir)?;
    let temporary = places.temporary_dirs.iter().map(|dir| real(dir)).collect::<Result<Vec<_>, _>>()?;
    let mut own: Vec<(PathBuf, Option<&str>)> = Vec::new();
    for path in &places.runners_own {
        own.push((real(path)?, None));
    }
    for (path, variable) in &places.programs {
        own.push((real_or_parent(path).unwrap_or_else(|_| path.clone()), Some(variable.as_str())));
    }
    for (index, entry) in entries.iter().enumerate() {
        let refuse = |why: String| format!("--repository-folder {} cannot be used: {why}", shown(entry));
        let dir = Path::new(&entry.1);
        let found = std::fs::canonicalize(dir).map_err(|error| refuse(format!("{}. It has to be there when the runner starts", super::super::start::node_realpath_error(&error, &entry.1))))?;
        if !std::fs::metadata(&found).is_ok_and(|meta| meta.is_dir()) {
            return Err(refuse("it is no folder".into()));
        }
        if found != dir {
            return Err(refuse(format!("it is reached through a link, which could lead elsewhere at the next start: name {}", found.display())));
        }
        if within(&fold(dir), &fold(&base), true) {
            return Err(refuse("it is or holds the base folder, where repositories' own paths and the runner's folders stand".into()));
        }
        let in_base = within(&fold(&base), &fold(dir), false);
        let as_seen = |path: &Path| if in_base { fold(path) } else { path.to_path_buf() };
        let meets = |other: &Path| meet(&as_seen(dir), &as_seen(other));
        if in_base {
            let rest = fold(dir).strip_prefix(fold(&base)).map(Path::to_path_buf).unwrap_or_default();
            let rest_text = rest.to_string_lossy();
            static OWN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[._]|(?:^|/)\.git(?:/|$)").expect("pattern"));
            if OWN.is_match(&rest_text) {
                return Err(refuse("it lies in the base folder in one of the runner's own folders, which start with a dot or an underscore, or in a .git".into()));
            }
            let owner = entry.0.ends_with("/*");
            let repository = Path::new(&entry.0);
            let own_path = fold(&if owner { repository.parent().map(Path::to_path_buf).unwrap_or_default() } else { repository.to_path_buf() });
            if within(&rest, &own_path, true) || (!owner && within(&own_path, &rest, false)) {
                return Err(refuse(if owner { "it is or holds the owner's own folder in the base folder" } else { "it is, holds or lies in the repository's own path" }.into()));
            }
        }
        if temporary.iter().any(|dir| meets(dir)) {
            return Err(refuse("it is, holds or lies in a temporary directory, where other users can put what they like".into()));
        }
        if within(&as_seen(dir), &as_seen(&home), true) {
            return Err(refuse("it is or holds the home directory".into()));
        }
        if within(&as_seen(&home), &as_seen(dir), false) {
            let first = as_seen(dir).strip_prefix(as_seen(&home)).ok().and_then(|rest| rest.components().next()).map(|part| part.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
            static SETTINGS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(\.|Library$|AppData$)").expect("pattern"));
            if SETTINGS.is_match(&first) {
                return Err(refuse("it lies in the home directory where the settings of the user's programs stand".into()));
            }
        }
        if let Some((path, variable)) = own.iter().find(|(path, _)| meets(path)) {
            let named = variable.map_or(String::new(), |variable| format!(" (in the variable {variable})"));
            return Err(refuse(format!("it holds, or lies in, {}{named}, which the runner or a program of its own reads or runs", path.display())));
        }
        for earlier in &entries[..index] {
            if earlier.0 == entry.0 {
                return Err(refuse(format!("{} names it too", shown(earlier))));
            }
            if meets(Path::new(&earlier.1)) {
                return Err(refuse(format!("its folder and that of {} are one, or lie one in the other, so two repositories could meet there", shown(earlier))));
            }
        }
    }
    Ok(())
}

pub(crate) fn above_capacity_one_check(entries: &[Entry], base_dir: &Path) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let spellings = |path: &Path| [fold(path), fold(&real_or_parent(path).unwrap_or_else(|_| path.to_path_buf()))];
    let base = spellings(base_dir);
    for entry in entries {
        let dir = spellings(Path::new(&entry.1));
        if base.iter().any(|base| dir.iter().any(|dir| within(base, dir, true))) {
            return Err(format!("--repository-folder {} cannot be used: it lies in the base folder, where no named folder may lie at --capacity above 1", shown(entry)));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Named {
    pub folder: PathBuf,
    pub may_be_new: bool,
}

pub(crate) fn named(repo: &str, entries: &[Entry]) -> Option<Named> {
    if repo.contains('*') {
        return None;
    }
    let parts: Vec<&str> = repo.split('/').filter(|part| !part.is_empty()).collect();
    let name = *parts.last()?;
    let whole = parts.join("/");
    if let Some((_, dir)) = entries.iter().find(|(repository, _)| *repository == whole) {
        return Some(Named { folder: PathBuf::from(dir), may_be_new: false });
    }
    let owner = parts[..parts.len() - 1].iter().copied().chain(std::iter::once("*")).collect::<Vec<_>>().join("/");
    let (_, dir) = entries.iter().find(|(repository, _)| *repository == owner)?;
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[\w@][\w.@-]*$").expect("pattern"));
    NAME.is_match(name).then(|| Named { folder: Path::new(dir).join(name), may_be_new: true })
}

pub(crate) fn meeting<'a>(repo: &str, path: &Path, base_dir: &Path, entries: &'a [Entry]) -> Result<Option<&'a Entry>, String> {
    if entries.is_empty() {
        return Ok(None);
    }
    let real = |path: &Path| real_or_parent(path).map_err(|error| refusal(path, &format!("cannot be looked at ({})", super::super::start::errno_name(&error)), ""));
    let base = real(base_dir)?;
    let rest = path.strip_prefix(base_dir).map(Path::to_path_buf).unwrap_or_default();
    let spellings = [fold(&base.join(&rest)), fold(&real(path)?)];
    static SHORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[^\\/]~\d|:").expect("pattern"));
    Ok(entries.iter().find(|entry| {
        if let Some(own) = named(repo, std::slice::from_ref(*entry)) {
            if spellings.contains(&fold(&own.folder)) {
                return false;
            }
        }
        let dir = fold(Path::new(&entry.1));
        spellings.iter().any(|spelling| meet(&dir, spelling)) || (within(&fold(&base), &dir, false) && SHORT.is_match(&rest.to_string_lossy()))
    }))
}

pub(crate) fn check(named: &Named) -> Result<(), String> {
    let folder = &named.folder;
    let refuse = |why: &str, more: &str| refusal(folder, why, more);
    let parent = folder.parent().unwrap_or(folder);
    let real = std::fs::canonicalize(folder);
    if matches!(&real, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
        let missing = matches!(std::fs::symlink_metadata(folder), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
        let parent_real = std::fs::canonicalize(parent).ok();
        if !named.may_be_new || !missing || parent_real.as_deref() != Some(parent) {
            return Err(refuse("does not exist, or is a link to nothing", ""));
        }
        if std::fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_none()) {
            return Err(refuse(&format!("does not exist, and {} holds nothing", parent.display()), ". Mount its volume, or put a file there"));
        }
        return Ok(());
    }
    let entries: Option<Vec<String>> = std::fs::read_dir(folder).ok().map(|entries| entries.filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).collect());
    let (Ok(real), Some(entries)) = (real, entries) else {
        return Err(refuse("is not a plain directory that this runner can read", ""));
    };
    if real != *folder {
        return Err(refuse("is not a plain directory that this runner can read", ""));
    }
    let checkout = std::fs::symlink_metadata(folder.join(".git")).is_ok_and(|meta| meta.is_dir());
    if !checkout && !entries.iter().all(|name| VOLUME_ENTRIES.contains(&name.as_str())) {
        return Err(refuse("is neither a checkout (with a .git directory) nor empty", ". A session may have removed its .git. Put a clone of the repository there"));
    }
    if entries.is_empty() && !named.may_be_new {
        return Err(refuse("holds nothing", ". Mount its volume, or put a clone of the repository there"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("runner-repo-folders-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(repository: &str, dir: &Path) -> Entry {
        (repository.to_string(), dir.to_string_lossy().into_owned())
    }

    #[test]
    fn an_owners_wildcard_names_a_folder_for_each_of_its_repositories() {
        let entries = vec![("acme/web".to_string(), "/srv/web".to_string()), ("acme/*".to_string(), "/srv/acme".to_string())];
        assert_eq!(named("acme/web", &entries), Some(Named { folder: PathBuf::from("/srv/web"), may_be_new: false }));
        assert_eq!(named("acme/api", &entries), Some(Named { folder: PathBuf::from("/srv/acme/api"), may_be_new: true }));
        assert_eq!(named("other/api", &entries), None);
        assert_eq!(named("acme/.hidden", &entries), None);
        assert_eq!(shown(&entries[1]), "acme/*=/srv/acme/*");
    }

    #[test]
    fn startup_refuses_folders_that_are_the_runners_own_or_meet_each_other() {
        let root = scratch();
        let base = root.join("base");
        let home = root.join("home");
        let tmp = root.join("tmp");
        for dir in [&base, &home, &tmp, &root.join("repos/web"), &root.join("repos/web/inner"), &base.join("acme/web"), &base.join("kept"), &home.join(".config")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let places = Places { base_dir: base.clone(), home_dir: home.clone(), temporary_dirs: vec![tmp.clone()], runners_own: vec![root.join("repos/web/hook")], programs: vec![] };
        let check = |entries: &[Entry]| startup_check(entries, &places);
        assert_eq!(check(&[entry("acme/web", &base.join("kept"))]), Ok(()));
        assert_eq!(check(&[entry("acme/web", &root)]).unwrap_err(), format!("--repository-folder acme/web={} cannot be used: it is or holds the base folder, where repositories' own paths and the runner's folders stand", root.display()));
        assert!(check(&[entry("acme/web", &base.join("acme/web"))]).unwrap_err().ends_with("it is, holds or lies in the repository's own path"));
        assert!(check(&[entry("acme/web", &tmp)]).unwrap_err().ends_with("it is, holds or lies in a temporary directory, where other users can put what they like"));
        assert!(check(&[entry("acme/web", &home.join(".config"))]).unwrap_err().ends_with("it lies in the home directory where the settings of the user's programs stand"));
        assert!(check(&[entry("acme/web", &root.join("repos/web"))]).unwrap_err().contains("which the runner or a program of its own reads or runs"));
        assert!(check(&[entry("acme/web", &root.join("missing"))]).unwrap_err().ends_with("It has to be there when the runner starts"));
        let entries = [entry("acme/api", &base.join("kept")), entry("acme/web", &base.join("kept"))];
        assert!(check(&entries).unwrap_err().ends_with("are one, or lie one in the other, so two repositories could meet there"));
        assert!(above_capacity_one_check(&[entry("acme/web", &base.join("kept"))], &base).unwrap_err().ends_with("where no named folder may lie at --capacity above 1"));
        assert_eq!(above_capacity_one_check(&[entry("acme/web", &root.join("repos/web/inner"))], &base), Ok(()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_session_uses_a_checkout_and_another_repository_meeting_the_folder_is_refused() {
        let root = scratch();
        let base = root.join("base");
        std::fs::create_dir_all(base.join("acme")).unwrap();
        let web = base.join("acme/web");
        std::fs::create_dir_all(&web).unwrap();
        let named_web = Named { folder: web.clone(), may_be_new: false };
        assert_eq!(check(&named_web).unwrap_err(), format!("Repository folder {} holds nothing; this session was not started. Mount its volume, or put a clone of the repository there", web.display()));
        std::fs::write(web.join("file"), "x").unwrap();
        assert!(check(&named_web).unwrap_err().contains("is neither a checkout (with a .git directory) nor empty"));
        std::fs::create_dir_all(web.join(".git")).unwrap();
        assert_eq!(check(&named_web), Ok(()));
        assert_eq!(check(&Named { folder: base.join("acme/new"), may_be_new: true }), Ok(()));
        assert!(check(&Named { folder: base.join("acme/new"), may_be_new: false }).unwrap_err().contains("does not exist, or is a link to nothing"));
        let entries = vec![entry("acme/web", &base.join("acme/api"))];
        assert_eq!(meeting("acme/api", &base.join("acme/api"), &base, &entries).unwrap(), Some(&entries[0]));
        assert_eq!(meeting("acme/web", &base.join("acme/web"), &base, &entries).unwrap(), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
