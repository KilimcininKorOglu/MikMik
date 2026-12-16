use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::write_guard::suspicious;
use super::{lexical_absolute, normalize, read_target, Denial, Mode, PermissionPolicy, Verdict};
use crate::bash_guards::worktree::paths::{automount, network_share};
use crate::tools::path_display::escape_controls;

const SUSPICIOUS_REASON: &str = "Path contains suspicious Windows-specific patterns (alternate data streams, short names, long path prefixes, or three or more consecutive dots) that require manual verification";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Unc,
    Automount,
    BrowseSurface,
    KernelPrefix,
}

impl Shape {
    fn words(self, glob: bool) -> (&'static str, &'static str) {
        match (self, glob) {
            (Shape::Unc, false) => ("which appears to be a UNC path that could access network resources.", "UNC path detected (defense-in-depth check)"),
            (Shape::Unc, true) => ("which appears to be a UNC pattern that could access network resources.", "UNC glob pattern detected (defense-in-depth check)"),
            (Shape::Automount, false) => (
                "which is under the /net automount map and could trigger a DNS lookup and NFS mount to a remote host.",
                "Automount -hosts path detected (defense-in-depth check)",
            ),
            (Shape::Automount, true) => (
                "which is under the /net automount map and could trigger a DNS lookup and NFS mount to a remote host.",
                "Automount -hosts glob pattern detected (defense-in-depth check)",
            ),
            (Shape::BrowseSurface, false) => (
                "which is under the /Network automount browse surface and could trigger a directory-service lookup and mount to a remote host.",
                "Automount browse surface detected (defense-in-depth check)",
            ),
            (Shape::BrowseSurface, true) => (
                "which is under the /Network automount browse surface and could trigger a directory-service lookup and mount to a remote host.",
                "Automount browse surface glob pattern detected (defense-in-depth check)",
            ),
            (Shape::KernelPrefix, false) => (
                "which is under /.vol, /.file, /.nofollow or /.resolve (paths the macOS kernel redirects) and could reach a network mount, triggering a DNS lookup and mount to a remote host.",
                "Kernel-resolved path prefix (/.vol etc.) detected (defense-in-depth check)",
            ),
            (Shape::KernelPrefix, true) => (
                "which is under /.vol, /.file, /.nofollow or /.resolve (paths the macOS kernel redirects) and could reach a network mount, triggering a DNS lookup and mount to a remote host.",
                "Kernel-resolved path prefix (/.vol etc.) glob pattern detected (defense-in-depth check)",
            ),
        }
    }
}

fn first_folder(path: &str, first: impl Fn(&str) -> bool) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            named => {
                stack.push(named);
                if stack.len() == 1 && first(named) {
                    return true;
                }
            }
        }
    }
    false
}

fn net_root(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let mut stack: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            named => stack.push(named),
        }
    }
    matches!(stack.as_slice(), [only] if only.to_lowercase() == "net")
}

fn browse_surface(path: &str) -> bool {
    first_folder(path, |folder| folder.to_lowercase() == "network")
}

fn kernel_prefix(path: &str) -> bool {
    let lower = path.to_lowercase();
    let named = [".vol", ".file", ".nofollow", ".resolve"]
        .iter()
        .any(|prefix| lower.split('/').any(|part| part == *prefix));
    named && first_folder(path, |folder| matches!(folder.to_lowercase().as_str(), ".vol" | ".file" | ".nofollow" | ".resolve"))
}

fn named_shape(path: &str) -> Option<Shape> {
    if automount(path) || net_root(path) {
        Some(Shape::Automount)
    } else if browse_surface(path) {
        Some(Shape::BrowseSurface)
    } else if kernel_prefix(path) {
        Some(Shape::KernelPrefix)
    } else {
        None
    }
}

fn spelling_shape(path: &str) -> Option<Shape> {
    if network_share(path) {
        Some(Shape::Unc)
    } else {
        named_shape(path)
    }
}

fn followed(path: &Path) -> PathBuf {
    let mut out = root_of(path);
    let mut pending: Vec<std::ffi::OsString> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .rev()
        .collect();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        let next = out.join(&part);
        let text = next.display().to_string();
        if spelling_shape(&text).is_some() || hops >= 40 {
            out = next;
            while let Some(rest) = pending.pop() {
                if rest == ".." {
                    out.pop();
                } else {
                    out.push(rest);
                }
            }
            break;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let Ok(target) = std::fs::read_link(&next) else {
                    out = next;
                    continue;
                };
                hops += 1;
                if target.is_absolute() {
                    out = root_of(&target);
                }
                for component in target.components().rev() {
                    match component {
                        Component::Normal(part) => pending.push(part.to_os_string()),
                        Component::ParentDir => pending.push("..".into()),
                        _ => {}
                    }
                }
            }
            _ => out = next,
        }
    }
    out
}

