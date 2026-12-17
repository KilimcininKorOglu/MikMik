use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::git::{self, GitOut, Layout};
use super::Failure;

pub(super) fn tn(text: &str) -> String {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\u{2028}\u{2029}]+").expect("static regex"));
    RE.replace_all(text, " ").into_owned()
}

pub(super) fn clip(text: &str, max: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= max {
        return text.to_string();
    }
    let mut units = 0;
    let mut kept = String::new();
    for c in text.chars() {
        if units + c.len_utf16() > max {
            break;
        }
        units += c.len_utf16();
        kept.push(c);
    }
    format!("{kept}\u{2026} [+{} chars]", total - units)
}

pub(super) fn th(path: &str) -> String {
    clip(&tn(path), 120)
}

pub(super) fn names(items: &[String], max: usize) -> String {
    let shown: Vec<String> = items.iter().take(max).map(|item| clip(&tn(item), 120)).collect();
    let more = items.len().saturating_sub(max);
    if more > 0 { format!("{} and {more} more", shown.join(", ")) } else { shown.join(", ") }
}

pub(super) fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

pub(super) fn raw_stderr(out: &GitOut) -> &str {
    if out.withheld_stderr.is_empty() { &out.stderr } else { &out.withheld_stderr }
}

pub(super) fn shown_stderr(text: &str) -> String {
    clip(&tn(text), 200)
}

fn errno_name(err: &io::Error) -> Option<&'static str> {
    Some(match crate::platform::errno(&err)? {
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EROFS => "EROFS",
        libc::EEXIST => "EEXIST",
        libc::ENOTDIR => "ENOTDIR",
        libc::ELOOP => "ELOOP",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::ENOENT => "ENOENT",
        libc::ENOSPC => "ENOSPC",
        libc::EOPNOTSUPP => "EOPNOTSUPP",
        libc::EMLINK => "EMLINK",
        libc::EISDIR => "EISDIR",
        libc::EBUSY => "EBUSY",
        libc::EMFILE => "EMFILE",
        libc::EINVAL => "EINVAL",
        _ => return None,
    })
}

pub(super) fn code(err: &io::Error) -> Option<&'static str> {
    errno_name(err)
}

pub(super) fn node_error(err: &io::Error, syscall: &str, path: &Path) -> String {
    let what = match crate::platform::errno(&err) {
        Some(libc::EACCES) => "permission denied",
        Some(libc::EPERM) => "operation not permitted",
        Some(libc::EROFS) => "read-only file system",
        Some(libc::EEXIST) => "file already exists",
        Some(libc::ENOTDIR) => "not a directory",
        Some(libc::ELOOP) => "too many symbolic links encountered",
        Some(libc::ENAMETOOLONG) => "name too long",
        Some(libc::ENOENT) => "no such file or directory",
        Some(libc::ENOSPC) => "no space left on device",
        Some(libc::EOPNOTSUPP) => "operation not supported on socket",
        Some(libc::EISDIR) => "illegal operation on a directory",
        _ => return err.to_string(),
    };
    format!("{}: {what}, {syscall} '{}'", errno_name(err).unwrap_or("UNKNOWN"), path.display())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Entry {
    Directory,
    File,
    Other,
    Absent,
}

pub(super) fn entry(path: &Path) -> Entry {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Entry::Directory,
        Ok(meta) if meta.file_type().is_file() && meta.nlink() == 1 => Entry::File,
        Ok(_) => Entry::Other,
        Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => Entry::Absent,
        Err(_) => Entry::Other,
    }
}

pub(super) fn entry_under(base: &Path, parts: &[&str]) -> Entry {
    let mut at = base.to_path_buf();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        match entry(&at) {
            Entry::Directory => {}
            Entry::Absent => return Entry::Absent,
            _ => return Entry::Other,
        }
    }
    match parts.last() {
        Some(last) => entry(&at.join(last)),
        None => entry(&at),
    }
}

pub(super) fn dir_id(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_dir().then(|| format!("{}:{}", meta.dev(), meta.ino()))
}

fn resolved_parts(path: &str) -> Vec<String> {
    let text = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{}/{path}", std::env::current_dir().unwrap_or_default().display())
    };
    let mut parts: Vec<String> = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part.to_string()),
        }
    }
    parts
}

pub(super) fn inside(outer: &Path, inner: &Path) -> bool {
    if !inner.is_absolute() {
        return false;
    }
    let fold = |path: &Path| -> Vec<String> {
        let text = path.to_string_lossy();
        let text = if cfg!(target_os = "macos") { crate::unicode_norm::nfc(&text).to_lowercase() } else { text.into_owned() };
        resolved_parts(&text)
    };
    let (outer, inner) = (fold(outer), fold(inner));
    inner.len() >= outer.len() && inner[..outer.len()] == outer[..]
}

pub(super) fn has_backslash(path: &Path) -> bool {
    path.to_string_lossy().contains('\\')
}

fn absolute_parts(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts
}

fn folded(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff))
        .collect::<String>()
        .to_uppercase()
        .to_lowercase()
}

fn names_network_host(parts: &[&str]) -> bool {
    parts.len() == 2 && folded(parts[0]) == "net" || parts.len() == 3 && folded(parts[0]) == "network" && folded(parts[1]) == "servers"
}

fn network_host(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => {
                parts.push(part);
                if names_network_host(&parts) {
                    return Some(part.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

fn under_network_host(path: &str) -> bool {
    network_host(path).is_some()
}

fn under_network(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => {
                parts.push(part);
                if parts.len() == 1 && parts[0].to_lowercase() == "network" {
                    return true;
                }
            }
        }
    }
    false
}

fn is_net(path: &str) -> bool {
    path.starts_with('/') && matches!(absolute_parts(path).as_slice(), [only] if only.to_lowercase() == "net")
}

fn special_volume(path: &str) -> bool {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)/\.(?:vol|file|nofollow|resolve)(?:/|$)").expect("static regex"));
    static PART: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^\.(?:vol|file|nofollow|resolve)$").expect("static regex"));
    if !RE.is_match(path) || !path.starts_with('/') {
        return false;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => {
                parts.push(part);
                if parts.len() == 1 && PART.is_match(part) {
                    return true;
                }
            }
        }
    }
    false
}

fn names_other_unc_host(path: &str, base: &str) -> bool {
    static DOUBLE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\\/]{2}").expect("static regex"));
    static DEVICE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\\/]\?\?[\\/]").expect("static regex"));
    static LOCAL_DEVICE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\\/]{2}[?.][\\/]").expect("static regex"));
    static DOTS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(^|[\\/])\.{1,2}[. ]*([\\/]|$)").expect("static regex"));
    let device = |text: &str| DEVICE.is_match(text);
    if !(DOUBLE.is_match(path) || device(path)) {
        return false;
    }
    if LOCAL_DEVICE.is_match(path) || device(path) || DOTS.is_match(path) {
        return true;
    }
    let host = |text: &str| -> Option<String> {
        static NOT_UNC: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[\\/]{2}[?.][\\/]").expect("static regex"));
        static UNC: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[\\/]{2}[?.][\\/]unc[\\/]").expect("static regex"));
        static HOST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[\\/]{2}(?:[?.][\\/]unc[\\/])?([^\\/]+)").expect("static regex"));
        if NOT_UNC.is_match(text) && !UNC.is_match(text) {
            return None;
        }
        HOST.captures(text).and_then(|caps| caps.get(1)).map(|host| host.as_str().to_ascii_lowercase())
    };
    let own = host(path);
    own.is_none() || own != host(base)
}

fn firmlinked(path: &str) -> String {
    const FIRMLINKS: [&str; 16] = [
        "usr/local", "usr/libexec/cups", "usr/share/snmp", "AppleInternal", "Applications", "Library", "Users", "Volumes", "cores", "home", "media", "mnt", "opt", "pkg", "private", "sw",
    ];
    let lower = |text: &str| text.to_uppercase().to_lowercase();
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 5 || !parts[0].is_empty() || lower(parts[1]) != "system" || lower(parts[2]) != "volumes" || lower(parts[3]) != "data" {
        return path.to_string();
    }
    let rest = &parts[4..];
    for link in FIRMLINKS {
        let link: Vec<&str> = link.split('/').collect();
        if rest.len() >= link.len() && link.iter().zip(rest).all(|(want, have)| lower(want) == lower(have)) {
            return format!("/{}", rest.join("/"));
        }
    }
    path.to_string()
}

fn home_automounted() -> bool {
    static CACHED: LazyLock<bool> = LazyLock::new(|| {
        let listed = match fs::read_to_string("/etc/auto_master") {
            Ok(text) => text.split('\n').any(|line| {
                let fields: Vec<&str> = line.split('#').next().unwrap_or("").split_whitespace().collect();
                fields.len() >= 2 && fields[0].to_lowercase() == "/home"
            }),
            Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => false,
            Err(_) => return true,
        };
        if listed {
            return true;
        }
        match fs::metadata("/home") {
            Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => true,
            Err(_) => true,
            Ok(home) => fs::metadata("/Users").map_or(true, |users| home.dev() != users.dev()),
        }
    });
    *CACHED
}

fn automount_points(path: &str, home_mounts: bool) -> (Vec<String>, Vec<String>) {
    let (mut complete, mut partial) = (Vec::new(), Vec::new());
    if !path.starts_with('/') {
        return (complete, partial);
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
                continue;
            }
            _ => parts.push(part),
        }
        if parts.len() > 6 {
            continue;
        }
        let spelled = firmlinked(&format!("/{}", parts.join("/")));
        let named: Vec<&str> = spelled.split('/').filter(|part| !part.is_empty()).collect();
        let first = named.first().map(|part| part.to_lowercase());
        match first.as_deref() {
            Some("network") => match named.len() {
                1 => partial.push("/network/".to_string()),
                2 => partial.push(format!("/network/{}/", named[1].to_ascii_lowercase())),
                3 => complete.push(format!("/network/{}/{}", named[1].to_ascii_lowercase(), named[2].to_ascii_lowercase())),
                _ => {}
            },
            Some("home") if home_mounts && named.len() == 2 => complete.push(format!("/home/{}", named[1])),
            _ => {}
        }
    }
    (complete, partial)
}

fn own_automounted_home() -> Option<String> {
    let home = crate::platform::home_dir()?;
    let spelled = firmlinked(&home.to_string_lossy());
    let rest = spelled.strip_prefix("/home/")?;
    let user = rest.split('/').next().filter(|user| !user.is_empty())?;
    Some(format!("/home/{user}"))
}

fn through_automount(path: &str) -> bool {
    if under_network(path) || special_volume(path) {
        return true;
    }
    if !path.starts_with('/') {
        return false;
    }
    let (complete, partial) = automount_points(path, home_automounted());
    if !partial.is_empty() || complete.iter().any(|point| point.starts_with("/network/")) {
        return true;
    }
    let homes: Vec<&String> = complete.iter().filter(|point| point.starts_with("/home/")).collect();
    if !homes.is_empty() {
        let own = own_automounted_home();
        if homes.iter().any(|point| Some(point.as_str()) != own.as_deref()) {
            return true;
        }
    }
    false
}

