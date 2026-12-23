/// The name that Node gives an I/O error, such as `ENOENT`.
pub fn errno_code(error: &std::io::Error) -> Option<String> {
    let raw = crate::platform::errno(&error)?;
    let name = match raw {
        libc::ENOENT => "ENOENT",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EEXIST => "EEXIST",
        libc::ELOOP => "ELOOP",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::EIO => "EIO",
        libc::EBUSY => "EBUSY",
        libc::EMFILE => "EMFILE",
        libc::ENFILE => "ENFILE",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EXDEV => "EXDEV",
        libc::EROFS => "EROFS",
        libc::EAGAIN => "EAGAIN",
        libc::EINVAL => "EINVAL",
        libc::ENXIO => "ENXIO",
        libc::ENODEV => "ENODEV",
        libc::ETIMEDOUT => "ETIMEDOUT",
        #[cfg(unix)]
        libc::ESTALE => "ESTALE",
        _ => return None,
    };
    Some(name.to_string())
}

#[cfg(not(windows))]
pub fn normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            part => parts.push(part),
        }
    }
    let mut joined = parts.join("/");
    if joined.is_empty() && !absolute {
        joined = ".".into();
    }
    if trailing && !joined.is_empty() {
        joined.push('/');
    }
    if absolute { format!("/{joined}") } else { joined }
}

pub fn resolve(path: &str) -> String {
    let cwd = std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
    resolve_from(&cwd, path)
}

#[cfg(not(windows))]
pub fn resolve_from(base: &str, path: &str) -> String {
    let joined = if path.starts_with('/') { path.to_string() } else { format!("{base}/{path}") };
    let normalized = normalize(&joined);
    if normalized.len() > 1 { normalized.trim_end_matches('/').to_string() } else { normalized }
}

#[cfg(not(windows))]
pub fn join(base: &str, name: &str) -> String {
    normalize(&format!("{base}/{name}"))
}

#[cfg(not(windows))]
pub fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/".into(),
        Some(index) => trimmed[..index].to_string(),
        None if path.starts_with('/') => "/".into(),
        None => ".".into(),
    }
}

#[cfg(not(windows))]
pub fn basename(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string()
}

#[cfg(windows)]
pub use win32::{basename, dirname, join, normalize, resolve_from};

#[cfg(windows)]
mod win32 {
    fn is_separator(byte: u8) -> bool {
        byte == b'/' || byte == b'\\'
    }

