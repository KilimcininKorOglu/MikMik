use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Automounter {
    None,
    Linux,
    Macos,
}

pub(crate) struct Hosts {
    prepared: Option<bool>,
    automounter: Automounter,
    automount_points: Vec<String>,
    own_places: Vec<String>,
    granted_places: Vec<String>,
    repository_granted: Vec<String>,
    places_of_vouched: Vec<String>,
    grants_of_vouched: Vec<String>,
    trusts_writer: bool,
    link_texts: HashMap<String, Option<String>>,
    fixed_folders: HashMap<String, bool>,
    search_domains: Option<Option<Vec<String>>>,
    pub(crate) dropped: Vec<String>,
}

impl Hosts {
    pub(crate) fn new(own_places: Vec<String>, granted_places: Vec<String>, repository_granted: Vec<String>) -> Hosts {
        Hosts {
            prepared: None,
            automounter: Automounter::None,
            automount_points: vec![],
            own_places,
            granted_places,
            repository_granted,
            places_of_vouched: vec![],
            grants_of_vouched: vec![],
            trusts_writer: false,
            link_texts: HashMap::new(),
            fixed_folders: HashMap::new(),
            search_domains: None,
            dropped: vec![],
        }
    }

    fn prepare(&mut self) -> bool {
        if let Some(ok) = self.prepared {
            return ok;
        }
        self.prepared = Some(false);
        let macos = cfg!(target_os = "macos");
        if if macos { macos_automounter() } else { linux_automounter() } {
            if macos {
                self.automounter = Automounter::Macos;
            } else {
                self.automounter = Automounter::Linux;
                let Some(points) = autofs_points() else { return false };
                self.automount_points = points;
            }
        }
        if self.automounter != Automounter::None {
            for place in self.own_places.clone() {
                if let Ok(real) = crate::platform::canonicalize(&place) {
                    self.own_places.push(real.to_string_lossy().into_owned());
                }
            }
            for place in self.granted_places.clone() {
                if let Some(landing) = self.walk(&place, false, false) {
                    self.granted_places.push(landing);
                }
            }
            self.own_places.extend(self.granted_places.iter().cloned());
            self.places_of_vouched = self.own_places.iter().chain(self.repository_granted.iter()).cloned().collect();
            self.grants_of_vouched = self.granted_places.iter().chain(self.repository_granted.iter()).cloned().collect();
        }
        self.prepared = Some(true);
        true
    }

    pub(crate) fn drops(&mut self, what: &str, entry: &str, path: &str, source: &str) -> bool {
        let vouched = matches!(source, "userSettings" | "flagSettings" | "policySettings");
        if vouched && (what == "write deny" || what == "Edit rule") {
            return false;
        }
        if !self.prepare() || self.automounter == Automounter::None {
            return false;
        }
        let spellings: Vec<String> = if glob(path) { vec![] } else { vec![path.to_string()] }.into_iter().chain(glob(path).then(|| glob_base(path))).collect();
        self.trusts_writer = vouched;
        if !spellings.iter().any(|p| self.names_another_computer(p, vouched)) && !spellings.iter().any(|p| self.walk(p, vouched, true).is_some()) {
            return false;
        }
        let label = format!("{what} {entry} from {source}");
        if !self.dropped.contains(&label) {
            crate::skills::debug_log_at("WARN", &format!("[sandbox] dropped the {label}: it names another computer, and the sandbox would call out to that computer before each command"));
            self.dropped.push(label);
        }
        true
    }

    fn automounted(&self, e: &str) -> bool {
        match self.automounter {
            Automounter::Macos => net_prefix(e).is_some(),
            Automounter::Linux => net_prefix(e).is_some_and(|p| p.starts_with("/net/")),
            Automounter::None => false,
        }
    }

    fn search_domain(&mut self) -> Option<String> {
        if self.search_domains.is_none() {
            self.search_domains = Some(resolv_search_domains());
        }
        let domains = self.search_domains.clone().flatten()?;
        let own = own_host();
        domains.first().cloned().or_else(|| own.find('.').map(|s| own[s + 1..].to_string()))
    }