fn other_automount(path: &str, base: &str) -> bool {
    if !through_automount(path) {
        return false;
    }
    let mounts = home_automounted();
    let own = automount_points(base, mounts).0.into_iter().next();
    let (complete, partial) = automount_points(path, mounts);
    if complete.is_empty() && partial.is_empty() {
        return true;
    }
    let Some(own) = own else { return true };
    complete.iter().any(|point| *point != own) || partial.iter().any(|point| !own.starts_with(point.as_str()))
}

fn foreign_step(path: &str, base: &str) -> bool {
    if special_volume(path) {
        return true;
    }
    if under_network_host(path) {
        let host = network_host(path);
        if host.is_none() || host != network_host(base) {
            return true;
        }
    }
    other_automount(path, base)
}

pub(super) fn names_another_host(text: &str, base: &str) -> bool {
    let resolved = format!("/{}", resolved_parts(&if text.starts_with('/') { text.to_string() } else { format!("{base}/{text}") }).join("/"));
    if names_other_unc_host(text, base) || names_other_unc_host(&resolved, base) {
        return true;
    }
    let own = network_host(base);
    [text, resolved.as_str()].iter().any(|path| {
        if under_network_host(path) {
            let host = network_host(path);
            if host.is_none() || host != own {
                return true;
            }
        }
        under_network(path) || is_net(path) || special_volume(path) || other_automount(path, base)
    })
}

fn link_text(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    let text = target.to_str()?.to_string();
    (!text.contains('\0')).then_some(text)
}

fn route_local(path: &str, anchor: &str, links_left: u32) -> bool {
    if links_left == 0 {
        return false;
    }
    let rooted = path.starts_with('/');
    let steps: Vec<&str> = path.trim_start_matches('/').split('/').filter(|step| !step.is_empty()).collect();
    let mut at = if rooted { "/".to_string() } else { String::new() };
    for (index, step) in steps.iter().enumerate() {
        if *step == "." {
            continue;
        }
        if *step == ".." {
            at = parent(Path::new(&at)).to_string_lossy().into_owned();
            continue;
        }
        at = if at.is_empty() { step.to_string() } else { Path::new(&at).join(step).to_string_lossy().into_owned() };
        if foreign_step(&at, anchor) || under_network(&at) {
            return false;
        }
        let kind = match fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => "symlink",
            Ok(meta) if meta.is_file() => "file",
            Ok(meta) if meta.is_dir() => "dir",
            Ok(_) => "special",
            Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => "absent",
            Err(_) => "other",
        };
        match kind {
            "other" | "special" => return false,
            "symlink" => {
                let Some(target) = link_text(Path::new(&at)) else { return false };
                let up = parent(Path::new(&at)).to_string_lossy().into_owned();
                if names_another_host(&target, &up) {
                    return false;
                }
                let led = if target.starts_with('/') { target } else { format!("{up}/{target}") };
                let rest = steps[index + 1..].join("/");
                let next = if rest.is_empty() { led } else if led.ends_with('/') { format!("{led}{rest}") } else { format!("{led}/{rest}") };
                return route_local(&next, anchor, links_left - 1);
            }
            _ => {}
        }
    }
    true
}

fn route_unsafe(text: &str, base: &str, anchor: &str) -> bool {
    let spelled = if text.starts_with('/') { text.to_string() } else { format!("{base}/{text}") };
    let resolved = format!("/{}", resolved_parts(&spelled).join("/"));
    if !route_local(&spelled, anchor, 40) {
        return true;
    }
    resolved != spelled && !route_local(&resolved, anchor, 40)
}

pub(super) fn host_path(text: &str, base: &Path, anchor: &Path) -> bool {
    let (base, anchor) = (base.to_string_lossy(), anchor.to_string_lossy());
    names_another_host(text, &anchor) || route_unsafe(text, &base, &anchor)
}

pub(super) fn under(base: &Path, name: &str) -> PathBuf {
    if Path::new(name).is_absolute() { PathBuf::from(name) } else { PathBuf::from(format!("{}/{name}", base.display())) }
}

pub(super) fn parent(path: &Path) -> PathBuf {
    path.parent().map_or_else(|| path.to_path_buf(), Path::to_path_buf)
}

