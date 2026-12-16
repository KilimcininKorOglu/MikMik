use regex::Regex;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use super::path_display::escape_controls;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Links,
}

const NAMED: &[&str] = &[
    "/dev/zero", "/dev/random", "/dev/urandom", "/dev/full", "/dev/hwrng", "/dev/stdin", "/dev/tty",
    "/dev/console", "/proc/kmsg", "/dev/kmsg", "/proc/kcore", "/proc/vmcore", "/dev/core", "/dev/mem",
    "/dev/kmem", "/dev/port", "/dev/stdout", "/dev/stderr", "/dev/fd/0", "/dev/fd/1", "/dev/fd/2",
];

static UNDER_PROC_OR_DEV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/(?:proc|dev)(?:/|$)").unwrap());
static ROOT_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/proc/[^/]+/root(?:/)").unwrap());
static TASK_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(/proc/[^/]+)/task/[^/]+/").unwrap());
static THROUGH_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/proc/[^/]+/cwd/|^/proc/[^/]+/fd/\d+/|^/dev/fd/\d+/|^/dev/(?:stdin|stdout|stderr)/").unwrap()
});
// This process's own cwd link; the pid never changes, so build it once.
static OWN_CWD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"^/proc/(?:self|{})/cwd(?:/)", std::process::id())).unwrap());
static MAP_FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/proc/[^/]+/map_files(/|$)").unwrap());
static OTHER_FD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/proc/([^/]+)/fd/\d+$").unwrap());
static TERMINAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/dev/(?:pts/(?:\d+|ptmx)|ptmx|tty[^/]*)$").unwrap());
static PROC_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/proc/[^/]+/(environ|cmdline|auxv|maps|smaps|smaps_rollup|numa_maps|pagemap|mem|stat|statm|status|syscall|stack)$")
        .unwrap()
});

fn normalize(text: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = format!("/{}", parts.join("/"));
    if text.ends_with('/') && joined != "/" { format!("{joined}/") } else { joined }
}

pub fn classify(text: &str) -> Option<Kind> {
    if text.starts_with('/') && text.contains("/..") {
        let mut seen: Vec<&str> = Vec::new();
        for part in text.split('/') {
            if part == ".." {
                if let [first, second, ..] = seen[..] {
                    if first == "proc" || (first == "dev" && second != "shm") {
                        return Some(Kind::Links);
                    }
                }
                seen.pop();
            } else if !part.is_empty() && part != "." {
                seen.push(part);
            }
        }
    }
    let pid = std::process::id().to_string();
    let own_cwd = &*OWN_CWD;
    let mut current = normalize(text);
    for round in 0.. {
        if own_cwd.is_match(&current) {
            let cwd = std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
            let rest = own_cwd.replace(&current, "").into_owned();
            current = normalize(&format!("{cwd}/{}", rest.trim_start_matches('/')));
        }
        if !UNDER_PROC_OR_DEV.is_match(&current) {
            return None;
        }
        if THROUGH_LINK.is_match(&current) {
            return Some(Kind::Links);
        }
        let other_fd = OTHER_FD
            .captures(&current)
            .is_some_and(|caps| caps.get(1).is_some_and(|who| who.as_str() != "self" && who.as_str() != pid));
        if NAMED.contains(&current.as_str())
            || TERMINAL.is_match(&current)
            || MAP_FILES.is_match(&current)
            || other_fd
            || (current.starts_with("/proc/")
                && (current.ends_with("/fd/0") || current.ends_with("/fd/1") || current.ends_with("/fd/2")))
            || PROC_FILE.is_match(&current)
        {
            return Some(Kind::File);
        }
        let stepped = {
            let without_root = ROOT_LINK.replace(&current, "/").into_owned();
            TASK_LINK.replace(&without_root, "$1/").into_owned()
        };
        if stepped == current {
            return None;
        }
        if round >= 8 {
            return Some(Kind::Links);
        }
        current = stepped;
    }
    None
}

pub fn refusal(kind: Kind, given: &str) -> String {
    match kind {
        Kind::File => format!(
            "Cannot read '{}': this path names a device or process file that this tool does not read.",
            escape_controls(given)
        ),
        Kind::Links => format!(
            "Cannot read '{}': it is or leads to a path through a /proc or /dev link that this tool does not follow; give the file's own path.",
            escape_controls(given)
        ),
    }
}

pub fn classify_spellings(path: &Path) -> Option<Kind> {
    let mut verdicts = vec![classify(&path.to_string_lossy())];
    if let Ok(real) = crate::platform::canonicalize(path) {
        verdicts.push(classify(&real.to_string_lossy()));
    }
    if let Ok(target) = std::fs::read_link(path) {
        let absolute: PathBuf = if target.is_absolute() {
            target
        } else {
            path.parent().unwrap_or_else(|| Path::new("/")).join(target)
        };
        let lexical: PathBuf = absolute
            .components()
            .fold(PathBuf::new(), |mut acc, part| {
                match part {
                    Component::ParentDir => {
                        acc.pop();
                    }
                    Component::CurDir => {}
                    other => acc.push(other.as_os_str()),
                }
                acc
            });
        verdicts.push(classify(&lexical.to_string_lossy()));
    }
    if verdicts.contains(&Some(Kind::File)) {
        Some(Kind::File)
    } else if verdicts.contains(&Some(Kind::Links)) {
        Some(Kind::Links)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_devices_and_process_files() {
        assert_eq!(classify("/dev/zero"), Some(Kind::File));
        assert_eq!(classify("/dev/hwrng"), Some(Kind::File));
        assert_eq!(classify("/dev/pts/3"), Some(Kind::File));
        assert_eq!(classify("/dev/ttyS0"), Some(Kind::File));
        assert_eq!(classify("/proc/1/environ"), Some(Kind::File));
        assert_eq!(classify("/proc/1/fd/1"), Some(Kind::File));
        assert_eq!(classify("/dev/null"), None);
        assert_eq!(classify("/etc/passwd"), None);
        assert_eq!(classify("/dev/shm/x"), None);
    }

    #[test]
    fn dot_dot_and_link_spellings_are_refused() {
        assert_eq!(classify("/dev/../dev/zero"), Some(Kind::File));
        assert_eq!(classify("/proc/../etc/passwd"), None);
        assert_eq!(classify("/dev/pts/../zero"), Some(Kind::Links));
        assert_eq!(classify("/proc/1/../2/environ"), Some(Kind::Links));
        assert_eq!(classify("/dev/fd/3/x"), Some(Kind::Links));
        assert_eq!(classify("/proc/self/cwd/../x"), Some(Kind::Links));
        assert_eq!(classify("/proc/1/root/dev/zero"), Some(Kind::File));
        assert_eq!(classify("/proc/1/task/2/environ"), Some(Kind::File));
    }

    #[test]
    fn a_link_to_a_device_is_refused() {
        let dir = std::env::temp_dir().join(format!("dev-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            crate::platform::symlink("/dev/zero", dir.join("z")).unwrap();
            assert_eq!(classify_spellings(&dir.join("z")), Some(Kind::File));
        }
        assert_eq!(classify_spellings(&dir.join("absent")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