    fn same_with_domain(&mut self, e: &str, o: &str) -> bool {
        let (h, g) = if e.contains('.') { (o.to_string(), e.trim_end_matches('.').to_string()) } else { (e.to_string(), o.trim_end_matches('.').to_string()) };
        if h.contains('.') || !g.starts_with(&format!("{h}.")) {
            return false;
        }
        let y = self.search_domain();
        let domains = self.search_domains.clone().flatten().unwrap_or_default();
        y.as_ref().is_some_and(|y| g == format!("{h}.{y}")) || (self.trusts_writer && (y.is_none() || self.automounter == Automounter::Macos || domains.iter().any(|b| g == format!("{h}.{b}"))))
    }

    fn host_covers(&mut self, e: Option<&str>, o: Option<&str>) -> bool {
        let (Some(e), Some(o)) = (e, o) else { return false };
        if !glob(e) {
            return false;
        }
        let mut h = vec![e.to_string()];
        let b = o.trim_end_matches('.').to_string();
        let mut g = vec![o.to_string()];
        if self.trusts_writer {
            h.push(e.trim_end_matches('.').to_string());
            g.push(b.clone());
        }
        let y = self.search_domain();
        let domains = self.search_domains.clone().flatten().unwrap_or_default();
        let r: Vec<String> = match &y {
            None => vec![],
            Some(_) if self.trusts_writer && !domains.is_empty() => domains,
            Some(y) => vec![y.clone()],
        };
        match b.find('.') {
            Some(w) => {
                if r.contains(&b[w + 1..].to_string()) {
                    g.push(b[..w].to_string());
                }
            }
            None if b == o => g.extend(r.iter().flat_map(|a| [format!("{b}.{a}"), format!("{b}.{a}.")])),
            None => {}
        }
        if self.trusts_writer && (y.is_none() || self.automounter == Automounter::Macos) {
            if let Some(w) = b.find('.') {
                g.push(b[..w].to_string());
            } else if let Some(i) = e.find('.') {
                h.push(e[..i].to_string());
            }
        }
        h.iter().any(|a| g.iter().any(|d| glob_match(&a.to_lowercase(), &d.to_lowercase())))
    }

    fn this_computer(&self, e: &str) -> bool {
        let o = e.trim_end_matches('.');
        matches!(o, "localhost" | "127.0.0.1" | "::1" | "[::1]" | "--1.ipv6-literal.net") || (o.starts_with("127.") && o.parse::<std::net::Ipv4Addr>().is_ok()) || o == own_host()
    }

    fn names_another_computer(&mut self, e: &str, vouched_places: bool) -> bool {
        if !self.automounted(e) {
            return false;
        }
        let y = host(e);
        let own = own_host();
        let b = match &y {
            Some(y) if !y.trim_end_matches('.').ends_with(".ipv6-literal.net") => ((self.trusts_writer || !y.ends_with('.')) && self.this_computer(y)) || self.same_with_domain(y, &own),
            _ => false,
        };
        let named = match &y {
            Some(y) => !y.chars().all(|c| c == '*' || c == '?') && !b,
            None => e.split('/').filter(|r| !r.is_empty() && *r != ".").count() > 2,
        };
        if !named {
            return false;
        }
        let grants: Vec<String> = if self.trusts_writer { self.grants_of_vouched.clone() } else { vec![] };
        if grants.iter().any(|r| self.host_covers(host(r).as_deref(), y.as_deref())) {
            return false;
        }
        let places = if vouched_places { self.places_of_vouched.clone() } else { self.own_places.clone() };
        places.iter().all(|r| {
            let a = host(r);
            let elsewhere = net_prefix(e).is_some() && (y.is_none() || y != a);
            elsewhere
                && !self.host_covers(y.as_deref(), a.as_deref())
                && !matches!((&y, &a), (Some(y), Some(a)) if (vouched_places && (y == a || (self.trusts_writer && y.trim_end_matches('.') == a.trim_end_matches('.')))) || self.same_with_domain(y, a))
        })
    }

