use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use indexmap::IndexSet;

// Nested watched roots can visit the same file more than once.
type Fingerprint = HashMap<(PathBuf, Option<SystemTime>, u64), usize>;

struct Watch {
    dirs: Arc<IndexSet<PathBuf>>,
    fingerprint: Fingerprint,
    generation: u64,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

fn watched_dirs(cwd: &Path, additional_dirs: &[PathBuf]) -> IndexSet<PathBuf> {
    let config = crate::config::config_dir();
    let project = cwd.join(".claude");
    let dirs = [
        config.join("skills"),
        config.join("skills").join("synced"),
        config.join("commands"),
        project.join("skills"),
        project.join("commands"),
        config.join("agents"),
        project.join("agents"),
    ];
    dirs.into_iter()
        .chain(additional_dirs.iter().map(|dir| dir.join(".claude").join("skills")))
        .filter(|dir| dir.exists())
        .collect()
}

fn fingerprint<'a>(dirs: impl IntoIterator<Item = &'a PathBuf>) -> Fingerprint {
    fn walk(dir: &Path, depth: usize, out: &mut Fingerprint) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if depth < 2 {
                    walk(&path, depth + 1, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "md") {
                *out.entry((path, meta.modified().ok(), meta.len())).or_default() += 1;
            }
        }
    }
    let mut out = Fingerprint::new();
    for dir in dirs {
        walk(dir, 0, &mut out);
    }
    out
}

pub fn start(cwd: &Path, additional_dirs: &[PathBuf]) {
    let dirs = watched_dirs(cwd, additional_dirs);
    let fingerprint = fingerprint(&dirs);
    *WATCH.lock().unwrap_or_else(|error| error.into_inner()) = Some(Watch {
        dirs: Arc::new(dirs),
        fingerprint,
        generation: 0,
    });
    crate::skills::discover(cwd);
    crate::commands::load_custom_commands(cwd);
    crate::agents::discover(cwd);
    crate::skills::mark_plugins_in_use(cwd);
    note_interaction();
}

static LAST_INTERACTION: parking_lot::Mutex<Option<std::time::Instant>> = parking_lot::Mutex::new(None);

pub fn note_interaction() {
    *LAST_INTERACTION.lock() = Some(std::time::Instant::now());
}

pub fn since_interaction() -> std::time::Duration {
    LAST_INTERACTION.lock().map_or(std::time::Duration::ZERO, |at| at.elapsed())
}

pub(crate) fn generation() -> Option<u64> {
    WATCH.lock().unwrap_or_else(|error| error.into_inner()).as_ref().map(|watch| watch.generation)
}

#[derive(PartialEq)]
pub struct Change {
    pub paths: Vec<PathBuf>,
    fingerprint: Fingerprint,
}

pub fn scan() -> Option<Change> {
    let dirs = WATCH.lock().unwrap_or_else(|error| error.into_inner()).as_ref()?.dirs.clone();
    let now = fingerprint(dirs.as_ref());
    let guard = WATCH.lock().unwrap_or_else(|error| error.into_inner());
    changes(&guard.as_ref()?.fingerprint, now)
}

fn changes(seen: &Fingerprint, now: Fingerprint) -> Option<Change> {
    if now == *seen {
        return None;
    }
    let mut paths: Vec<_> = now.keys()
        .filter(|entry| !seen.contains_key(*entry))
        .chain(seen.keys().filter(|entry| !now.contains_key(*entry)))
        .map(|(path, _, _)| path)
        .collect();
    // The first differing path is passed to ConfigChange.
    paths.sort_unstable();
    paths.dedup();
    let paths = paths.into_iter().cloned().collect();
    Some(Change { paths, fingerprint: now })
}

pub fn settle(change: Change, reload: bool) {
    if let Some(watch) = WATCH.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
        watch.fingerprint = change.fingerprint;
        if reload {
            watch.generation += 1;
        }
    }
}

pub fn invalidate() {
    if let Some(watch) = WATCH.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
        watch.generation += 1;
    }
}

pub fn watching() -> bool {
    WATCH.lock().unwrap_or_else(|error| error.into_inner()).is_some()
}

pub struct Memo<T> {
    entries: LazyLock<Mutex<HashMap<PathBuf, (u64, T)>>>,
}

impl<T: Clone> Memo<T> {
    pub const fn new() -> Self {
        Memo { entries: LazyLock::new(Default::default) }
    }

    pub fn get(&self, cwd: &Path, load: impl FnOnce() -> T) -> T {
        let Some(generation) = generation() else {
            return load();
        };
        let cached = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(cwd)
            .filter(|(seen, _)| *seen == generation)
            .map(|(_, value)| value.clone());
        if let Some(value) = cached {
            return value;
        }
        let value = load();
        let mut entries = self.entries.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(entry) = entries.get_mut(cwd) {
            *entry = (generation, value.clone());
        } else {
            entries.insert(cwd.to_path_buf(), (generation, value.clone()));
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::fingerprint;


    #[test]
    fn changes_keep_the_hook_path_first_and_report_modified_files_once() {
        let before = [(("z.md".into(), None, 1), 1), (("a.md".into(), None, 4), 2), (("b.md".into(), None, 3), 1)].into();
        let after = [(("m.md".into(), None, 2), 1), (("b.md".into(), None, 3), 1), (("a.md".into(), None, 5), 2)].into();
        let change = super::changes(&before, after).unwrap();
        assert_eq!(change.paths, ["a.md", "m.md", "z.md"].map(std::path::PathBuf::from));
        assert!(super::changes(&change.fingerprint, change.fingerprint.clone()).is_none());
    }

    #[test]
    fn fingerprint_sees_markdown_two_levels_down_only() {
        let root = std::env::temp_dir().join(format!("listing-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("top.md"), "x").unwrap();
        std::fs::write(root.join("a/b/two.md"), "x").unwrap();
        std::fs::write(root.join("a/b/c/three.md"), "x").unwrap();
        std::fs::write(root.join("a/notes.txt"), "x").unwrap();
        let mut seen: Vec<String> = fingerprint(std::slice::from_ref(&root))
            .into_keys()
            .map(|(path, _, _)| path.strip_prefix(&root).unwrap().display().to_string().replace(std::path::MAIN_SEPARATOR, "/"))
            .collect();
        seen.sort();
        assert_eq!(seen, ["a/b/two.md", "top.md"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