    fn root(path: &str) -> (&str, bool, usize) {
        let bytes = path.as_bytes();
        if bytes.is_empty() {
            return ("", false, 0);
        }
        if is_separator(bytes[0]) {
            if bytes.len() > 1 && is_separator(bytes[1]) {
                // `\\server\share`: both parts must be there for a UNC root.
                let mut index = 2;
                let server = index;
                while index < bytes.len() && !is_separator(bytes[index]) {
                    index += 1;
                }
                if index < bytes.len() && index != server {
                    while index < bytes.len() && is_separator(bytes[index]) {
                        index += 1;
                    }
                    let share = index;
                    while index < bytes.len() && !is_separator(bytes[index]) {
                        index += 1;
                    }
                    if index == bytes.len() {
                        return (path, true, index);
                    }
                    if index != share {
                        return (&path[..index], true, index + 1);
                    }
                }
            }
            return ("", true, 1);
        }
        if bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            if bytes.len() > 2 && is_separator(bytes[2]) {
                return (&path[..2], true, 3);
            }
            return (&path[..2], false, 2);
        }
        ("", false, 0)
    }

    fn fold(tail: &str, above_root: bool) -> String {
        let mut parts: Vec<&str> = Vec::new();
        for part in tail.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.last().is_some_and(|last| *last != "..") {
                        parts.pop();
                    } else if above_root {
                        parts.push("..");
                    }
                }
                part => parts.push(part),
            }
        }
        parts.join("\\")
    }

    pub(crate) fn normalize(path: &str) -> String {
        if path.is_empty() {
            return ".".into();
        }
        let (device, absolute, end) = root(path);
        let mut tail = if end < path.len() { fold(&path[end..], !absolute) } else { String::new() };
        if tail.is_empty() && !absolute {
            tail = ".".into();
        }
        if !tail.is_empty() && path.as_bytes().last().is_some_and(|byte| is_separator(*byte)) {
            tail.push('\\');
        }
        let device = device.replace('/', "\\");
        match (device.is_empty(), absolute) {
            (true, true) => format!("\\{tail}"),
            (true, false) => tail,
            (false, true) => format!("{device}\\{tail}"),
            (false, false) => format!("{device}{tail}"),
        }
    }

    pub(crate) fn resolve_from(base: &str, path: &str) -> String {
        let mut device = String::new();
        let mut absolute = false;
        let mut tail = String::new();
        for part in [path, base] {
            if part.is_empty() {
                continue;
            }
            let (part_device, part_absolute, end) = root(part);
            if !part_device.is_empty() {
                if device.is_empty() {
                    device = part_device.replace('/', "\\");
                } else if !device.eq_ignore_ascii_case(&part_device.replace('/', "\\")) {
                    continue;
                }
            }
            if !absolute {
                tail = if tail.is_empty() { part[end..].to_string() } else { format!("{}\\{tail}", &part[end..]) };
                absolute = part_absolute;
            }
            if absolute && !device.is_empty() {
                break;
            }
        }
        let tail = fold(&tail, !absolute);
        let resolved = format!("{device}{}{tail}", if absolute { "\\" } else { "" });
        if resolved.is_empty() { ".".into() } else { resolved }
    }

    pub(crate) fn join(base: &str, name: &str) -> String {
        match (base.is_empty(), name.is_empty()) {
            (true, true) => ".".into(),
            (true, false) => normalize(name),
            (false, true) => normalize(base),
            (false, false) => normalize(&format!("{base}\\{name}")),
        }
    }

    pub(crate) fn dirname(path: &str) -> String {
        let (_, _, end) = root(path);
        let bytes = path.as_bytes();
        let mut last = None;
        let mut matched = true;
        for index in (end..bytes.len()).rev() {
            if is_separator(bytes[index]) {
                if !matched {
                    last = Some(index);
                    break;
                }
            } else {
                matched = false;
            }
        }
        match last {
            Some(index) => path[..index].to_string(),
            None if end == 0 => ".".into(),
            None => path[..end].to_string(),
        }
    }

    pub(crate) fn basename(path: &str) -> String {
        let bytes = path.as_bytes();
        let start = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' { 2 } else { 0 };
        path[start..].trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().to_string()
    }
}

pub fn node_error(error: &std::io::Error, syscall: &str, path: &str) -> String {
    let code = error_code(error);
    let description = match code.as_str() {
        "EACCES" => "permission denied".to_string(),
        "EPERM" => "operation not permitted".to_string(),
        "ENOENT" => "no such file or directory".to_string(),
        "ENOTDIR" => "not a directory".to_string(),
        "EISDIR" => "illegal operation on a directory".to_string(),
        "ENOTEMPTY" => "directory not empty".to_string(),
        "EBUSY" => "resource busy or locked".to_string(),
        "EROFS" => "read-only file system".to_string(),
        "ELOOP" => "too many symbolic links encountered".to_string(),
        "EIO" => "i/o error".to_string(),
        "EEXIST" => "file already exists".to_string(),
        "ENOSPC" => "no space left on device".to_string(),
        _ => error.to_string().split(" (os error").next().unwrap_or_default().to_lowercase(),
    };
    format!("{code}: {description}, {syscall} '{path}'")
}

pub fn error_code(error: &std::io::Error) -> String {
    errno_name(error).to_string()
}

fn errno_name(error: &std::io::Error) -> &'static str {
    match crate::platform::errno(&error) {
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::EISDIR) => "EISDIR",
        Some(libc::ENOTEMPTY) => "ENOTEMPTY",
        Some(libc::EBUSY) => "EBUSY",
        Some(libc::EROFS) => "EROFS",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::EIO) => "EIO",
        Some(libc::EEXIST) => "EEXIST",
        Some(libc::ENOSPC) => "ENOSPC",
        _ => "OTHER",
    }
}

pub fn spawn_error(error: &std::io::Error, command: &str, path_env: Option<&str>, spawned: &str) -> (&'static str, String) {
    let bare = !command.contains('/') && !(cfg!(windows) && command.contains('\\'));
    let on_path = || match path_env {
        Some(path) => crate::platform::which_on(command, path).is_some(),
        None => crate::platform::which(command).is_some(),
    };
    if bare && !on_path() {
        return ("ENOENT", format!("Executable not found in $PATH: \"{command}\""));
    }
    (errno_name(error), node_error(error, "posix_spawn", spawned))
}