fn root_of(path: &Path) -> PathBuf {
    let root: PathBuf = path.components().take_while(|component| matches!(component, Component::Prefix(_) | Component::RootDir)).collect();
    if root.as_os_str().is_empty() { PathBuf::from("/") } else { root }
}

struct NetworkAsk {
    message: String,
    reason: &'static str,
    safety: bool,
}

fn network_ask(cwd: &Path, tool: &str, input: &Value) -> Option<NetworkAsk> {
    let raw = read_target(cwd, tool, input)?;
    // `getPath` resolves with the platform's `path`: on win32 a rooted
    // `/net` names `\net` on the working directory's drive (`C:\net`).
    let absolute = lexical_absolute(cwd, &raw);
    let path = if cfg!(windows) { crate::node_path::resolve_from(&cwd.display().to_string(), &absolute) } else { normalize(Path::new(&absolute)).display().to_string() };
    let shown = escape_controls(&path);
    let ask = |shape: Shape, glob: Option<&str>| {
        let (tail, reason) = shape.words(glob.is_some());
        let message = match glob {
            Some(pattern) => format!("Claude requested permissions to glob {pattern}, {tail}"),
            None => format!("Claude requested permissions to read from {shown}, {tail}"),
        };
        NetworkAsk { message, reason, safety: true }
    };
    if let Some(shape) = named_shape(&path) {
        return Some(ask(shape, None));
    }
    let mut spellings = vec![path.clone()];
    let real = followed(Path::new(&path)).display().to_string();
    if real != path {
        spellings.push(real);
    }
    if let Some(shape) = spellings.iter().find_map(|spelling| spelling_shape(spelling)) {
        return Some(ask(shape, None));
    }
    if tool == "Glob" {
        if let Some(pattern) = input.get("pattern").and_then(Value::as_str) {
            if let Some(shape) = spelling_shape(pattern) {
                return Some(ask(shape, Some(pattern)));
            }
        }
    }
    spellings.iter().any(|spelling| suspicious(spelling)).then(|| NetworkAsk {
        message: format!("Claude requested permissions to read from {shown}, which contains a suspicious Windows path pattern that requires manual approval."),
        reason: SUSPICIOUS_REASON,
        safety: false,
    })
}

impl PermissionPolicy {
    pub(super) fn network_read_verdict(&self, cwd: &Path, tool: &str, input: &Value, can_prompt: bool) -> Option<Verdict> {
        if self.mode == Mode::BypassPermissions {
            return None;
        }
        let ask = network_ask(cwd, tool, input)?;
        Some(match self.mode {
            Mode::DontAsk => Verdict::Deny(self.dont_ask_denial(tool)),
            _ if can_prompt => Verdict::Ask,
            _ => Verdict::Deny(Denial {
                message: ask.message,
                code: if ask.safety { "safetyCheck" } else { "other" },
                kind: "user-rejected",
                reason_type: Some(if ask.safety { "safetyCheck" } else { "other" }),
                reason: Some(ask.reason.to_string()),
                transcript_reason_type: None,
                stream_reason_type: None,
                hook_source: None,
            }),
        })
    }

