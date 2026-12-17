use std::ffi::OsString;
use std::path::PathBuf;

pub(crate) fn place_shell(argv: Vec<OsString>) -> (Vec<OsString>, Option<PathBuf>) {
    #[cfg(target_os = "linux")]
    if let Some((dir, v2)) = cap::shell_cap() {
        if v2 {
            return (argv, Some(PathBuf::from(dir)));
        }
        return (cap::v1_wrapper(&dir, argv), None);
    }
    (argv, None)
}

pub(crate) fn after_command() {
    #[cfg(target_os = "linux")]
    cap::after_command();
}

#[cfg(target_os = "linux")]
fn joiner(dir: &std::path::Path) -> Option<impl FnMut() -> std::io::Result<()> + Send + Sync + 'static> {
    use std::os::unix::ffi::OsStrExt;
    let procs = std::ffi::CString::new(dir.join("cgroup.procs").as_os_str().as_bytes()).ok()?;
    Some(move || {
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
            if fd >= 0 {
                libc::write(fd, b"0".as_ptr().cast(), 1);
                libc::close(fd);
            }
        }
        Ok(())
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn join_at_spawn(command: &mut tokio::process::Command, dir: &std::path::Path) {
    if let Some(join) = joiner(dir) {
        // SAFETY: the hook only makes async-signal-safe calls.
        unsafe {
            command.pre_exec(join);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn join_std_at_spawn(command: &mut std::process::Command, dir: &std::path::Path) {
    use std::os::unix::process::CommandExt;
    if let Some(join) = joiner(dir) {
        // SAFETY: the hook only makes async-signal-safe calls.
        unsafe {
            command.pre_exec(join);
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod cap {
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::{LazyLock, Mutex, MutexGuard};

    use regex::Regex;

    pub(super) const NAME: &str = "claude-code-bash";
    const GIB: u64 = 1 << 30;

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct Layout {
        pub(super) dir: String,
        pub(super) v2: bool,
        pub(super) reuse: bool,
    }

    struct Cap {
        layout: Layout,
        limit: u64,
    }

    #[derive(Default)]
    struct State {
        decided: Option<Option<Cap>>,
        oom_kills_seen: Option<u64>,
    }

    static STATE: Mutex<State> = Mutex::new(State { decided: None, oom_kills_seen: None });

    fn state() -> MutexGuard<'static, State> {
        STATE.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn log(text: &str) {
        crate::skills::debug_log_line(&format!("tool cgroup: {text}"));
    }

    enum Failure {
        Io(std::io::Error),
        Thrown(&'static str),
    }

    impl std::fmt::Display for Failure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Io(error) => f.write_str(&crate::node_path::error_code(error)),
                Self::Thrown(message) => write!(f, "Error: {message}"),
            }
        }
    }

    pub(super) fn hierarchy(text: &str) -> Option<(&'static str, String, bool)> {
        let mut unified = None;
        for line in text.split('\n') {
            let mut parts = line.split(':');
            let (Some(id), Some(controllers)) = (parts.next(), parts.next()) else { continue };
            let rest: Vec<&str> = parts.collect();
            if rest.is_empty() {
                continue;
            }
            let path = rest.join(":");
            if controllers.split(',').any(|controller| controller == "memory") {
                return Some(("/sys/fs/cgroup/memory", path, false));
            }
            if id == "0" && controllers.is_empty() {
                unified = Some(path);
            }
        }
        unified.map(|path| ("/sys/fs/cgroup", path, true))
    }

    pub(super) fn layout(text: &str) -> Option<Layout> {
        let (root, path, v2) = hierarchy(text)?;
        if path.split('/').any(|part| part == NAME) {
            return Some(Layout { dir: posix_join(&[root, &path, "."]), v2, reuse: true });
        }
        let parent = if v2 { posix_dirname(&path) } else { path };
        Some(Layout { dir: posix_join(&[root, &parent, NAME]), v2, reuse: false })
    }

    fn posix_join(parts: &[&str]) -> String {
        let joined = parts.iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("/");
        let absolute = joined.starts_with('/');
        let mut segments: Vec<&str> = Vec::new();
        for segment in joined.split('/') {
            match segment {
                "" | "." => {}
                ".." if segments.last().is_some_and(|last| *last != "..") => {
                    segments.pop();
                }
                ".." if absolute => {}
                other => segments.push(other),
            }
        }
        match (absolute, segments.is_empty()) {
            (true, _) => format!("/{}", segments.join("/")),
            (false, true) => ".".to_string(),
            (false, false) => segments.join("/"),
        }
    }

    fn posix_dirname(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        match trimmed.rfind('/') {
            None => ".".to_string(),
            Some(0) => "/".to_string(),
            Some(at) => trimmed[..at].to_string(),
        }
    }

    pub(super) fn parse_size(text: &str) -> Option<u64> {
        static SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\d+(?:\.\d+)?)\s*([kmgt]?)(?:i?b)?$").unwrap());
        let captures = SIZE.captures(text.trim())?;
        let number: f64 = captures[1].parse().ok()?;
        let unit = captures[2].to_ascii_lowercase();
        let power = " kmgt".find(if unit.is_empty() { " " } else { unit.as_str() })? as i32;
        let bytes = (number * 1024f64.powi(power)).floor();
        (bytes >= 1.0).then_some(bytes as u64)
    }

    pub(super) fn limit(asked: Option<u64>, total: u64) -> Option<u64> {
        if asked.is_some() {
            return asked;
        }
        let total = total as f64;
        let left = (total - f64::max(2.0 * GIB as f64, total * 0.15)).floor();
        (left >= GIB as f64).then_some(left as u64)
    }

    pub(super) fn create(layout: &Layout, limit: u64) -> std::io::Result<()> {
        if layout.reuse {
            return Ok(());
        }
        let created = match std::fs::create_dir(&layout.dir) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error),
        };
        let file = if layout.v2 { "memory.max" } else { "memory.limit_in_bytes" };
        std::fs::write(Path::new(&layout.dir).join(file), limit.to_string()).inspect_err(|_| {
            if created {
                let _ = std::fs::remove_dir(&layout.dir);
            }
        })
    }

    #[cfg(target_os = "linux")]
    fn total_memory() -> u64 {
        // SAFETY: `sysinfo` only writes the struct it is given.
        let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
        if unsafe { libc::sysinfo(&mut info) } != 0 {
            return 0;
        }
        (info.totalram as u64).saturating_mul(u64::from(info.mem_unit))
    }

    #[cfg(not(target_os = "linux"))]
    fn total_memory() -> u64 {
        0
    }

    fn decide(state: &mut State) {
        if state.decided.is_some() {
            return;
        }
        let env = crate::runtime_env::var("CLAUDE_CODE_TOOL_MEMORY_LIMIT").ok().map(|value| value.trim().to_lowercase());
        let env = env.as_deref().filter(|value| !value.is_empty());
        if env.is_some_and(|value| matches!(value, "0" | "false" | "no" | "off" | "none")) {
            state.decided = Some(None);
            return;
        }
        let asked = env.and_then(parse_size);
        if asked.is_none() && crate::config::growthbook_feature("tengu_tool_memory_cgroup") != Some(serde_json::Value::Bool(true)) {
            return;
        }
        let set_up = std::fs::read_to_string("/proc/self/cgroup").map_err(Failure::Io).and_then(|text| {
            let layout = layout(&text).ok_or(Failure::Thrown("no memory cgroup hierarchy"))?;
            let Some(limit) = limit(asked, total_memory()) else { return Ok(None) };
            create(&layout, limit).map_err(Failure::Io)?;
            Ok(Some(Cap { layout, limit }))
        });
        state.decided = Some(match set_up {
            Ok(Some(cap)) => {
                let how = if cap.layout.reuse { "(nested: already capped, reusing our own)".to_string() } else { format!("limit={}", cap.limit) };
                log(&format!("{} {how}", cap.layout.dir));
                Some(cap)
            }
            Ok(None) => {
                log("disabled (host too small for the default cap)");
                None
            }
            Err(failure) => {
                log(&format!("disabled ({failure})"));
                None
            }
        });
    }

    fn ensure_present(state: &mut State) -> bool {
        let Some(Some(cap)) = &state.decided else { return false };
        if Path::new(&cap.layout.dir).exists() {
            return true;
        }
        let remade = if cap.layout.reuse {
            Err(Failure::Thrown("enclosing tool cgroup is gone"))
        } else {
            create(&cap.layout, cap.limit).map_err(Failure::Io)
        };
        match remade {
            Ok(()) => {
                log(&format!("{} vanished; re-created", cap.layout.dir));
                true
            }
            Err(failure) => {
                log(&format!("disabled (dir vanished: {failure})"));
                state.decided = Some(None);
                false
            }
        }
    }

    pub(super) fn oom_kills(text: &str) -> Option<u64> {
        text.lines().find_map(|line| line.strip_prefix("oom_kill ")).filter(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())).and_then(|count| count.parse().ok())
    }

    fn note_oom_kills(state: &mut State) {
        let Some(Some(cap)) = &state.decided else { return };
        if cap.layout.reuse {
            return;
        }
        let file = Path::new(&cap.layout.dir).join(if cap.layout.v2 { "memory.events" } else { "memory.oom_control" });
        let Some(count) = std::fs::read_to_string(file).ok().as_deref().and_then(oom_kills) else { return };
        let dir = cap.layout.dir.clone();
        let seen = state.oom_kills_seen.replace(count);
        if let Some(seen) = seen.filter(|seen| count > *seen) {
            log(&format!("OOM killer fired {} time(s) in {dir} since last check", count - seen));
        }
    }

    pub(super) fn shell_cap() -> Option<(String, bool)> {
        let mut state = state();
        decide(&mut state);
        if !ensure_present(&mut state) {
            return None;
        }
        note_oom_kills(&mut state);
        let Some(Some(cap)) = &state.decided else { return None };
        (!cap.layout.reuse).then(|| (cap.layout.dir.clone(), cap.layout.v2))
    }

    pub(super) fn after_command() {
        note_oom_kills(&mut state());
    }

    pub(super) fn v1_wrapper(dir: &str, argv: Vec<OsString>) -> Vec<OsString> {
        let mut wrapped: Vec<OsString> = vec!["/bin/sh".into(), "-c".into(), r#"{ echo 0 >| "$0"/tasks; } 2>/dev/null; exec "$@""#.into(), dir.into()];
        wrapped.extend(argv);
        wrapped
    }
}

#[cfg(test)]
mod tests {
    use super::cap::*;

    #[test]
    fn the_cap_sits_beside_the_sessions_own_cgroup_or_is_shared_when_nested() {
        let v2 = layout("0::/user.slice/user-1000.slice/session-3.scope\n").unwrap();
        assert_eq!(v2, Layout { dir: format!("/sys/fs/cgroup/user.slice/user-1000.slice/{NAME}"), v2: true, reuse: false });
        let v1 = layout("12:pids:/user.slice\n4:memory,hugetlb:/user.slice/a:b\n0::/\n").unwrap();
        assert_eq!((v1.dir.as_str(), v1.v2, v1.reuse), ("/sys/fs/cgroup/memory/user.slice/a:b/claude-code-bash", false, false));
        let root = layout("0::/\n").unwrap();
        assert_eq!(root.dir, "/sys/fs/cgroup/claude-code-bash");
        let nested = layout(&format!("0::/user.slice/{NAME}\n")).unwrap();
        assert!(nested.reuse);
        assert_eq!(nested.dir, format!("/sys/fs/cgroup/user.slice/{NAME}"));
        assert_eq!(layout("1:cpu:/x\nno colons\n"), None);
    }

    #[test]
    fn a_limit_is_the_size_asked_for_or_what_the_host_can_spare() {
        const GIB: u64 = 1 << 30;
        assert_eq!(parse_size("8g"), Some(8 * GIB));
        assert_eq!(parse_size("8GiB"), Some(8 * GIB));
        assert_eq!(parse_size("1.5 m"), Some(1_572_864));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("0"), None);
        assert_eq!(parse_size("lots"), None);
        assert_eq!(parse_size("8x"), None);
        assert_eq!(limit(Some(GIB / 2), 64 * GIB), Some(GIB / 2));
        let total = 64.0 * GIB as f64;
        assert_eq!(limit(None, 64 * GIB), Some((total - total * 0.15).floor() as u64));
        assert_eq!(limit(None, 8 * GIB), Some(6 * GIB));
        assert_eq!(limit(None, 2 * GIB), None);
    }

    #[test]
    fn making_the_cap_writes_its_limit() {
        let root = std::env::temp_dir().join(format!("tool-cgroup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.join(NAME).to_string_lossy().into_owned();
        let v2 = Layout { dir, v2: true, reuse: false };
        create(&v2, 4096).unwrap();
        assert_eq!(std::fs::read_to_string(root.join(NAME).join("memory.max")).unwrap(), "4096");
        create(&Layout { v2: false, ..v2.clone() }, 8192).unwrap();
        assert_eq!(std::fs::read_to_string(root.join(NAME).join("memory.limit_in_bytes")).unwrap(), "8192");
        let missing = Layout { dir: root.join("absent/deeper").to_string_lossy().into_owned(), ..v2 };
        assert!(create(&missing, 1).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn oom_kills_are_read_and_a_v1_command_moves_itself_in_first() {
        assert_eq!(oom_kills("low 0\nhigh 0\nmax 3\noom 2\noom_kill 2\noom_group_kill 0\n"), Some(2));
        assert_eq!(oom_kills("oom_kill_disable 0\nunder_oom 0\n"), None);
        let argv = v1_wrapper("/sys/fs/cgroup/memory/x/claude-code-bash", vec!["/bin/bash".into(), "-c".into(), "make".into()]);
        assert_eq!(argv, ["/bin/sh", "-c", r#"{ echo 0 >| "$0"/tasks; } 2>/dev/null; exec "$@""#, "/sys/fs/cgroup/memory/x/claude-code-bash", "/bin/bash", "-c", "make"]);
    }
}
