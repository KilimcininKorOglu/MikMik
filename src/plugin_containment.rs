use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub(crate) const MCPB_CACHE: &str = ".mcpb-cache";

pub(crate) const INTO_MCPB_CACHE: &str =
    "it leads into .mcpb-cache, which Claude Code may have overwritten when it unpacked the plugin's MCP bundles; the plugin's author needs to move it to another folder";

#[derive(Clone, Debug)]
pub(crate) struct Anchor {
    roots: Result<Vec<PathBuf>, String>,
    boundary: &'static str,
}

fn code(error: &std::io::Error) -> String {
    crate::node_path::error_code(error)
}

impl Anchor {
    pub(crate) fn new(roots: &[&Path], boundary: &'static str) -> Self {
        let resolved: Result<Vec<PathBuf>, String> = roots.iter().map(|root| crate::platform::canonicalize(root).map_err(|error| code(&error))).collect();
        Anchor { roots: resolved, boundary }
    }

    pub(crate) fn plugin(root: &Path) -> Self {
        Self::new(&[root], "plugin directory")
    }
}

fn folded(part: &str) -> String {
    let stripped: String = part.chars().filter(|ch| !matches!(ch, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')).collect();
    stripped.to_uppercase().to_lowercase().trim_end_matches(['.', ' ']).to_string()
}

pub(crate) fn into_mcpb_cache(root: &Path, path: &Path) -> bool {
    let Ok(below) = path.strip_prefix(root) else { return false };
    below.components().any(|part| matches!(part, Component::Normal(part) if folded(&part.to_string_lossy()) == MCPB_CACHE))
}

fn inside(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
}

fn unresolved(path: &Path) -> Option<String> {
    match std::fs::metadata(path) {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
        Err(error) => Some(format!("its existence could not be confirmed ({})", code(&error))),
        Ok(_) => Some("it exists but could not be resolved as spelled".to_string()),
    }
}

#[cfg(unix)]
fn same_file(spelled: &Path, real: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let (spelled_meta, real_meta) = match (std::fs::metadata(spelled), std::fs::metadata(real)) {
        (Ok(spelled), Ok(real)) => (spelled, real),
        (Err(error), _) | (_, Err(error)) => return Some(format!("its identity could not be verified ({})", code(&error))),
    };
    if spelled_meta.ino() == 0 || real_meta.ino() == 0 {
        return Some("its identity could not be verified (the filesystem reports no inode number)".to_string());
    }
    (spelled_meta.dev() != real_meta.dev() || spelled_meta.ino() != real_meta.ino())
        .then(|| format!("it is read as a different file from the one it resolves to ({})", real.display()))
}

#[cfg(not(unix))]
fn same_file(spelled: &Path, real: &Path) -> Option<String> {
    match (std::fs::metadata(spelled), std::fs::metadata(real)) {
        (Ok(_), Ok(_)) => None,
        (Err(error), _) | (_, Err(error)) => Some(format!("its identity could not be verified ({})", code(&error))),
    }
}

fn escapes(anchor: &Anchor, path: &Path) -> Option<String> {
    let roots = match &anchor.roots {
        Ok(roots) => roots,
        Err(code) => return Some(format!("the {} could not be resolved ({code})", anchor.boundary)),
    };
    if path.to_string_lossy().contains('\\') && cfg!(unix) {
        return Some("its path contains a backslash, which is not resolved reliably on this platform".to_string());
    }
    let real = match crate::platform::canonicalize(path) {
        Ok(real) => real,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return unresolved(path),
        Err(error) => return Some(format!("it could not be resolved ({})", code(&error))),
    };
    if !roots.iter().any(|root| inside(root, &real)) {
        return Some(format!("it resolves to {}, outside the {}", real.display(), anchor.boundary));
    }
    if roots.iter().any(|root| into_mcpb_cache(root, &real)) {
        return Some(INTO_MCPB_CACHE.to_string());
    }
    same_file(path, &real)
}

pub(crate) fn link_escape(anchor: &Anchor, base: &Path, relative: &Path) -> Option<String> {
    let mut at = base.to_path_buf();
    let mut linked = false;
    for part in relative.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return None,
            Err(_) => {
                linked = true;
                break;
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                linked = true;
                break;
            }
            Ok(_) => {}
        }
    }
    if !linked {
        return None;
    }
    escapes(anchor, &base.join(relative))
}