    fn fixed_folder(&mut self, e: &str) -> bool {
        if let Some(&s) = self.fixed_folders.get(e) {
            return s;
        }
        let proc = proc_path(e);
        let parent = parent(e);
        let mut y = proc || parent == e || self.fixed_folder(&parent);
        if y && !proc {
            y = false;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // SAFETY: getuid has no preconditions.
                let uid = unsafe { libc::getuid() };
                if let Ok(meta) = std::fs::metadata(e) {
                    let c_path = std::ffi::CString::new(e).unwrap_or_default();
                    // SAFETY: c_path is a valid NUL-terminated string.
                    let writable = unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } == 0;
                    let code = crate::platform::errno(&std::io::Error::last_os_error());
                    y = !writable && uid != 0 && meta.uid() == 0 && meta.mode() & 0o022 == 0 && matches!(code, Some(libc::EACCES | libc::EPERM | libc::EROFS));
                }
            }
        }
        self.fixed_folders.insert(e.to_string(), y);
        y
    }

    fn walk(&mut self, e: &str, vouched: bool, deny_walk: bool) -> Option<String> {
        let mut g: std::collections::VecDeque<String> = e.split('/').map(str::to_string).collect();
        let mut y: Vec<String> = Vec::new();
        let mut hops = 0;
        let mut w: Option<usize> = None;
        while let Some(r) = g.pop_front() {
            if r.is_empty() || r == "." {
                continue;
            }
            if r == ".." {
                y.pop();
                if w.is_some_and(|w| y.len() <= w) {
                    w = None;
                }
                continue;
            }
            let a = format!("/{}", y.join("/"));
            let d = if y.is_empty() { format!("/{r}") } else { format!("{a}/{r}") };
            if self.names_another_computer(&d, vouched) {
                return Some(d);
            }
            if self.automounted(&d) {
                if host(&a).is_some() {
                    w.get_or_insert(y.len());
                }
                y.push(r);
                continue;
            }
            let stop = w.is_some()
                || (deny_walk
                    && match self.automounter {
                        Automounter::Macos => !["/", "/volumes"].contains(&a.to_lowercase().as_str()) && !MACOS_DATA.contains(&d.to_lowercase().as_str()),
                        _ => self.automount_points.contains(&a) && !self.own_places.iter().any(|p| format!("{p}/").starts_with(&format!("{d}/"))),
                    })
                || (self.automounter == Automounter::Macos && parent(&a).to_lowercase() == "/volumes")
                || (deny_walk && !(self.fixed_folder(&a) || proc_path(&d)));
            if stop {
                w.get_or_insert(y.len());
                y.push(r);
                continue;
            }
            if !self.link_texts.contains_key(&d) {
                let text = match std::fs::read_link(&d) {
                    Ok(t) => Some(t.to_string_lossy().into_owned()),
                    Err(err) if crate::platform::errno(&err) == Some(libc::EINVAL) => None,
                    Err(_) => {
                        let rest: Vec<String> = std::iter::once(d.clone()).chain(g.iter().cloned()).collect();
                        let whole = rest.join("/");
                        return ((!self.trusts_writer && proc_pid(&d)) || (hops > 0 && self.names_another_computer(&whole, vouched))).then_some(whole);
                    }
                };
                self.link_texts.insert(d.clone(), text);
            }
            let Some(text) = self.link_texts.get(&d).cloned().flatten() else {
                y.push(r);
                continue;
            };
            hops += 1;
            if hops > MAX_HOPS {
                return None;
            }
            if text.starts_with('/') {
                y.clear();
            }
            for part in text.split('/').rev() {
                g.push_front(part.to_string());
            }
        }
        None
    }
}

const MAX_HOPS: usize = 40;
const MACOS_DATA: [&str; 3] = ["/system/volumes", "/system/volumes/data", "/system/volumes/data/volumes"];

fn glob(e: &str) -> bool {
    e.contains(['*', '?', '[', ']'])
}

fn glob_base(e: &str) -> String {
    let parts: Vec<&str> = e.split('/').collect();
    let at = parts.iter().position(|s| glob(s)).unwrap_or(parts.len());
    let base = parts[..at].join("/");
    if base.is_empty() { "/".into() } else { base }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|i| go(&p[1..], &t[i..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    go(&p, &t)
}

fn proc_path(e: &str) -> bool {
    cfg!(target_os = "linux") && (e == "/proc" || e.starts_with("/proc/"))
}

fn proc_pid(e: &str) -> bool {
    e.strip_prefix("/proc/").is_some_and(|rest| {
        let digits = rest.split('/').next().unwrap_or("");
        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
    })
}

fn parent(e: &str) -> String {
    Path::new(e).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| e.to_string())
}

fn folded(e: &str) -> String {
    e.chars().filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)).collect::<String>().to_lowercase()
}

fn host_segments(n: &[String], fold: bool) -> bool {
    let f = |s: &str| if fold { folded(s) } else { s.to_string() };
    (n.len() == 2 && f(&n[0]) == "net") || (n.len() == 3 && f(&n[0]) == "network" && f(&n[1]) == "servers")
}