fn base_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(super) fn read_small(path: &Path, one_name: bool) -> io::Result<Option<String>> {
    let mut file = fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path)?;
    let before = file.metadata()?;
    if !before.file_type().is_file() || (one_name && before.nlink() != 1) || before.len() > 4096 {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    file.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != before.len() {
        return Ok(None);
    }
    if one_name {
        let after = file.metadata()?;
        if after.nlink() != before.nlink() || after.ctime() != before.ctime() || after.ctime_nsec() != before.ctime_nsec() {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub(super) fn one_line(text: Option<&str>) -> Option<String> {
    let text = text?.trim_end_matches(['\r', '\n']);
    (!text.is_empty() && !text.contains(['\r', '\n', '\0', '\u{FFFD}'])).then(|| text.to_string())
}

pub(super) enum CommonDirFile {
    Absent,
    Says(String),
    Unread,
}

pub(super) fn commondir_file(git_dir: &Path) -> CommonDirFile {
    match read_small(&git_dir.join("commondir"), false) {
        Ok(text) => one_line(text.as_deref()).map_or(CommonDirFile::Unread, CommonDirFile::Says),
        Err(err) if code(&err) == Some("ENOENT") => CommonDirFile::Absent,
        Err(_) => CommonDirFile::Unread,
    }
}

pub(super) fn common_dir_named(file: CommonDirFile, git_dir: &Path) -> Option<PathBuf> {
    let said = match file {
        CommonDirFile::Unread => return None,
        CommonDirFile::Absent => ".".to_string(),
        CommonDirFile::Says(text) => text,
    };
    let said = if said.len() > 1 && said.ends_with('/') { said[..said.len() - 1].to_string() } else { said };
    Some(match said.as_str() {
        "." => git_dir.to_path_buf(),
        "../.." => parent(&parent(git_dir)),
        _ => PathBuf::from(said),
    })
}

fn resolved_as_far_as_it_exists(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut at = path.to_path_buf();
    loop {
        if let Ok(real) = crate::platform::canonicalize(&at) {
            return rest.iter().rev().fold(real, |path, name| path.join(name));
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name.to_os_string());
                at = up.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub(super) fn temp_roots() -> Vec<PathBuf> {
    const SHORT: usize = 44;
    let uid = unsafe { libc::getuid() };
    let leaf = format!("claude-{uid}");
    let base = crate::runtime_env::var("CLAUDE_CODE_TMPDIR").ok().filter(|dir| !dir.is_empty()).unwrap_or_else(|| "/tmp".into());
    let own = PathBuf::from(&base).join(&leaf);
    let child = if own.as_os_str().len() <= SHORT { own.clone() } else { PathBuf::from("/tmp").join(&leaf) };
    let home = crate::platform::home_dir().unwrap_or_default();
    let mut roots = vec![own, child];
    roots.extend(
        ["/dev/stdout", "/dev/stderr", "/dev/null", "/dev/tty", "/dev/dtracehelper", "/dev/autofs_nowait", "/tmp/claude", "/private/tmp/claude"].iter().map(PathBuf::from),
    );
    roots.extend([home.join(".npm/_logs"), home.join(".claude/debug")]);
    if let Some(launched) = crate::config::launch_env("CLAUDE_CODE_TMPDIR").filter(|dir| !dir.is_empty()) {
        let spelled = PathBuf::from(&launched).join(&leaf);
        let short = if spelled.as_os_str().len() <= SHORT { spelled.clone() } else { PathBuf::from("/tmp").join(&leaf) };
        roots.extend([spelled, short]);
    }
    let resolved: Vec<PathBuf> = roots.iter().map(|root| resolved_as_far_as_it_exists(root)).collect();
    roots.extend(resolved);
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(root.clone()));
    roots
}

pub(super) fn enclosing_checkouts(dir: &Path) -> Vec<PathBuf> {
    let home = crate::platform::home_dir().map(|home| crate::platform::canonicalize(&home).unwrap_or(home)).unwrap_or_default();
    let mut out = Vec::new();
    let mut at = dir.to_path_buf();
    loop {
        let up = parent(&at);
        if up == at || inside(&up, &home) {
            break;
        }
        if looks_like_checkout(&up) {
            out.push(up.clone());
        }
        at = up;
    }
    out
}

fn looks_like_checkout(dir: &Path) -> bool {
    if fs::symlink_metadata(dir.join(".git")).is_ok() {
        return true;
    }
    base_name(dir).to_lowercase() != ".git" && ["HEAD", "objects", "refs"].iter().all(|name| fs::metadata(dir.join(name)).is_ok())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Stamps {
    pub objects: String,
    pub info: String,
    pub pack: String,
    pub alternates: String,
    pub http_alternates: String,
}

pub(super) fn stamps(common_dir: &Path) -> Stamps {
    let objects = common_dir.join("objects");
    let stamp = |path: PathBuf| match fs::symlink_metadata(path) {
        Ok(meta) => format!("{}:{}:{}:{}:{}", meta.dev(), meta.ino(), meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128, meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128, meta.size()),
        Err(_) => "absent".into(),
    };
    Stamps {
        objects: fs::symlink_metadata(&objects).map_or_else(|_| "absent".into(), |meta| format!("{}:{}", meta.dev(), meta.ino())),
        info: stamp(objects.join("info")),
        pack: stamp(objects.join("pack")),
        alternates: stamp(objects.join("info").join("alternates")),
        http_alternates: stamp(objects.join("info").join("http-alternates")),
    }
}

#[derive(Clone, Debug)]
pub(super) struct AttributeSetting {
    pub kind: &'static str,
    pub setting: String,
    pub where_: String,
    pub relative: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Checked {
    pub layout: Layout,
    pub git_dir_id: Option<String>,
    pub common_dir_id: Option<String>,
    pub work_tree_id: Option<String>,
    pub stamps: Stamps,
    pub attribute_setting: Option<AttributeSetting>,
    pub filter_drivers: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Misplaced {
    GitFile,
    LinkedWorktree,
    WorkTree,
    IncludedConfig,
    ManyIncludes,
    OldGit,
    BorrowedObjects,
    Reftable,
    RefStorage,
    TempRoot,
    GitDir,
    CommonDir,
}

impl Misplaced {
    pub(super) fn name(self) -> &'static str {
        match self {
            Misplaced::GitFile => "git_file",
            Misplaced::LinkedWorktree => "linked_worktree",
            Misplaced::WorkTree => "work_tree",
            Misplaced::IncludedConfig => "included_config",
            Misplaced::ManyIncludes => "many_includes",
            Misplaced::OldGit => "old_git",
            Misplaced::BorrowedObjects => "borrowed_objects",
            Misplaced::Reftable => "reftable",
            Misplaced::RefStorage => "ref_storage",
            Misplaced::TempRoot => "temp_root",
            Misplaced::GitDir => "git_dir",
            Misplaced::CommonDir => "common_dir",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Tampered {
    pub misplaced: Misplaced,
    pub git_dir: String,
    pub common_dir: String,
    pub detail: Option<&'static str>,
    pub unexamined: bool,
    pub kept_by: Option<&'static str>,
    pub writable: Option<String>,
}

impl Tampered {
    fn new(misplaced: Misplaced, git_dir: &str, common_dir: &str) -> Tampered {
        Tampered { misplaced, git_dir: git_dir.into(), common_dir: common_dir.into(), detail: None, unexamined: false, kept_by: None, writable: None }
    }

    fn detail(mut self, detail: &'static str) -> Tampered {
        self.detail = Some(detail);
        self
    }
}

#[derive(Clone, Debug)]
pub(super) struct Failed {
    pub detail: String,
    pub cause: Option<&'static str>,
    pub why: Option<&'static str>,
}

impl Failed {
    fn plain(detail: impl Into<String>) -> Failed {
        Failed { detail: detail.into(), cause: None, why: None }
    }
}

pub(super) enum Read {
    Read(Box<Checked>),
    Tampered(Tampered),
    Failed(Failed),
}

enum Pointer {
    NotFile,
    Refuse { why: &'static str, admin_dir: Option<PathBuf> },
    Chain { admin_dir: PathBuf, common_dir: PathBuf },
}

fn gitdir_line(text: &str) -> Option<String> {
    one_line(Some(text))?.strip_prefix("gitdir: ").filter(|rest| !rest.is_empty()).map(str::to_string)
}

fn pointer(root: &Path) -> Pointer {
    let dot_git = root.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Err(_) => return Pointer::NotFile,
        Ok(meta) if meta.is_dir() => return Pointer::NotFile,
        Ok(meta) if !meta.file_type().is_file() => return Pointer::Refuse { why: "git_file", admin_dir: None },
        Ok(_) => {}
    }
    let refuse = |why| Pointer::Refuse { why, admin_dir: None };
    let Some(named) = read_small(&dot_git, true).ok().flatten().and_then(|text| gitdir_line(&text)) else { return refuse("git_file") };
    let joined = under(root, &named);
    if host_path(&named, root, root) || has_backslash(&joined) {
        return refuse("git_file");
    }
    let Ok(admin) = crate::platform::canonicalize(&joined) else { return refuse("admin_dir") };
    if has_backslash(&admin) {
        return refuse("admin_dir");
    }
    if base_name(&parent(&admin)) != "worktrees" {
        return Pointer::Refuse { why: "git_file", admin_dir: Some(admin) };
    }
    let common = parent(&parent(&admin));
    if common_dir_named(commondir_file(&admin), &admin).as_deref() != Some(common.as_path()) {
        return Pointer::Refuse { why: "common_dir", admin_dir: Some(admin) };
    }
    let back = one_line(read_small(&admin.join("gitdir"), false).ok().flatten().as_deref())
        .filter(|line| !host_path(line, &admin, root))
        .map(|line| under(&admin, &line))
        .filter(|path| !has_backslash(path))
        .and_then(|path| crate::platform::canonicalize(path).ok());
    if back.as_deref() != Some(dot_git.as_path()) {
        return Pointer::Refuse { why: "back_link", admin_dir: Some(admin) };
    }
    if !placed_as_git_does(&common, root) {
        return Pointer::Refuse { why: "placement", admin_dir: Some(admin) };
    }
    Pointer::Chain { admin_dir: admin, common_dir: common }
}

fn placed_as_git_does(common: &Path, work_tree: &Path) -> bool {
    let parts: Vec<String> = common.to_string_lossy().split('/').filter(|part| !part.is_empty()).map(str::to_lowercase).collect();
    let named = |part: &String| part == ".git" || part.ends_with(".git");
    match parts.split_last() {
        Some((last, earlier)) if named(last) && !earlier.iter().any(named) => {}
        _ => return false,
    }
    if inside(work_tree, common) || inside(common, work_tree) {
        return false;
    }
    !temp_roots().iter().any(|root| inside(root, common))
}

enum Vouch {
    Vouched { git_dir: PathBuf, git_dir_id: String, common_dir: PathBuf, common_dir_id: String },
    Unread(&'static str),
    GitFile,
    Linked(&'static str),
}

fn vouch(root: &Path, git_dir: &str, common_dir: &str, admin_dir: &Path) -> Vouch {
    if host_path(git_dir, root, root) || host_path(common_dir, root, root) || has_backslash(Path::new(git_dir)) || has_backslash(Path::new(common_dir)) {
        return Vouch::Linked("admin_dir");
    }
    let (Ok(git), Ok(common)) = (crate::platform::canonicalize(git_dir), crate::platform::canonicalize(common_dir)) else {
        return Vouch::Unread("the git directory could not be resolved");
    };
    if has_backslash(&git) || has_backslash(&common) {
        return Vouch::Linked("admin_dir");
    }
    let (git_id, admin_id, common_id, above_id) = (dir_id(&git), dir_id(admin_dir), dir_id(&common), dir_id(&parent(&parent(&git))));
    if git_id.is_some() && git_id == common_id {
        return Vouch::GitFile;
    }
    let (Some(git_id), Some(common_id)) = (git_id, common_id) else { return Vouch::Linked("admin_dir") };
    if admin_id.as_deref() != Some(git_id.as_str()) || base_name(&parent(&git)) != "worktrees" || above_id.as_deref() != Some(common_id.as_str()) {
        return Vouch::Linked("admin_dir");
    }
    let device = |id: &str| id.split(':').next().unwrap_or("").to_string();
    if device(&git_id) != device(&common_id) {
        return Vouch::Linked("foreign_mount");
    }
    if common_dir_named(commondir_file(&git), &git).as_deref() != Some(common.as_path()) {
        return Vouch::Linked("common_dir");
    }
    if !placed_as_git_does(&common, root) {
        return Vouch::Linked("placement");
    }
    Vouch::Vouched { git_dir: git, git_dir_id: git_id, common_dir: common, common_dir_id: common_id }
}

pub(super) fn foreign_store(common_dir: &Path) -> Option<Misplaced> {
    if entry(&common_dir.join("reftable")) != Entry::Absent {
        return Some(Misplaced::Reftable);
    }
    borrows_objects(common_dir).then_some(Misplaced::BorrowedObjects)
}

pub(super) fn borrows_objects(common_dir: &Path) -> bool {
    ["alternates", "http-alternates"].iter().any(|name| match entry_under(common_dir, &["objects", "info", name]) {
        Entry::Absent => false,
        Entry::File => !fs::symlink_metadata(common_dir.join("objects").join("info").join(name)).is_ok_and(|meta| meta.is_file() && meta.nlink() == 1 && meta.size() == 0),
        _ => true,
    })
}

struct Reach {
    roots: Vec<PathBuf>,
    fixed: Vec<PathBuf>,
    ids: HashMap<String, PathBuf>,
}

fn reach_for(layout: &Layout) -> Option<Reach> {
    let spelled = |path: &Path| -> Option<Vec<PathBuf>> {
        let resolved = match crate::platform::canonicalize(path) {
            Ok(resolved) => resolved,
            Err(err) if code(&err) == Some("ENOENT") => path.to_path_buf(),
            Err(_) => return None,
        };
        let mut both = vec![path.to_path_buf(), resolved];
        both.dedup();
        Some(both)
    };
    let trees = spelled(&layout.work_tree)?;
    let git = spelled(&layout.git_dir)?;
    let common = spelled(&layout.common_dir)?;
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in trees.iter().chain(&git).chain(&common) {
        if !roots.contains(path) {
            roots.push(path.clone());
        }
    }
    let mut ids = HashMap::new();
    for path in &roots {
        if let Ok(meta) = fs::metadata(path) {
            if meta.is_dir() && meta.ino() != 0 {
                ids.entry(format!("{}:{}", meta.dev(), meta.ino())).or_insert_with(|| path.clone());
            }
        }
    }
    let mut fixed = Vec::new();
    for dir in &git {
        fixed.extend([dir.clone(), dir.join("config"), dir.join("config.worktree"), dir.join("commondir")]);
    }
    for dir in &common {
        fixed.extend([dir.clone(), dir.join("config"), dir.join("worktrees")]);
    }
    Some(Reach { roots, fixed, ids })
}

impl Reach {
    fn inside(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| inside(root, path))
    }

    fn is_root(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| inside(root, path) && inside(path, root))
    }

    fn kept(&self, path: &Path) -> bool {
        self.fixed.iter().any(|fixed| fixed == path)
    }

    fn nested_root(&self, path: &Path) -> bool {
        self.is_root(path) && !self.kept(path) && self.roots.iter().any(|root| inside(root, path) && !inside(path, root))
    }

    fn replaceable(&self, path: &Path) -> bool {
        self.inside(path) && !self.is_root(path) && !self.kept(path)
    }

    fn lands(&self, path: &Path) -> bool {
        self.inside(path) && !self.kept(path)
    }

    fn reachable(&self, path: &Path, links_left: u32) -> Option<bool> {
        let text = path.to_string_lossy().into_owned();
        if !path.is_absolute() || text.contains('\u{FFFD}') {
            return Some(true);
        }
        let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
        let mut at = PathBuf::from("/");
        let mut aliased = false;
        for (index, part) in parts.iter().enumerate() {
            if *part == ".." {
                if aliased {
                    return Some(true);
                }
                at = parent(&at);
                continue;
            }
            let here = at.join(part);
            if self.replaceable(&here) {
                return Some(true);
            }
            let rest = || parts[index + 1..].iter().fold(here.clone(), |path, part| path.join(part));
            let meta = match fs::symlink_metadata(&here) {
                Ok(meta) => meta,
                Err(err) => match code(&err) {
                    Some("ENOENT" | "ENOTDIR") => return Some(self.lands(&rest())),
                    Some("EACCES" | "EPERM") => {
                        aliased = false;
                        at = here;
                        continue;
                    }
                    _ => return None,
                },
            };
            let alias = (meta.is_dir() && meta.ino() != 0).then(|| self.ids.get(&format!("{}:{}", meta.dev(), meta.ino())).cloned()).flatten();
            if meta.file_type().is_symlink() {
                if self.nested_root(&here) {
                    return Some(true);
                }
                let target = fs::read_link(&here).ok()?;
                if links_left == 0 {
                    return None;
                }
                let target_text = target.to_string_lossy();
                if target_text.contains('\u{FFFD}') {
                    return Some(true);
                }
                let mut next = under(&at, &target_text);
                for part in &parts[index + 1..] {
                    next.push(part);
                }
                return self.reachable(&next, links_left - 1);
            }
            if meta.file_type().is_char_device() {
                return Some(self.nested_root(&here));
            }
            if !meta.is_dir() && meta.nlink() > 1 {
                if meta.uid() == unsafe { libc::getuid() } || writable(&here) {
                    return Some(true);
                }
            }
            aliased = alias.as_ref().is_some_and(|alias| *alias != here);
            at = alias.unwrap_or(here);
        }
        Some(self.lands(&at))
    }

    fn first_reachable(&self, paths: &[PathBuf]) -> Reachable {
        let mut unknown = false;
        let mut seen = HashSet::new();
        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            match self.reachable(path, 40) {
                Some(true) => return Reachable::Found(path.clone()),
                Some(false) => {}
                None => unknown = true,
            }
        }
        if unknown { Reachable::Unknown } else { Reachable::Clear }
    }
}

enum Reachable {
    Found(PathBuf),
    Unknown,
    Clear,
}

fn writable(path: &Path) -> bool {
    let Ok(text) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else { return true };
    let ok = unsafe { libc::access(text.as_ptr(), libc::W_OK) } == 0;
    ok || !matches!(crate::platform::errno(&io::Error::last_os_error()), Some(libc::EACCES | libc::EROFS | libc::EPERM))
}

#[derive(Clone, Debug)]
pub(super) struct Listed {
    pub origin: String,
    pub key: String,
    pub value: String,
    pub valueless: bool,
}

pub(super) fn listed(stdout: &str) -> Vec<Listed> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    (0..fields.len() / 2)
        .map(|index| {
            let entry = fields[2 * index + 1];
            let (key, value, valueless) = match entry.find('\n') {
                Some(at) => (&entry[..at], &entry[at + 1..], false),
                None => (entry, "", true),
            };
            Listed { origin: fields[2 * index].to_string(), key: key.to_string(), value: value.to_string(), valueless }
        })
        .collect()
}

fn origin_file(origin: &str, work_tree: &Path) -> Option<PathBuf> {
    origin.strip_prefix("file:").map(|path| under(work_tree, path))
}

fn homes() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = crate::runtime_env::var("HOME").ok().filter(|home| !home.is_empty()).map(PathBuf::from).into_iter().collect();
    if let Some(home) = crate::platform::home_dir() {
        if !out.contains(&home) {
            out.push(home);
        }
    }
    out
}

fn include_targets(value: &str, origin: &str, work_tree: &Path) -> Vec<PathBuf> {
    static TILDE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^~[^/]*/").expect("static regex"));
    if let Some(found) = TILDE.find(value) {
        return homes().into_iter().map(|home| under(work_tree, &format!("{}/{}", home.display(), &value[found.end()..]))).collect();
    }
    let path = if Path::new(value).is_absolute() || value.starts_with("%(prefix)/") {
        value.to_string()
    } else {
        let dir = match origin.strip_prefix("file:") {
            Some(file) => parent(&under(work_tree, file)),
            None => work_tree.to_path_buf(),
        };
        format!("{}/{value}", dir.display())
    };
    if Path::new(&path).is_absolute() { vec![PathBuf::from(path)] } else { Vec::new() }
}

struct Scan {
    keys: Vec<Listed>,
    targets: Vec<PathBuf>,
}

const INCLUDE_KEYS: &str = r"^(include|includeif\..*)\.path$";

fn scan(root: &Path, layout: &Layout, file: Option<&Path>) -> Option<Scan> {
    let file_args: Vec<String> = file.map(|file| vec!["--file".to_string(), file.to_string_lossy().into_owned()]).unwrap_or_default();
    let run = |mut args: Vec<String>, tail: &[&str]| {
        let mut all: Vec<String> = vec!["config".into(), "-z".into(), "--show-origin".into()];
        all.append(&mut args);
        all.extend(tail.iter().map(|arg| arg.to_string()));
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        git::hardened(root, Some(layout), &refs, &[], None)
    };
    let list = run(file_args.clone(), &["--list"]);
    let mut typed = vec!["--type=path".to_string()];
    typed.extend(file_args.clone());
    let includes = run(typed, &["--get-regexp", INCLUDE_KEYS]);
    let missing = file.is_some() && list.exit_code == Some(128) && !raw_stderr(&list).lines().any(|line| line.starts_with("fatal: cannot change to '"));
    if (list.code != 0 && !missing) || (includes.code != 0 && includes.exit_code.is_none()) {
        return None;
    }
    let keys = if missing { Vec::new() } else { listed(&list.text()) };
    let include_key = regex::Regex::new(&format!("(?s){INCLUDE_KEYS}")).expect("static regex");
    let mut directives: Vec<Listed> = keys.iter().filter(|entry| include_key.is_match(&entry.key)).cloned().collect();
    if includes.code == 0 {
        directives.extend(listed(&includes.text()));
    }
    let targets = directives.iter().flat_map(|entry| include_targets(&entry.value, &entry.origin, &layout.work_tree)).collect();
    Some(Scan { keys, targets })
}

fn env_true(value: Option<&str>) -> bool {
    let Some(value) = value.map(|value| value.trim().to_lowercase()) else { return false };
    if ["", "false", "no", "off"].contains(&value.as_str()) {
        return false;
    }
    if ["true", "yes", "on"].contains(&value.as_str()) {
        return true;
    }
    value.trim_start_matches(['-', '+']).chars().all(|c| c.is_ascii_digit()) && value.parse::<i64>().is_ok_and(|n| n != 0)
}

fn system_files() -> Vec<String> {
    if env_true(crate::runtime_env::var("GIT_CONFIG_NOSYSTEM").ok().as_deref()) {
        return Vec::new();
    }
    let mut out: Vec<String> = crate::runtime_env::var("GIT_CONFIG_SYSTEM").ok().filter(|value| !value.is_empty()).into_iter().collect();
    out.push("/etc/gitconfig".into());
    out
}

fn user_files(listed_by_git: &[String], work_tree: &Path) -> Vec<PathBuf> {
    let mut out: Vec<String> = listed_by_git.iter().filter(|line| !line.is_empty()).cloned().collect();
    out.extend(system_files());
    if let Ok(global) = crate::runtime_env::var("GIT_CONFIG_GLOBAL") {
        if !global.is_empty() {
            out.push(global);
        }
    }
    let xdg = crate::runtime_env::var("XDG_CONFIG_HOME").ok().filter(|value| !value.is_empty());
    for home in homes() {
        out.push(match &xdg {
            Some(xdg) => format!("{xdg}/git/config"),
            None => format!("{}/.config/git/config", home.display()),
        });
        out.push(format!("{}/.gitconfig", home.display()));
    }
    out.iter().map(|path| under(work_tree, path)).collect()
}

fn foreign_backend(value: Option<&str>) -> bool {
    value.is_some_and(|value| value != "files" && value != "reftable")
}

enum Includes {
    Files { keys: Vec<Listed> },
    TooMany,
    Contributes(PathBuf),
}

fn follow_includes(root: &Path, layout: &Layout, reach: &Reach, targets: &[PathBuf]) -> Option<Includes> {
    let mut seen: HashSet<PathBuf> = targets.iter().cloned().collect();
    let mut keys = Vec::new();
    let mut wave: Vec<PathBuf> = seen.iter().cloned().collect();
    wave.sort();
    let mut files = 0;
    let mut level = 0;
    while !wave.is_empty() {
        if level == 8 || seen.len() > 4096 {
            return Some(Includes::TooMany);
        }
        if let Some(odd) = wave.iter().find(|path| path.to_string_lossy().contains('\u{FFFD}')) {
            return Some(Includes::Contributes(odd.clone()));
        }
        match reach.first_reachable(&wave) {
            Reachable::Found(path) => return Some(Includes::Contributes(path)),
            Reachable::Unknown => return None,
            Reachable::Clear => {}
        }
        let readable: Vec<&PathBuf> = wave.iter().filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_file())).collect();
        files += readable.len();
        if files > 32 {
            return Some(Includes::TooMany);
        }
        let mut next = Vec::new();
        for path in readable {
            let found = scan(root, layout, Some(path))?;
            keys.extend(found.keys);
            for target in found.targets {
                if seen.insert(target.clone()) {
                    next.push(target);
                }
            }
        }
        wave = next;
        level += 1;
    }
    Some(Includes::Files { keys })
}

fn writable_kind(path: &Path, user: &[PathBuf], reach: &Reach) -> String {
    let kind = if user.iter().any(|file| file == path) {
        "user_level"
    } else if reach.kept(path) {
        "repository"
    } else {
        "included"
    };
    let ground = if path.to_string_lossy().contains('\u{FFFD}') {
        "not_text"
    } else if !reach.kept(path) && reach.inside(path) {
        "inside"
    } else {
        "indirect"
    };
    format!("{kind}_{ground}")
}

pub(super) fn shown_path(work_tree: &Path, path: &Path) -> String {
    let text = if inside(work_tree, path) {
        path.strip_prefix(work_tree).map(|rel| rel.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string_lossy().into_owned())
    } else {
        path.to_string_lossy().into_owned()
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > 160 {
        format!("\u{2026}{}", String::from_utf16_lossy(&units[units.len() - 159..]))
    } else {
        text
    }
}

const HOOK_EVENTS: [&str; 28] = [
    "applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-commit",
    "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive", "post-update",
    "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate", "fsmonitor-watchman", "p4-changelist",
    "p4-prepare-changelist", "p4-post-changelist", "p4-pre-submit", "post-index-change",
];

fn hook_name(key: &str) -> Option<String> {
    if HOOK_EVENTS.iter().any(|event| key == format!("hook.{event}.enabled")) {
        return None;
    }
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?s)^hook\.(?:(.*)\.)?(?:command|event|enabled)$").expect("static regex"));
    let caps = RE.captures(key)?;
    Some(caps.get(1).map_or_else(String::new, |name| name.as_str().to_string()))
}

const NAME_NOT_TEXT: &str = "a configured filter driver or hook has a name that is not valid UTF-8";

enum Config {
    Unlistable(&'static str),
    ManyIncludes,
    RefStorage(&'static str),
    Reftable,
    Included(String),
    Pins { filter_drivers: Vec<String>, attribute_setting: Option<AttributeSetting>, config_pins: Vec<(String, String)> },
}

fn read_config(root: &Path, layout: &Layout) -> Config {
    const UNLISTABLE: &str = "could not list the configuration in force";
    let Some(listed) = scan(root, layout, None) else { return Config::Unlistable(UNLISTABLE) };
    let global = git::hardened(root, Some(layout), &["var", "GIT_CONFIG_GLOBAL"], &[], None);
    let system = git::hardened(root, Some(layout), &["var", "GIT_CONFIG_SYSTEM"], &[], None);
    let work_tree = &layout.work_tree;
    let own = |origin: &str| match origin_file(origin, work_tree) {
        None => true,
        Some(path) => path.file_name().is_some_and(|name| name == "config") && inside(&layout.common_dir, &path) && inside(&parent(&path), &layout.common_dir),
    };
    let storage: Vec<&Listed> = listed.keys.iter().filter(|entry| entry.key == "extensions.refstorage").collect();
    let elsewhere: Vec<&&Listed> = storage.iter().filter(|entry| foreign_backend(Some(&entry.value))).collect();
    if !elsewhere.is_empty() {
        return Config::RefStorage(if elsewhere.iter().any(|entry| own(&entry.origin)) { "setting" } else { "ignored_setting" });
    }
    if storage.iter().any(|entry| entry.value == "reftable" && own(&entry.origin)) {
        return Config::Reftable;
    }
    let Some(reach) = reach_for(layout) else { return Config::Unlistable(UNLISTABLE) };
    let lines = |out: &GitOut| if out.code == 0 { out.text().split('\n').map(str::to_string).collect::<Vec<_>>() } else { Vec::new() };
    let mut named = lines(&global);
    named.extend(lines(&system));
    let user = user_files(&named, work_tree);
    let mut in_force: Vec<PathBuf> = listed.keys.iter().filter_map(|entry| origin_file(&entry.origin, work_tree)).collect();
    in_force.extend(user.iter().cloned());
    let included = |path: &Path| Config::Included(writable_kind(path, &user, &reach));
    if let Some(odd) = in_force.iter().find(|path| path.to_string_lossy().contains('\u{FFFD}')) {
        return included(odd);
    }
    match reach.first_reachable(&in_force) {
        Reachable::Found(path) => return included(&path),
        Reachable::Unknown => return Config::Unlistable(UNLISTABLE),
        Reachable::Clear => {}
    }
    let more = match follow_includes(root, layout, &reach, &listed.targets) {
        None => return Config::Unlistable(UNLISTABLE),
        Some(Includes::TooMany) => return Config::ManyIncludes,
        Some(Includes::Contributes(path)) => return included(&path),
        Some(Includes::Files { keys }) => keys,
    };
    let all: Vec<&Listed> = listed.keys.iter().chain(&more).collect();
    let filter = regex::Regex::new(r"(?s)^filter\.(.*)\.(?:clean|smudge|process|required)$").expect("static regex");
    let mut filters: Vec<String> = Vec::new();
    let mut hooks: Vec<String> = Vec::new();
    for entry in &all {
        if let Some(name) = filter.captures(&entry.key).and_then(|caps| caps.get(1)) {
            if !filters.iter().any(|known| known == name.as_str()) {
                filters.push(name.as_str().to_string());
            }
        }
        if let Some(name) = hook_name(&entry.key) {
            if !hooks.contains(&name) {
                hooks.push(name);
            }
        }
    }
    if filters.iter().chain(&hooks).any(|name| name.contains('\u{FFFD}')) {
        return Config::Unlistable(NAME_NOT_TEXT);
    }
    let mut pins: Vec<(String, String)> = Vec::new();
    for name in &filters {
        for (key, value) in [("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")] {
            pins.push((format!("filter.{name}.{key}"), value.into()));
        }
    }
    for name in &hooks {
        pins.push((format!("hook.{name}.enabled"), "false".into()));
        pins.push((format!("hook.{name}.event"), String::new()));
    }
    let mut config_pins = vec![("GIT_CONFIG_COUNT".to_string(), pins.len().to_string())];
    for (index, (key, value)) in pins.into_iter().enumerate() {
        config_pins.push((format!("GIT_CONFIG_KEY_{index}"), key));
        config_pins.push((format!("GIT_CONFIG_VALUE_{index}"), value));
    }
    Config::Pins { filter_drivers: filters, attribute_setting: attribute_setting(&listed.keys, &more, &user, work_tree), config_pins }
}

fn attribute_setting(listed: &[Listed], included: &[Listed], user: &[PathBuf], work_tree: &Path) -> Option<AttributeSetting> {
    let attr = |entry: &Listed| matches!(entry.key.to_lowercase().as_str(), "core.attributesfile" | "attr.tree");
    let ignore_case = |entry: &Listed| entry.key.to_lowercase() == "core.ignorecase";
    let from_user = |entry: &Listed| origin_file(&entry.origin, work_tree).is_some_and(|path| user.contains(&path));
    let plain = |value: &str| value.is_empty() || value.starts_with('~') && value.split_once('/').is_some_and(|(head, _)| !head.contains('/')) || Path::new(value).is_absolute();
    let user_kept = |entry: &Listed| entry.key.to_lowercase() == "core.attributesfile" && from_user(entry) && plain(&entry.value);
    let from_included = included.iter().find(|entry| attr(entry) || ignore_case(entry));
    let found = from_included.or_else(|| listed.iter().find(|entry| attr(entry) && !user_kept(entry)))?;
    let key = found.key.to_lowercase();
    let (kind, setting) = match key.as_str() {
        "attr.tree" => ("attr_tree", "attr.tree"),
        "core.ignorecase" => ("ignore_case", "core.ignoreCase"),
        _ => ("attributes_file", "core.attributesFile"),
    };
    let where_path = origin_file(&found.origin, work_tree);
    Some(AttributeSetting {
        kind,
        setting: setting.into(),
        where_: where_path.map_or_else(|| found.origin.clone(), |path| shown_path(work_tree, &path)),
        relative: from_included.is_none() && key == "core.attributesfile" && from_user(found),
    })
}

fn worktree_config(root: &Path, layout: &Layout) -> Result<Option<&'static str>, ()> {
    let config = layout.common_dir.join("config").to_string_lossy().into_owned();
    let asked = git::hardened(root, Some(layout), &["config", "--file", &config, "--bool", "--default=false", "extensions.worktreeConfig"], &[], None);
    let file = layout.git_dir.join("config.worktree");
    let standing = match fs::symlink_metadata(&file) {
        Ok(meta) => !(meta.is_file() && meta.nlink() == 1 && meta.size() == 0),
        Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => false,
        Err(_) => return Err(()),
    };
    if asked.code != 0 {
        return Err(());
    }
    if standing {
        return Ok(Some(if inert_worktree_keys_only(&file) { "inert" } else { "file" }));
    }
    Ok(if asked.text().trim() == "false" { None } else { Some("extension") })
}

fn inert_worktree_keys_only(file: &Path) -> bool {
    let Ok(Some(text)) = read_small(file, false) else { return false };
    let mut core = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            core = header.trim_end_matches(']').trim().eq_ignore_ascii_case("core");
            if !core {
                return false;
            }
            continue;
        }
        let key = line.split('=').next().unwrap_or("").trim().to_lowercase();
        if !core || !["hookspath", "untrackedcache", "longpaths"].contains(&key.as_str()) {
            return false;
        }
    }
    true
}

fn git_refused(stderr: &str) -> Option<&'static str> {
    const REFUSALS: [(&str, &str); 9] = [
        ("fatal: detected dubious ownership in repository at ", "git_refused_dubious_ownership"),
        ("fatal: unsafe repository (", "git_refused_dubious_ownership"),
        ("fatal: not a git repository", "git_refused_not_a_repository"),
        ("fatal: bad config ", "git_refused_bad_config"),
        ("fatal: bad numeric config value ", "git_refused_bad_config"),
        ("fatal: bad boolean config value ", "git_refused_bad_config"),
        ("fatal: unable to access ", "git_refused_config_unreadable"),
        ("fatal: unknown repository extension", "git_refused_unknown_extension"),
        ("fatal: Expected git repo version ", "git_refused_unknown_extension"),
    ];
    REFUSALS.iter().find(|(start, _)| stderr.starts_with(start)).map(|(_, cause)| *cause)
}

fn without_newline(text: &str) -> Option<String> {
    text.strip_suffix('\n').map(str::to_string)
}

pub(super) fn read(root: &Path) -> Read {
    let Some(resolved) = (!has_backslash(root)).then(|| crate::platform::canonicalize(root).ok()).flatten() else {
        return Read::Failed(Failed { detail: "the launch directory could not be resolved".into(), cause: Some("launch_folder_unresolved"), why: None });
    };
    if foreign_backend(crate::runtime_env::var("GIT_REFERENCE_BACKEND").ok().as_deref()) {
        let mut tampered = Tampered::new(Misplaced::RefStorage, "", "");
        tampered.kept_by = Some("variable");
        return Read::Tampered(tampered);
    }
    let chain = match pointer(&resolved) {
        Pointer::Refuse { why, admin_dir } => {
            let misplaced = if why == "git_file" { Misplaced::GitFile } else { Misplaced::LinkedWorktree };
            let admin = admin_dir.map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
            return Read::Tampered(Tampered::new(misplaced, &admin, "").detail(why));
        }
        Pointer::Chain { admin_dir, common_dir } => Some((admin_dir, common_dir)),
        Pointer::NotFile => None,
    };
    let ceiling: Vec<String> = {
        let mut dirs: Vec<String> = Vec::new();
        for dir in [parent(&resolved), parent(root)] {
            let text = dir.to_string_lossy().into_owned();
            if !dirs.contains(&text) {
                dirs.push(text);
            }
        }
        dirs
    };
    let env = [("GIT_CEILING_DIRECTORIES", ceiling.join(":"))];
    let rev_parse = |args: &[&str]| {
        let mut all = vec!["rev-parse"];
        all.extend_from_slice(args);
        git::hardened(root, None, &all, &env, None)
    };
    let outs = [rev_parse(&["--absolute-git-dir"]), rev_parse(&["--path-format=absolute", "--git-common-dir"]), rev_parse(&["--show-toplevel"])];
    let parsed = [&outs[0], &outs[1], &outs[2]].map(|out| without_newline(&out.text()));
    let all_ran = outs.iter().all(|out| out.code == 0);
    let read = match parsed {
        [Some(git_dir), Some(common_dir), Some(top)] if all_ran && Path::new(&git_dir).is_absolute() && Path::new(&top).is_absolute() => Some((git_dir, common_dir, top)),
        _ => None,
    };
    let Some((git_dir, common_dir, top)) = read else {
        let said = outs.iter().find(|out| !out.stderr.is_empty());
        let first = &outs[0];
        let cause = if matches!(first.exit_code, Some(126 | 127)) { Some("git_did_not_run") } else { said.and_then(|out| git_refused(raw_stderr(out))) };
        let detail = first_line(said.map_or_else(|| first.text(), |out| out.stderr.clone()).trim()).to_string();
        let why = (first.code == 127 && first.stderr.starts_with(git::GIT_NOT_FOUND)).then_some("git_not_found");
        return Read::Failed(Failed { detail, cause, why });
    };
    if first_line(&common_dir) == "--path-format=absolute" {
        return Read::Tampered(Tampered::new(Misplaced::OldGit, &git_dir, &common_dir));
    }
    if !Path::new(&common_dir).is_absolute() {
        return Read::Tampered(Tampered::new(Misplaced::CommonDir, &git_dir, &common_dir));
    }
    let dot_git = match fs::symlink_metadata(root.join(".git")) {
        Ok(meta) if meta.is_dir() => Some(format!("{}:{}", meta.dev(), meta.ino())),
        Ok(_) => None,
        Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => None,
        Err(err) => return Read::Failed(Failed::plain(node_error(&err, "lstat", &root.join(".git")))),
    };
    if let Some(id) = &dot_git {
        if dir_id(Path::new(&git_dir)).as_deref() != Some(id.as_str()) {
            return Read::Tampered(Tampered::new(Misplaced::GitDir, &git_dir, &common_dir));
        }
        if common_dir != git_dir {
            return Read::Tampered(Tampered::new(Misplaced::CommonDir, &git_dir, &common_dir));
        }
    }
    if let Some(misplaced) = foreign_store(Path::new(&common_dir)) {
        return Read::Tampered(Tampered::new(misplaced, &git_dir, &common_dir));
    }
    let layout = |git: &Path, common: &Path, linked: bool| Layout {
        git_dir: git.to_path_buf(),
        common_dir: common.to_path_buf(),
        work_tree: PathBuf::from(&top),
        checkout_linked: linked,
        admin_dir: None,
        borrowed_objects: None,
        config_pins: Vec::new(),
        pinned_index_file: None,
        worktree_config: None,
    };
    let Some(dot_git) = dot_git else {
        let Some((admin, _)) = &chain else {
            return Read::Tampered(Tampered::new(Misplaced::GitFile, &git_dir, &common_dir).detail("git_file"));
        };
        return match vouch(&resolved, &git_dir, &common_dir, admin) {
            Vouch::Unread(detail) => Read::Failed(Failed { detail: detail.into(), cause: None, why: Some("changed_under_read") }),
            Vouch::GitFile => Read::Tampered(Tampered::new(Misplaced::GitFile, &git_dir, &common_dir).detail("git_file")),
            Vouch::Linked(detail) => Read::Tampered(Tampered::new(Misplaced::LinkedWorktree, &git_dir, &common_dir).detail(detail)),
            Vouch::Vouched { git_dir: git, git_dir_id, common_dir: common, common_dir_id } => {
                checked(root, &resolved, layout(&git, &common, true), Some(git_dir_id), Some(common_dir_id))
            }
        };
    };
    checked(root, &resolved, layout(Path::new(&git_dir), Path::new(&common_dir), false), Some(dot_git), None)
}

fn checked(root: &Path, resolved: &Path, mut layout: Layout, git_dir_id: Option<String>, common_dir_id: Option<String>) -> Read {
    let tampered = |misplaced, layout: &Layout| Tampered::new(misplaced, &layout.git_dir.to_string_lossy(), &layout.common_dir.to_string_lossy());
    let tree_id = dir_id(resolved);
    let top_id = if layout.work_tree == resolved { tree_id.clone() } else { dir_id(&layout.work_tree) };
    if tree_id.is_none() || top_id != tree_id {
        let mut refused = tampered(Misplaced::WorkTree, &layout);
        refused.unexamined = tree_id.is_none();
        return Read::Tampered(refused);
    }
    layout.work_tree = resolved.to_path_buf();
    let store = stamps(&layout.common_dir);
    if store.info == "absent" || store.pack == "absent" {
        return Read::Failed(Failed {
            detail: "objects/info or objects/pack is missing from the git directory (running git init again in the checkout puts them back)".into(),
            cause: Some("git_dir_objects_folder_missing"),
            why: None,
        });
    }
    if layout.checkout_linked {
        match worktree_config(root, &layout) {
            Err(()) => return Read::Failed(Failed::plain("could not read extensions.worktreeConfig")),
            Ok(Some("file")) => return Read::Tampered(tampered(Misplaced::LinkedWorktree, &layout).detail("worktree_config")),
            Ok(found) => layout.worktree_config = found,
        }
    }
    match read_config(root, &layout) {
        Config::Unlistable(detail) => Read::Failed(Failed::plain(detail)),
        Config::ManyIncludes => Read::Tampered(tampered(Misplaced::ManyIncludes, &layout)),
        Config::RefStorage(kept_by) => {
            let mut refused = tampered(Misplaced::RefStorage, &layout);
            refused.kept_by = Some(kept_by);
            Read::Tampered(refused)
        }
        Config::Reftable => Read::Tampered(tampered(Misplaced::Reftable, &layout)),
        Config::Included(writable) => {
            let mut refused = tampered(Misplaced::IncludedConfig, &layout);
            refused.writable = Some(writable);
            Read::Tampered(refused)
        }
        Config::Pins { filter_drivers, attribute_setting, config_pins } => {
            layout.config_pins = config_pins;
            Read::Read(Box::new(Checked { layout, git_dir_id, common_dir_id, work_tree_id: tree_id, stamps: store, attribute_setting, filter_drivers }))
        }
    }
}

pub(super) fn root_refusal(root: &Path) -> Option<String> {
    let mut spellings = vec![crate::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())];
    if !spellings.contains(&root.to_path_buf()) {
        spellings.push(root.to_path_buf());
    }
    if spellings.iter().any(|path| path.parent().is_none()) {
        return Some("Not uploading this working tree: this checkout\u{2019}s git root is the filesystem root. Start from a project folder that is its own repository.".into());
    }
    let resolve = |path: PathBuf| crate::platform::canonicalize(&path).unwrap_or(path);
    let home = crate::platform::home_dir().map(resolve);
    let config_home = resolve(crate::config::config_dir());
    for path in &spellings {
        if home.as_ref().is_some_and(|home| inside(path, home)) {
            return Some("Not uploading this working tree: this checkout\u{2019}s git root is your home directory, or a folder above it (a repository rooted there makes every folder under it part of it, so the upload would carry your tracked home files). Start from a project folder that is its own repository, or work on these files from a separate clone.".into());
        }
        if config_home.is_absolute() && (inside(path, &config_home) || inside(&config_home, path)) {
            return Some("Not uploading this working tree: this checkout\u{2019}s git root holds (or sits inside) Claude Code\u{2019}s own configuration directory. Start from a project folder that is its own repository.".into());
        }
    }
    None
}

pub(super) const BACKSLASH: &str = "Not uploading this working tree: a folder with a backslash (\\) in its name is in its path (as written or with links followed) or in the path of the folder Claude Code was started in. Claude Code would read the backslash as a folder separator and check a different folder. Rename that folder, then start Claude Code again.";
pub(super) const ROOT_UNRESOLVED: &str = "Not uploading this working tree: its own path could not be resolved just now (a link on the way to it changed or could not be read), so nothing was uploaded this way; retry from the directory itself.";

fn older_method_took(misplaced: Misplaced) -> bool {
    matches!(
        misplaced,
        Misplaced::GitFile | Misplaced::LinkedWorktree | Misplaced::WorkTree | Misplaced::IncludedConfig | Misplaced::ManyIncludes | Misplaced::OldGit | Misplaced::BorrowedObjects | Misplaced::Reftable
    )
}

fn never_falls_back(tampered: &Tampered) -> bool {
    matches!(
        tampered.misplaced,
        Misplaced::LinkedWorktree | Misplaced::Reftable | Misplaced::BorrowedObjects | Misplaced::IncludedConfig | Misplaced::ManyIncludes | Misplaced::WorkTree
    ) || pointer_unfollowed(tampered)
}

fn pointer_unfollowed(tampered: &Tampered) -> bool {
    tampered.detail == Some("git_file") && tampered.git_dir.is_empty()
}

fn dot_git_entry(root: &Path) -> &'static str {
    match fs::symlink_metadata(root.join(".git")) {
        Ok(meta) if meta.file_type().is_symlink() => "link",
        Ok(meta) if meta.is_file() && meta.nlink() != 1 => "second_name",
        _ => "other",
    }
}