    pub(crate) fn pasted_path_network(&self, path: &Path) -> Option<bool> {
        let text = path.display().to_string();
        let collapsed = if text.starts_with("//") { format!("/{}", text.trim_start_matches('/')) } else { text.clone() };
        let restricted = self.deny.iter().any(|rule| rule.tool == "Read") || {
            let fence = super::fence::Fence::current();
            fence.reads || fence.file_tool_reads
        };
        if named_shape(&collapsed).is_some() && !restricted {
            return Some(true);
        }
        (named_shape(&text).is_some() || named_shape(&followed(path).display().to_string()).is_some()).then_some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(path: &str) -> Option<String> {
        network_ask(Path::new("/fixture/proj"), "Read", &json!({"file_path": path})).map(|ask| format!("{} | {}", ask.message, ask.reason))
    }

    #[cfg(unix)]
    #[test]
    fn pasted_path_to_a_network_mount_is_read_unexamined_only_without_read_rules() {
        let cwd = std::env::temp_dir();
        let open = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), vec![], true);
        let ruled = PermissionPolicy::new(Mode::Default, &[], &["Read(/elsewhere/**)".into()], &[], cwd, vec![], true);
        assert_eq!(open.pasted_path_network(Path::new("/net/host/shot.png")), Some(true));
        assert_eq!(open.pasted_path_network(Path::new("//Network/Servers/host/shot.png")), Some(true));
        assert_eq!(ruled.pasted_path_network(Path::new("/net/host/shot.png")), Some(false));
        let dir = std::env::temp_dir().join(format!("paste-net-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let link = dir.join("shot.png");
        crate::platform::symlink("/net/host/shot.png", &link).unwrap();
        assert_eq!(open.pasted_path_network(&link), Some(false));
        assert_eq!(open.pasted_path_network(&dir.join("plain.png")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn automount_spellings_do_not_ask_on_windows() {
        let read_in = |path: &str| network_ask(Path::new(r"C:\proj"), "Read", &json!({"file_path": path})).map(|ask| ask.reason);
        for path in ["/net/fileserver/share/a.txt", "/net", "/Network/Servers", "/Network/Servers/host/x", r"C:\net"] {
            assert_eq!(read_in(path), None, "{path}");
        }
        for path in [r"\\fileserver\share\a.txt", "//fileserver/share/a.txt"] {
            assert_eq!(read_in(path), Some("UNC path detected (defense-in-depth check)"), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn automount_and_network_paths_ask() {
        assert_eq!(
            read("/net/fileserver/share/a.txt").as_deref(),
            Some("Claude requested permissions to read from /net/fileserver/share/a.txt, which is under the /net automount map and could trigger a DNS lookup and NFS mount to a remote host. | Automount -hosts path detected (defense-in-depth check)")
        );
        assert!(read("/net").is_some_and(|ask| ask.ends_with("Automount -hosts path detected (defense-in-depth check)")));
        assert!(read("/NET/host").is_some_and(|ask| ask.ends_with("Automount -hosts path detected (defense-in-depth check)")));
        assert!(read("/tmp/../net/host/x").is_some_and(|ask| ask.ends_with("Automount -hosts path detected (defense-in-depth check)")));
        assert_eq!(
            read("/Network/Servers").as_deref(),
            Some("Claude requested permissions to read from /Network/Servers, which is under the /Network automount browse surface and could trigger a directory-service lookup and mount to a remote host. | Automount browse surface detected (defense-in-depth check)")
        );
        assert!(read("/Network/Servers/host/x").is_some_and(|ask| ask.ends_with("Automount -hosts path detected (defense-in-depth check)")));
        assert!(read("/.vol/1/2").is_some_and(|ask| ask.ends_with("Kernel-resolved path prefix (/.vol etc.) detected (defense-in-depth check)")));
        assert_eq!(spelling_shape("//server/share/x"), Some(Shape::Unc));
    }

    #[test]
    fn local_paths_do_not_ask() {
        assert_eq!(read("/fixture/proj/net/host"), None);
        assert_eq!(read("/fixture/proj/.vol/x"), None);
        assert_eq!(read("relative/file.txt"), None);
        assert_eq!(read("/networking/x"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_the_automount_map_asks_without_following_it() {
        let dir = std::env::temp_dir().join(format!("network-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::symlink("/net/fileserver", dir.join("share")).unwrap();
        let path = dir.join("share/a.txt").display().to_string();
        let ask = read(&path).unwrap();
        assert!(ask.starts_with(&format!("Claude requested permissions to read from {path}, which is under the /net automount map")), "{ask}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn glob_patterns_are_checked_too() {
        let ask = network_ask(Path::new("/fixture/proj"), "Glob", &json!({"pattern": "/net/host/**/*.rs"})).unwrap();
        assert_eq!(ask.message, "Claude requested permissions to glob /net/host/**/*.rs, which is under the /net automount map and could trigger a DNS lookup and NFS mount to a remote host.");
        assert_eq!(ask.reason, "Automount -hosts glob pattern detected (defense-in-depth check)");
        assert!(network_ask(Path::new("/fixture/proj"), "Glob", &json!({"pattern": "src/**/*.rs"})).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_policy_asks_or_refuses_by_mode() {
        let input = json!({"file_path": "/net/host/x"});
        let policy = PermissionPolicy::new(Mode::Default, &["Read".into()], &[], &[], PathBuf::from("/fixture/proj"), vec![], false);
        let Some(Verdict::Deny(denial)) = policy.network_read_verdict(Path::new("/fixture/proj"), "Read", &input, false) else { panic!("refused") };
        assert_eq!(denial.reason.as_deref(), Some("Automount -hosts path detected (defense-in-depth check)"));
        assert!(matches!(policy.network_read_verdict(Path::new("/fixture/proj"), "Read", &input, true), Some(Verdict::Ask)));
        let bypass = PermissionPolicy::new(Mode::BypassPermissions, &[], &[], &[], PathBuf::from("/fixture/proj"), vec![], false);
        assert!(bypass.network_read_verdict(Path::new("/fixture/proj"), "Read", &input, false).is_none());
    }
}