fn net_prefix(e: &str) -> Option<String> {
    if !e.starts_with('/') {
        return None;
    }
    let (mut n, mut t): (Vec<String>, Vec<String>) = (vec![], vec![]);
    for r in e.split('/') {
        if r.is_empty() || r == "." {
            continue;
        }
        if r == ".." {
            n.pop();
            t.pop();
            continue;
        }
        n.push(r.to_string());
        t.push(if n.len() <= 2 { folded(r) } else { r.to_string() });
        if host_segments(&t, false) {
            return Some(format!("/{}", n.join("/")));
        }
    }
    None
}

fn host(e: &str) -> Option<String> {
    if !e.starts_with('/') {
        return None;
    }
    let mut n: Vec<String> = vec![];
    for t in e.split('/') {
        if t.is_empty() || t == "." {
            continue;
        }
        if t == ".." {
            n.pop();
            continue;
        }
        n.push(t.to_string());
        if host_segments(&n, true) {
            return Some(t.to_ascii_lowercase());
        }
    }
    None
}

fn own_host() -> String {
    crate::platform::hostname().unwrap_or_default().to_ascii_lowercase()
}

fn resolv_search_domains() -> Option<Vec<String>> {
    let text = match std::fs::read_to_string("/etc/resolv.conf") {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(vec![]),
        Err(_) => return None,
    };
    let lines: Vec<Vec<String>> = text.lines().map(|l| l.split(['#', ';']).next().unwrap_or("").split_whitespace().map(str::to_string).collect()).collect();
    Some(lines.into_iter().rev().find(|w| matches!(w.first().map(String::as_str), Some("search" | "domain"))).map(|w| w[1..].iter().map(|d| d.trim_end_matches('.').to_ascii_lowercase()).collect()).unwrap_or_default())
}

fn unescape_octal(e: &str) -> String {
    let b = e.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push(((b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32) as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn linux_automounter() -> bool {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else { return false };
    linux_net_map(&text)
}

fn linux_net_map(mountinfo: &str) -> bool {
    let Some(line) = mountinfo.lines().rev().find(|l| l.split(' ').nth(4) == Some("/net")) else { return false };
    let mut fields = line.split(" - ").nth(1).unwrap_or("").split(' ');
    let (kind, source, options) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""), fields.next().unwrap_or(""));
    let map = source == "-hosts" || {
        let name = source.rsplit('/').next().unwrap_or(source);
        name == "auto.net" || name == "auto.smb"
    };
    kind == "autofs" && map && options.split(',').any(|o| o == "indirect")
}

fn autofs_points() -> Option<Vec<String>> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    Some(autofs_points_in(&text))
}

fn autofs_points_in(mountinfo: &str) -> Vec<String> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let mut halves = l.split(" - ");
            let (head, tail) = (halves.next()?, halves.next()?);
            let point = head.split(' ').nth(4)?;
            tail.starts_with("autofs ").then(|| unescape_octal(point))
        })
        .collect()
}