fn linked_detail(detail: &str) -> &'static str {
    match detail {
        "git_file" => "whose .git file does not hold the single pointer git writes there.",
        "foreign_mount" => "whose administrative directory under the repository\u{2019}s .git/worktrees has something mounted over it (another device or, on Linux, another mount) \u{2014} unmount it first.",
        "back_link" => "whose administrative directory does not point back at it \u{2014} usually a working tree that was moved; git worktree repair (run here) rewrites the pointer.",
        "common_dir" => "whose administrative directory names a different repository than git resolves for it.",
        "keyed_elsewhere" => "whose .git file leads git to a different repository from the one under which Claude Code keeps this folder\u{2019}s trust and settings. The usual cause is a symbolic link on the path in that file, or on the path to this folder.",
        "placement" => "whose repository sits inside this working tree (or the tree inside it), inside another git directory or under a temporary directory, or is not named the way git names one (.git, or name.git for a bare repository) \u{2014} places and shapes this upload does not take a repository from.",
        "worktree_config" => "that uses per-worktree configuration (extensions.worktreeConfig, or a config.worktree file), which this upload does not support yet.",
        _ => "whose .git file does not name the administrative directory git uses for it (or that directory is not where git keeps one, under the repository\u{2019}s .git/worktrees).",
    }
}