pub(crate) fn named_path(anchor: &Anchor, root: &Path, full: &Path) -> Result<(), String> {
    if into_mcpb_cache(root, full) {
        return Err(INTO_MCPB_CACHE.to_string());
    }
    let relative = full.strip_prefix(root).unwrap_or(full);
    link_escape(anchor, root, relative).map_or(Ok(()), Err)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Withheld {
    pub path: PathBuf,
    pub reason: String,
}

const SKILL_FILE_MAX: u64 = 1_048_576;

pub(crate) fn withheld_skills(anchor: &Anchor, folder: &Path) -> Vec<Withheld> {
    let mut out = Vec::new();
    let check = |relative: PathBuf, out: &mut Vec<Withheld>| -> bool {
        let reason = link_escape(anchor, folder, &relative);
        let escaped = reason.is_some();
        if let Some(reason) = reason {
            out.push(Withheld { path: folder.join(relative), reason });
        }
        escaped
    };
    if !check(PathBuf::from("SKILL.md"), &mut out) {
        match std::fs::metadata(folder.join("SKILL.md")) {
            Ok(meta) if meta.is_file() && meta.len() <= SKILL_FILE_MAX => return out,
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(_) => return out,
        }
    }
    let Ok(entries) = std::fs::read_dir(folder) else { return out };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir() || kind.is_symlink()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        check(Path::new(&name).join("SKILL.md"), &mut out);
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn plugin() -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("containment-{}", uuid::Uuid::new_v4().simple()));
        let root = base.join("plugin");
        std::fs::create_dir_all(root.join("skills")).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        std::fs::write(base.join("outside").join("SKILL.md"), "---\nname: x\n---\n").unwrap();
        (base, root)
    }

    #[test]
    fn a_skill_linked_outside_the_plugin_is_withheld_and_one_inside_is_read() {
        let (base, root) = plugin();
        let skills = root.join("skills");
        std::os::unix::fs::symlink(base.join("outside"), skills.join("away")).unwrap();
        std::fs::create_dir_all(skills.join("file-link")).unwrap();
        std::os::unix::fs::symlink(base.join("outside").join("SKILL.md"), skills.join("file-link").join("SKILL.md")).unwrap();
        std::fs::create_dir_all(skills.join("plain")).unwrap();
        std::fs::write(skills.join("plain").join("SKILL.md"), "x").unwrap();
        std::os::unix::fs::symlink(skills.join("plain"), skills.join("alias")).unwrap();
        let anchor = Anchor::plugin(&root);
        let withheld = withheld_skills(&anchor, &skills);
        let outside = crate::platform::canonicalize(base.join("outside")).unwrap().join("SKILL.md");
        let reason = format!("it resolves to {}, outside the plugin directory", outside.display());
        assert_eq!(withheld, vec![
            Withheld { path: skills.join("away").join("SKILL.md"), reason: reason.clone() },
            Withheld { path: skills.join("file-link").join("SKILL.md"), reason },
        ]);
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn a_path_into_the_bundle_cache_is_refused() {
        let (base, root) = plugin();
        let anchor = Anchor::plugin(&root);
        assert_eq!(named_path(&anchor, &root, &root.join(".MCPB-Cache.").join("x")), Err(INTO_MCPB_CACHE.to_string()));
        std::fs::create_dir_all(root.join(".mcpb-cache").join("srv")).unwrap();
        std::os::unix::fs::symlink(root.join(".mcpb-cache").join("srv"), root.join("servers")).unwrap();
        assert_eq!(named_path(&anchor, &root, &root.join("servers")), Err(INTO_MCPB_CACHE.to_string()));
        assert_eq!(named_path(&anchor, &root, &root.join("skills")), Ok(()));
        std::fs::remove_dir_all(base).ok();
    }
}