fn macos_automounter() -> bool {
    let Ok(text) = std::fs::read_to_string("/etc/auto_master") else { return false };
    let mapped = text.lines().any(|l| {
        let mut w = l.split('#').next().unwrap_or("").split_whitespace();
        w.next().map(str::to_lowercase).as_deref() == Some("/net") && w.next() == Some("-hosts")
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        mapped && matches!((std::fs::metadata("/net"), std::fs::metadata("/Users")), (Ok(a), Ok(b)) if a.dev() != b.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = mapped;
        false
    }
}

pub(crate) fn is_automount_root(path: &Path) -> bool {
    let listed = crate::env_registry::env_str("CLAUDE_CODE_AUTOMOUNT_ROOTS").is_some_and(|roots| {
        let delimiter = if cfg!(windows) { ';' } else { ':' };
        roots.split(delimiter).any(|root| {
            if !crate::platform::is_absolute(root) {
                return false;
            }
            let root = Path::new(root);
            #[cfg(windows)]
            let root = &std::env::current_dir().unwrap_or_default().join(root);
            crate::config::normalize_lexically(root) == path
        })
    });
    listed || is_autofs_map_root(path)
}

#[cfg(target_os = "linux")]
pub(crate) fn is_autofs_map_root(path: &Path) -> bool {
    use std::collections::HashSet;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Mutex;
    struct Seen {
        not_map_roots: HashSet<std::path::PathBuf>,
        passing_failures: HashMap<std::path::PathBuf, u32>,
    }
    static SEEN: std::sync::LazyLock<Mutex<Seen>> =
        std::sync::LazyLock::new(|| Mutex::new(Seen { not_map_roots: HashSet::new(), passing_failures: HashMap::new() }));
    const AUTOFS_SUPER_MAGIC: i64 = 391;
    const ASKED: u32 = 2;
    if path == Path::new("/") || path.parent() != Some(Path::new("/")) {
        return false;
    }
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.not_map_roots.contains(path) {
        return false;
    }
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        seen.not_map_roots.insert(path.to_path_buf());
        return false;
    };
    // SAFETY: `name` is NUL-terminated and `stat` is a plain out-buffer.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(name.as_ptr(), &mut stat) } == 0 {
        if stat.f_type as i64 == AUTOFS_SUPER_MAGIC {
            seen.passing_failures.remove(path);
            return true;
        }
    } else {
        let error = std::io::Error::last_os_error();
        let code = crate::platform::errno(&error).unwrap_or_default();
        let settled = matches!(code, libc::ENOENT | libc::ENOTDIR | libc::EACCES | libc::EPERM | libc::ENOSYS | libc::ENOTSUP)
            || code == libc::EOPNOTSUPP;
        let asked = seen.passing_failures.get(path).copied().unwrap_or(0) + 1;
        if !settled && asked < ASKED {
            seen.passing_failures.insert(path.to_path_buf(), asked);
            crate::skills::debug_log_line(&format!(
                "autofs map root check: statfs of {} failed ({}); asked again once",
                path.display(),
                crate::node_path::error_code(&error)
            ));
            return false;
        }
    }
    seen.not_map_roots.insert(path.to_path_buf());
    false
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_autofs_map_root(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_net_hosts_map_is_read_from_mountinfo() {
        let hosts = "36 25 0:32 / /net rw,relatime shared:20 - autofs -hosts rw,fd=7,pgrp=1,timeout=300,minproto=5,maxproto=5,indirect\n";
        assert!(linux_net_map(hosts));
        assert!(linux_net_map("36 25 0:32 / /net rw - autofs /etc/auto.net rw,indirect\n"));
        assert!(!linux_net_map("36 25 0:32 / /net rw - autofs /etc/auto.misc rw,indirect\n"));
        assert!(!linux_net_map("36 25 0:32 / /net rw - autofs -hosts rw,direct\n"));
        assert_eq!(autofs_points_in(&format!("{hosts}40 25 0:33 / /mnt/a\\040b rw - autofs auto.misc rw\n41 25 0:34 / /home rw - ext4 /dev/sda rw\n")), vec!["/net".to_string(), "/mnt/a b".to_string()]);
    }

    #[test]
    fn a_net_path_names_its_host() {
        assert_eq!(net_prefix("/net/FileServer/share/x").as_deref(), Some("/net/FileServer"));
        assert_eq!(host("/net/FileServer/share").as_deref(), Some("fileserver"));
        assert_eq!(host("/Network/Servers/box/x").as_deref(), Some("box"));
        assert_eq!(host("/home/u"), None);
        assert_eq!(host("/net"), None);
    }

    #[test]
    fn a_deny_on_another_linux_host_is_dropped_unless_a_place_of_ours_lives_there() {
        let mut hosts = Hosts::new(vec!["/home/u".into()], vec![], vec![]);
        hosts.prepared = Some(true);
        hosts.automounter = Automounter::Linux;
        hosts.automount_points = vec!["/net".into()];
        assert!(hosts.names_another_computer("/net/fileserver/secrets", false));
        assert!(!hosts.names_another_computer("/net/localhost/secrets", false));
        assert!(!hosts.names_another_computer("/srv/secrets", false));
        let mut ours = Hosts::new(vec!["/net/fileserver/home/u".into()], vec![], vec![]);
        ours.prepared = Some(true);
        ours.automounter = Automounter::Linux;
        assert!(!ours.names_another_computer("/net/fileserver/secrets", false));
        assert!(ours.drops("read deny", "/net/other/x", "/net/other/x", "userSettings"));
        assert!(!ours.drops("write deny", "/net/other/x", "/net/other/x", "userSettings"));
        assert_eq!(ours.dropped, vec!["read deny /net/other/x from userSettings".to_string()]);
    }
}