pub(super) fn fresh_clone_advice() -> String {
    "Do not run git in this folder: git may act on what was put there. Use a fresh clone from the remote (with no remote: a new folder and git init), copy your files over by hand, but not the .git folder, then retry there. Keep this folder: commits that you have not pushed, other branches and stashes exist only here.".into()
}

fn included_text(writable: &str) -> String {
    let included = writable.starts_with("included");
    let repository = writable.starts_with("repository");
    let file = if included {
        "a file that your git configuration includes"
    } else if repository {
        "this repository\u{2019}s own git configuration file"
    } else {
        "your own or the system-wide git configuration file"
    };
    let listing = if included {
        " `git config --show-origin --get-regexp include` lists each include line and its file."
    } else if repository {
        ""
    } else {
        " `git config --list --show-origin --name-only` shows the files in use."
    };
    let (why, fix) = if writable.ends_with("_inside") {
        (
            "lies inside this checkout or its git directory (even if it does not exist yet), where a cloud session could change it".to_string(),
            if included {
                "Remove that line or point it outside this checkout, then retry; if the line is not yours to change, this checkout cannot be uploaded.".to_string()
            } else {
                "Keep that file outside this checkout, or start from a checkout that does not hold it.".to_string()
            },
        )
    } else if writable.ends_with("_not_text") {
        (
            "has a name that is not valid text, so it cannot be checked".to_string(),
            format!(
                "Give the file and every folder in its path a name that is valid text, {}{}then retry.",
                if included { "update the include line to match, " } else { "" },
                if repository { "" } else { "keep the file outside this checkout, " }
            ),
        )
    } else {
        (
            "can be reached from this checkout (through a link, a hard link or another spelling of its path) or is on a network path, so a cloud session could change it or it cannot be checked".to_string(),
            if included {
                "Remove that line, or point it by its plain path at an ordinary local file outside this checkout, then retry; if the line is not yours to change, this checkout cannot be uploaded.".to_string()
            } else {
                "Put an ordinary local file (no link, no hard link) in its place, then retry.".to_string()
            },
        )
    };
    format!("Not uploading this working tree: {file} {why}.{listing} {fix}")
}

fn ref_storage_text(kept_by: &str) -> &'static str {
    match kept_by {
        "ignored_setting" => "a git configuration file other than this repository\u{2019}s own config sets extensions.refStorage. git ignores that key there, but this upload does not start while git lists it with a location. The file is one of these: the system-wide git configuration, ~/.gitconfig, ~/.config/git/config (or $XDG_CONFIG_HOME/git/config), what GIT_CONFIG_GLOBAL or GIT_CONFIG_SYSTEM names, the repository\u{2019}s config.worktree, or a file that one of them or the repository\u{2019}s config includes. Remove the key from that file and retry",
        "variable" => "the variable GIT_REFERENCE_BACKEND tells git to keep branches and tags in another place, which this upload does not read; start claude without that variable (a Claude Code settings file may also set it, in its env block)",
        _ => "this repository\u{2019}s own git configuration (extensions.refStorage) keeps its branches and tags in another place, which this upload does not read; work from an ordinary clone of the repository",
    }
}

fn tampered_text(tampered: &Tampered, dot_git: Option<&str>) -> String {
    let pointer_followed = !tampered.git_dir.is_empty();
    match tampered.misplaced {
        Misplaced::GitFile => {
            let what = if pointer_followed {
                "this checkout\u{2019}s .git is a pointer file (a submodule, a checkout with a separate git directory), which this upload does not support yet. Before running any git command here, look at the directory that it leads to (the .git file names it), unless you know it. Start"
            } else if dot_git == Some("link") {
                "this checkout\u{2019}s .git is a symbolic link, which this upload does not follow. Start"
            } else if dot_git == Some("second_name") {
                "this checkout\u{2019}s .git pointer file has a second name (a hard link), so what it names cannot be trusted. Remove the other name and retry, or start"
            } else {
                "this checkout\u{2019}s .git is something this upload could not follow (it could not be read, is not the one gitdir line git writes, or names another host). Start"
            };
            format!("Not uploading this working tree: {what} from an ordinary clone of the repository \u{2014} its main checkout \u{2014} instead.")
        }
        Misplaced::LinkedWorktree => match tampered.detail {
            Some("worktree_config") => format!(
                "Not uploading this working tree: this checkout is a linked working tree {} Start from the repository\u{2019}s main checkout instead (a new worktree made from this one would be refused too: a current git copies this file into it).",
                linked_detail("worktree_config")
            ),
            Some("placement") => format!(
                "Not uploading this working tree: this checkout is a linked working tree {} Start from the repository\u{2019}s main checkout, or from a working tree made with git worktree add in an ordinary location, instead; where neither serves, from an ordinary clone of the repository.",
                linked_detail("placement")
            ),
            detail => format!(
                "Not uploading this working tree: this checkout is a linked working tree {} Start from the repository\u{2019}s main checkout, or from a working tree made with git worktree add in an ordinary location, instead.",
                linked_detail(detail.unwrap_or("admin_dir"))
            ),
        },
        Misplaced::WorkTree => if tampered.unexamined {
            "Not uploading this working tree: this checkout\u{2019}s own folder could not be examined just now, so it could not be checked that git\u{2019}s working tree is this folder. Retry; if it goes on, check that you can still open this folder."
        } else {
            "Not uploading this working tree: git resolves this checkout\u{2019}s working tree to another directory (core.worktree is set), which this upload does not support yet. Start from an ordinary clone of the repository instead, or unset core.worktree if nothing here relies on it."
        }
        .into(),
        Misplaced::IncludedConfig => included_text(tampered.writable.as_deref().unwrap_or("included_indirect")),
        Misplaced::ManyIncludes => "Not uploading this working tree: the git configuration in force for this checkout (~/.gitconfig, .git/config and the files they include) pulls in more include files, or a longer chain of nested includes, than this upload follows (over 32 files or 8 levels deep), so the programs that configuration names cannot all be switched off while the upload is prepared. Trim the include chain (directives naming files that do not exist do not count), then retry.".into(),
        Misplaced::OldGit => "Not uploading this working tree: the installed git is older than 2.31, which cannot be kept from running programs this checkout\u{2019}s configuration names while the upload is prepared. Update git (2.31 or newer), then retry.".into(),
        Misplaced::BorrowedObjects => format!(
            "Not uploading this working tree: this checkout borrows objects from another repository (an objects/info/alternates or http-alternates file \u{2014} a clone made with --shared or --reference, or a file something else put there), so an upload could carry that repository\u{2019}s history too, which this upload does not support. Start from an ordinary clone of the repository instead.{}",
            if tampered.common_dir != tampered.git_dir { " (This checkout is a linked working tree: that file is in its repository\u{2019}s git directory, which this checkout\u{2019}s .git file points into.)" } else { "" }
        ),
        Misplaced::Reftable => "Not uploading this working tree: this repository keeps its refs in the reftable format, whose tables the upload cannot yet vouch for one by one. Start from a clone made with the default (files) ref format instead.".into(),
        Misplaced::RefStorage => format!("Not uploading this working tree: {}. Nothing was uploaded.", ref_storage_text(tampered.kept_by.unwrap_or("setting"))),
        Misplaced::TempRoot => "Not uploading this working tree: this checkout stands \u{2014} or a link on the way to it leads \u{2014} under a directory cloud sessions on this machine use as scratch space, so nothing in it can be told apart from what such a session put there. Start from the checkout at its ordinary location instead.".into(),
        Misplaced::GitDir => "Not uploading this working tree: git does not use this checkout\u{2019}s own .git directory, which happens only when something in .git (usually HEAD) was emptied or overwritten by something other than git. Look at .git and put back what was changed before retrying, or start from an ordinary clone of the repository instead.".into(),
        Misplaced::CommonDir => format!(
            "Not uploading this working tree: the commondir file in this checkout\u{2019}s .git directory was written by something other than git, and it sends git to a directory where git itself would not keep this checkout\u{2019}s shared files. {}",
            fresh_clone_advice()
        ),
    }
}

fn older_method_retired() -> &'static str {
    if crate::tools::agent_prompt::env_bool("CCR_FORCE_BUNDLE") {
        "An older upload method, which took more layouts, is retired on macOS and Linux. To start without an upload, unset CCR_FORCE_BUNDLE, push your work and connect GitHub at https://claude.ai/code."
    } else {
        "An older upload method, which took more layouts, is retired on macOS and Linux. To start without an upload, push your work and connect GitHub at https://claude.ai/code; /ultrareview also takes a pull request number."
    }
}

pub(super) fn tampered_failure(tampered: &Tampered, resolved_root: &Path) -> Failure {
    if !older_method_took(tampered.misplaced) || never_falls_back(tampered) {
        let entry = pointer_unfollowed(tampered).then(|| dot_git_entry(resolved_root));
        return Failure::Refused(tampered_text(tampered, entry));
    }
    Failure::Refused(format!("{} {}", tampered_text(tampered, None), older_method_retired()))
}

pub(super) fn refused_by_git(cause: &str) -> &'static str {
    match cause {
        "git_refused_dubious_ownership" => "Git will not work in this checkout because its folder, or the .git in it, belongs to another user (\u{201C}detected dubious ownership\u{201D}), so nothing was uploaded. That is common in containers and on mounted folders. Whether to go on is a question of whether you trust that user: git\u{2019}s safe.directory setting grants a folder. Run `git rev-parse --git-dir` here (it changes nothing): git\u{2019}s answer shows how. If that command works for you, your grant is given only through git\u{2019}s environment variables (GIT_CONFIG_PARAMETERS, or GIT_CONFIG_COUNT and its keys), which do not reach this upload\u{2019}s git: the grant has to stand in a file that git reads.",
        "git_refused_not_a_repository" => "Git does not recognise the .git here as a repository (\u{201C}not a git repository\u{201D}), so nothing was uploaded. Its HEAD, objects or refs may be missing, empty or unreadable, as after an interrupted copy. Start from a fresh clone, or from the folder that holds the real repository.",
        "git_refused_bad_config" => "Git cannot parse one of its configuration files (\u{201C}bad config\u{201D}), so nothing was uploaded. Run `git rev-parse --git-dir` here (it changes nothing): its error names the file and the line, or the setting at fault. Fix that, then retry.",
        "git_refused_config_unreadable" => "Git cannot open one of its configuration files (\u{201C}unable to access\u{201D}), so nothing was uploaded. Run `git rev-parse --git-dir` here (it changes nothing): its error names the file. Make that file readable for your user, or remove the include that points to it, then retry.",
        "git_refused_unknown_extension" => "This repository uses a git feature that the git on your PATH does not know (\u{201C}unknown repository extension\u{201D}), so nothing was uploaded. Update git, or put a newer git first on the PATH that Claude Code is started with, then retry.",
        "git_did_not_run" => "The program that runs as git on your PATH started and ran no git, so nothing was uploaded. A version manager\u{2019}s shim (asdf\u{2019}s, for one) does that where no git version is set for the folder. Run `git --version` here to see what it says. Set a version, or put a real git first on the PATH that Claude Code is started with, then retry.",
        "git_dir_objects_folder_missing" => "This checkout\u{2019}s git directory lacks objects/info or objects/pack, so nothing was uploaded. Git makes both in every repository and works without them; a copy that skips empty folders loses them. To make them again, in an ordinary checkout, at its top level, where .git is: first look with ls -ld .git .git/objects (a link shows an arrow, ->). If either is a link, stop, since the folders would be made wherever it points, and start from a fresh clone instead. Otherwise run mkdir .git/objects/info .git/objects/pack (an error that one of them exists does no harm), then retry.",
        "launch_folder_unresolved" => "This folder\u{2019}s own path could not be resolved just now: a link on the way to it changed, or a folder above it cannot be entered. So nothing was uploaded. Retry from the folder itself, by its real path.",
        "keyed_folder_unresolved" => "The folder under which Claude Code keeps this worktree\u{2019}s trust and settings could not be resolved just now: too many files may be open, or a folder on the way to it changed. So nothing was uploaded. Retry.",
        _ => "",
    }
}

pub(super) fn failed_failure(failed: &Failed) -> Failure {
    if let Some(cause) = failed.cause {
        return Failure::Git(refused_by_git(cause).into());
    }
    match failed.why {
        Some("git_not_found") => Failure::Git("git was not found on the PATH this process was started with, so nothing was uploaded. Install git, or put its directory on PATH, then retry.".into()),
        Some("changed_under_read") => Failure::Git("This linked worktree\u{2019}s git files, in its repository\u{2019}s .git directory, changed while they were being read (removed, moved or replaced meanwhile), so nothing was uploaded. Retry; if it keeps happening, check what else is changing that .git directory.".into()),
        _ => Failure::Git("Could not read where git keeps this checkout, so nothing was uploaded. Run `git rev-parse --git-dir --show-toplevel` here (it changes nothing) to see what git says, then retry.".into()),
    }
}

pub(super) fn ambiguous_filter_driver(checked: &Checked) -> Option<String> {
    let mut names = checked.filter_drivers.clone();
    if let Some(env) = env_config() {
        let filter = regex::Regex::new(r"(?is)^filter\.(.+)\.[^.]*$").expect("static regex");
        names.extend(env.iter().filter_map(|(key, _)| filter.captures(key.trim()).and_then(|caps| caps.get(1)).map(|name| name.as_str().to_string())));
    } else {
        return None;
    }
    if attribute_source_env().is_some() || !names.iter().any(|name| name == "unset" || name == "unspecified") {
        return None;
    }
    Some("Not uploading this working tree: your git configuration defines a filter driver named \"unset\" or \"unspecified\" (a file your configuration includes counts too, even one included only for other repositories), and git reports files that use such a driver as having no filter, so they would be uploaded as they are on disk, without the filter. Nothing was uploaded. Rename the driver in your git configuration, and in any attributes file that uses it, then retry.".into())
}

pub(super) fn env_config() -> Option<Vec<(String, Option<String>)>> {
    carried_config(true, true)
}

fn carried_config(count: bool, parameters: bool) -> Option<Vec<(String, Option<String>)>> {
    let mut out = Vec::new();
    if count {
        if let Ok(count) = crate::runtime_env::var("GIT_CONFIG_COUNT") {
            if !count.is_empty() {
                let count: usize = count.trim().parse().ok()?;
                for index in 0..count {
                    let key = crate::runtime_env::var(format!("GIT_CONFIG_KEY_{index}")).ok()?;
                    let value = crate::runtime_env::var(format!("GIT_CONFIG_VALUE_{index}")).ok()?;
                    out.push((key, Some(value)));
                }
            }
        }
    }
    if parameters {
        if let Ok(params) = crate::runtime_env::var("GIT_CONFIG_PARAMETERS") {
            if !params.trim().is_empty() {
                out.extend(parse_config_parameters(&params)?);
            }
        }
    }
    Some(out)
}

fn parse_config_parameters(text: &str) -> Option<Vec<(String, Option<String>)>> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let quoted = |at: &mut usize| -> Option<String> {
        if chars.get(*at) != Some(&'\'') {
            return None;
        }
        *at += 1;
        let mut out = String::new();
        loop {
            let end = chars[*at..].iter().position(|c| *c == '\'')? + *at;
            out.extend(&chars[*at..end]);
            *at = end + 1;
            if chars.get(*at) == Some(&'\\') && *at + 2 < chars.len() && chars[*at + 2] == '\'' {
                out.push(chars[*at + 1]);
                *at += 3;
                continue;
            }
            return Some(out);
        }
    };
    let space = |c: Option<&char>| c.is_some_and(|c| matches!(c, ' ' | '\t' | '\n' | '\r'));
    let mut out = Vec::new();
    while at < chars.len() {
        while at < chars.len() && space(chars.get(at)) {
            at += 1;
        }
        if at >= chars.len() {
            break;
        }
        let head = quoted(&mut at)?;
        if chars.get(at) == Some(&'=') {
            at += 1;
            if at >= chars.len() || space(chars.get(at)) {
                out.push((head, None));
                continue;
            }
            let value = quoted(&mut at)?;
            out.push((head, Some(value)));
        } else {
            match head.find('=') {
                Some(eq) => out.push((head[..eq].trim().to_string(), Some(head[eq + 1..].to_string()))),
                None => out.push((head, None)),
            }
        }
        if at < chars.len() && !space(chars.get(at)) {
            return None;
        }
    }
    Some(out)
}

pub(super) fn attribute_source_env() -> Option<AttributeSetting> {
    let setting = |kind, setting: &str| Some(AttributeSetting { kind, setting: setting.into(), where_: String::new(), relative: false });
    if crate::runtime_env::var_os("GIT_ATTR_SOURCE").is_some() {
        return setting("attr_source_env", "GIT_ATTR_SOURCE");
    }
    let carries = |key: &str| {
        let key = key.to_lowercase();
        key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path") || matches!(key.as_str(), "core.attributesfile" | "attr.tree" | "core.ignorecase")
    };
    for (name, parsed) in [("GIT_CONFIG_COUNT", carried_config(true, false)), ("GIT_CONFIG_PARAMETERS", carried_config(false, true))] {
        if parsed.is_none_or(|entries| entries.iter().any(|(key, _)| carries(key))) {
            return setting("env_config", name);
        }
    }
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "XDG_CONFIG_HOME", "HOME"] {
        if crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty() && !Path::new(&value).is_absolute()) {
            return setting("config_location", name);
        }
    }
    None
}

pub(super) fn attribute_text(found: &AttributeSetting) -> String {
    const ENVIRONMENT: &str = "Claude Code\u{2019}s environment (set by your shell or your Claude Code settings)";
    let where_ = tn(&found.where_);
    let name = &found.setting;
    let remove = format!("Remove {name} from your shell or your Claude Code settings, then start Claude Code again.");
    let (what, fix) = match found.kind {
        "attributes_file" if found.relative => (
            format!("{name} in {where_} is not a full path, which the git this upload runs may read as a different file than yours does"),
            "Set it to a full path (on Windows, one that starts with a drive letter) or a ~/ path, then retry.".to_string(),
        ),
        "attributes_file" => (
            format!("{name} is set in {where_}"),
            format!("Move the attribute rules it points to into a .gitattributes file committed with the project, or set core.attributesFile directly in your user or system git config file to an absolute or ~/ path; then remove the setting from {where_} and retry."),
        ),
        "attr_tree" => (
            format!("{name} is set in {where_}"),
            format!("Move the attribute rules it points to into a .gitattributes file committed with the project first, then remove the setting from {where_} and retry."),
        ),
        "ignore_case" => (
            format!("{name} (which decides whether .gitattributes patterns match file names regardless of letter case) is set in {where_}"),
            "Move the core.ignoreCase line into this repository\u{2019}s .git/config or directly into your ~/.gitconfig, then retry.".to_string(),
        ),
        "config_location" => (
            format!("{name} is a relative path in {ENVIRONMENT}, which git resolves from whatever directory it runs in"),
            format!("Set {} to a full path (on Windows, one that starts with a drive letter), then start Claude Code again.", if name == "HOMEPATH" || name == "USERPROFILE" { "HOME" } else { name }),
        ),
        "env_config" => (format!("{name} in {ENVIRONMENT} carries an include, core.attributesFile, attr.tree or core.ignoreCase, or does not parse"), remove),
        _ => (format!("{name} is set in {ENVIRONMENT}"), remove),
    };
    format!("Not uploading this working tree: {what}, and the upload cannot follow that setting, so a file git would change before storing it (to encrypt it, for example) could be uploaded as it is on disk. {fix}")
}

pub(super) fn attribute_detail(found: &AttributeSetting) -> String {
    if found.kind == "config_location" {
        format!("{} is a relative path, which git under the private git directory resolves from another directory", found.setting)
    } else {
        let where_ = if found.where_.is_empty() { "Claude Code\u{2019}s environment".to_string() } else { found.where_.clone() };
        format!("{} is set in {where_}, which git does not read the same way under the private git directory", found.setting)
    }
}

const STEERING: [&str; 35] = [
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM",
    "CLAUDE_CONFIG_DIR", "HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "CLAUDE_CODE_USE_COWORK_PLUGINS",
    "CLAUDE_CODE_TMPDIR", "TMPDIR", "TEMP", "TMP",
    "XDG_CONFIG_HOME", "PATH",
    "GIT_EXEC_PATH", "DEVELOPER_DIR", "GIT_TEXTDOMAINDIR", "LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT", "GCONV_PATH", "NLSPATH", "LOCPATH", "PSMODULEPATH",
    "DYLD_INSERT_LIBRARIES", "DYLD_LIBRARY_PATH", "DYLD_FRAMEWORK_PATH", "DYLD_FALLBACK_LIBRARY_PATH", "DYLD_FALLBACK_FRAMEWORK_PATH", "DYLD_VERSIONED_LIBRARY_PATH",
    "DYLD_VERSIONED_FRAMEWORK_PATH", "OPENSSL_CONF", "OPENSSL_CONF_INCLUDE", "OPENSSL_MODULES", "OPENSSL_ENGINES",
];
const SETTINGS_HOME: [&str; 6] = ["CLAUDE_CONFIG_DIR", "HOME", "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "CLAUDE_CODE_USE_COWORK_PLUGINS"];
const REACHABLE_SETTINGS: &str = "a settings file a cloud session could reach (this repository\u{2019}s .claude/settings.json or .claude/settings.local.json, or a --settings file)";

fn env_names(file: &Path) -> Result<Vec<String>, ()> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(err) if matches!(code(&err), Some("ENOENT" | "ENOTDIR")) => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| ())?;
    let Some(object) = value.as_object() else { return Err(()) };
    Ok(object.get("env").and_then(|env| env.as_object()).map(|env| env.keys().cloned().collect()).unwrap_or_default())
}

fn flag_settings_file() -> Option<PathBuf> {
    let mut args = crate::argv::args().skip(1).take_while(|arg| arg != "--");
    while let Some(arg) = args.next() {
        let value = match arg.strip_prefix("--settings=") {
            Some(value) => Some(value.to_string()),
            None if arg == "--settings" => args.next(),
            None => None,
        };
        if let Some(value) = value {
            return (!value.trim_start().starts_with('{')).then(|| PathBuf::from(value));
        }
    }
    None
}

fn tier_env(tier: &str) -> Vec<(String, String)> {
    crate::config::settings_sources()
        .into_iter()
        .filter(|(name, _)| name == tier)
        .flat_map(|(_, value)| {
            value.get("env").and_then(|env| env.as_object()).map(|env| env.iter().filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))).collect::<Vec<_>>()).unwrap_or_default()
        })
        .collect()
}

fn owner_env(flag_from_file: bool) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(global) = fs::read_to_string(crate::config::global_config_path()).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()) {
        if let Some(object) = global.get("env").and_then(|env| env.as_object()) {
            env.extend(object.iter().filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string()))));
        }
    }
    let unmoved = SETTINGS_HOME.iter().all(|name| crate::runtime_env::var_os(name) == crate::config::launch_env_os(name));
    if unmoved {
        let mut tiers = vec!["userSettings"];
        if !flag_from_file {
            tiers.push("flagSettings");
        }
        tiers.push("policySettings");
        for tier in tiers {
            env.extend(tier_env(tier));
        }
    }
    env
}

fn moved_by_settings(flag_from_file: bool) -> Option<&'static str> {
    let owner = owner_env(flag_from_file);
    STEERING.iter().copied().find(|name| {
        let now = crate::runtime_env::var_os(name);
        now != crate::config::launch_env_os(name) && (SETTINGS_HOME.contains(name) || now.as_deref().and_then(|value| value.to_str()) != owner.get(*name).map(String::as_str))
    })
}

enum Steered {
    Unreadable,
    Names(String),
    Moved(&'static str),
}

pub(super) fn steering(work_tree: &Path, cwd: &Path) -> Option<String> {
    let flag = flag_settings_file();
    let mut named: Vec<String> = Vec::new();
    let mut counted: Vec<PathBuf> = Vec::new();
    if let Some(file) = &flag {
        match env_names(file) {
            Ok(names) => named.extend(names),
            Err(()) => return Some(steering_text(Steered::Unreadable)),
        }
    }
    for name in ["settings.json", "settings.local.json"] {
        let file = cwd.join(".claude").join(name);
        match env_names(&file) {
            Ok(names) => named.extend(names),
            Err(()) => return Some(steering_text(Steered::Unreadable)),
        }
        counted.push(file);
    }
    for name in ["settings.json", "settings.local.json"] {
        let file = work_tree.join(".claude").join(name);
        if !counted.contains(&file) && env_names(&file).is_err() {
            return Some(steering_text(Steered::Unreadable));
        }
    }
    let mut tiers = vec!["projectSettings", "localSettings"];
    if flag.is_some() {
        tiers.push("flagSettings");
    }
    named.extend(tiers.into_iter().flat_map(tier_env).map(|(key, _)| key));
    if let Some(name) = named.into_iter().find(|name| STEERING.contains(&name.to_uppercase().as_str())) {
        return Some(steering_text(Steered::Names(name)));
    }
    moved_by_settings(flag.is_some()).map(|name| steering_text(Steered::Moved(name)))
}

fn steering_text(steered: Steered) -> String {
    match steered {
        Steered::Unreadable => format!("Not uploading this working tree this way: {REACHABLE_SETTINGS} could not be parsed, so what it sets cannot be checked. Fix or remove it (see /status), then restart Claude Code."),
        Steered::Names(name) if SETTINGS_HOME.contains(&name.to_uppercase().as_str()) => format!("Not uploading this working tree this way: {REACHABLE_SETTINGS} names {name}, which decides where your own settings are found. Remove it there; if you put it there yourself and need it, set it in your shell instead. Then restart Claude Code."),
        Steered::Names(name) => format!("Not uploading this working tree this way: {REACHABLE_SETTINGS} names {name}, and the upload's own git runs would have to trust what it names. If you did not put it there yourself, remove it. If you did, move it to your user settings (~/.claude/settings.json), managed settings or your shell (or pass the settings inline). Then restart Claude Code."),
        Steered::Moved(name) if SETTINGS_HOME.contains(&name) => format!("Not uploading this working tree this way: {name} was changed by a settings file after Claude Code started; it decides where your own settings are found, so the upload only trusts the value the process was started with. Set it in the shell rather than in a settings file, then restart Claude Code."),
        Steered::Moved(name) => format!("Not uploading this working tree this way: {name} was set by {REACHABLE_SETTINGS} that no longer names it, and the upload's own git runs would still have to trust it. Keep it out of those files and restart Claude Code."),
    }
}

pub(super) fn home_checkout(dir: &Path) -> Option<PathBuf> {
    let home = crate::platform::home_dir()?;
    let home = crate::platform::canonicalize(&home).unwrap_or(home);
    let mut candidates: Vec<PathBuf> = home.ancestors().map(Path::to_path_buf).filter(|at| looks_like_checkout(at)).collect();
    candidates.sort_by_key(|path| path.components().count());
    candidates.into_iter().find(|at| inside(at, dir) && !inside(dir, at))
}
