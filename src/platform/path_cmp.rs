use super::{platform, Platform};

pub(crate) fn folds_case() -> bool {
    matches!(platform(), Platform::Macos | Platform::Windows)
}

pub(crate) fn fold(text: &str) -> String {
    if folds_case() { text.to_lowercase() } else { text.to_string() }
}

pub(crate) fn strip_verbatim(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("\\\\?\\") {
        if rest.len() >= 3 && rest.as_bytes()[1] == b':' {
            return rest;
        }
    }
    path
}

pub(crate) fn comparable(path: &str) -> String {
    if platform() != Platform::Windows {
        return fold(path);
    }
    let path = if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else {
        strip_verbatim(path).to_string()
    };
    fold(&path.replace('/', "\\"))
}

pub(crate) fn comparable_slashed(path: &str) -> String {
    let path = comparable(path);
    if platform() == Platform::Windows { path.replace('\\', "/") } else { path }
}

pub(crate) fn strip_root<'a>(path: &'a std::path::Path, root: &std::path::Path) -> Option<std::borrow::Cow<'a, std::path::Path>> {
    use std::borrow::Cow;
    if platform() != Platform::Windows {
        return path.strip_prefix(root).ok().map(Cow::Borrowed);
    }
    let (path_text, root_text) = (path.to_string_lossy(), root.to_string_lossy());
    let (path_cmp, root_full) = (comparable(&path_text), comparable(&root_text));
    let root_cmp = root_full.trim_end_matches(separator);
    let rest = path_cmp.strip_prefix(root_cmp)?;
    if !(rest.is_empty() || rest.starts_with(separator)) {
        return None;
    }
    // The remainder keeps the original path's spelling: skip as many
    // components as the root has (a drive root `C:\` is two, its prefix
    // and its root, which the trimmed `c:` would undercount).
    let skip = std::path::Path::new(&root_full).components().count();
    let remainder: std::path::PathBuf = std::path::Path::new(strip_verbatim(&path_text)).components().skip(skip).collect();
    Some(Cow::Owned(remainder))
}

fn separator(ch: char) -> bool {
    ch == '/' || (platform() == Platform::Windows && ch == '\\')
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    let (a, b) = (comparable(a), comparable(b));
    a.trim_end_matches(separator) == b.trim_end_matches(separator)
}

pub(crate) fn is_within(path: &str, dir: &str) -> bool {
    let (path, dir) = (comparable(path), comparable(dir));
    let dir = dir.trim_end_matches(separator);
    if dir.is_empty() {
        return path.starts_with(separator);
    }
    match path.strip_prefix(dir) {
        Some(rest) => rest.is_empty() || rest.starts_with(separator),
        None => false,
    }
}

pub(crate) fn is_reserved_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end_matches(' ').to_lowercase();
    match stem.as_str() {
        "con" | "prn" | "aux" | "nul" => true,
        _ => {
            let mut chars = stem.chars();
            let head: String = chars.by_ref().take(3).collect();
            let tail: Vec<char> = chars.collect();
            (head == "com" || head == "lpt") && tail.len() == 1 && (tail[0].is_ascii_digit() || matches!(tail[0], '\u{b9}' | '\u{b2}' | '\u{b3}'))
        }
    }
}

pub(crate) fn is_device_name(segment: &str) -> bool {
    let end = [segment.find('.'), segment.find(':')].into_iter().flatten().min().unwrap_or(segment.len());
    let stem = &segment[..end];
    if is_reserved_name(stem) {
        return true;
    }
    let lower = stem.to_lowercase();
    let trimmed = lower.trim_end_matches(' ');
    trimmed == "conin$" || trimmed == "conout$"
}

pub(crate) fn windows_hazard(path: &str) -> bool {
    static DOTS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(^|[\\/])\.{1,2}[. ]*([\\/]|$)").expect("valid pattern"));
    static TRAILING: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[. :]([\\/]|$)").expect("valid pattern"));
    DOTS.is_match(path)
        || TRAILING.is_match(path)
        || path.split(['\\', '/']).any(|part| is_reserved_name(part) || part.find(':').is_some_and(|at| is_reserved_name(&part[..at])))
}

pub(crate) fn network_path(path: &str) -> bool {
    static OBJECT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^[\\/](GLOBAL\?\?|GLOBALROOT|DosDevices|Device)[\\/]").expect("valid pattern"));
    static DRIVE_PREFIX: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[\\/][\\/][?.][\\/]|[\\/]\?\?[\\/])[A-Za-z]:[\\/]").expect("valid pattern"));
    let path = match DRIVE_PREFIX.find(path) {
        Some(found) => &path[found.end() - 3..],
        None => path,
    };
    let bytes = path.as_bytes();
    let separator = |byte: u8| byte == b'\\' || byte == b'/';
    (bytes.len() >= 2 && separator(bytes[0]) && separator(bytes[1])) || OBJECT.is_match(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_are_judged_on_their_stem() {
        assert!(is_reserved_name("CON"));
        assert!(is_reserved_name("nul.txt"));
        assert!(is_reserved_name("com1 .log"));
        assert!(is_reserved_name("LPT\u{b9}"));
        assert!(!is_reserved_name("console"));
        assert!(!is_reserved_name("com10"));
        assert!(is_device_name("CONIN$"));
        assert!(is_device_name("aux:stream"));
    }

    #[test]
    fn windows_hazards_cover_dots_spaces_and_devices() {
        assert!(windows_hazard("\\work\\..\\x"));
        assert!(windows_hazard("\\work\\name.\\x"));
        assert!(windows_hazard("\\work\\nul"));
        assert!(windows_hazard("\\work\\aux:stream"));
        assert!(!windows_hazard("\\work\\notes.txt"));
    }

    #[test]
    fn containment_respects_separators() {
        assert!(is_within("/a/b/c", "/a/b"));
        assert!(is_within("/a/b", "/a/b/"));
        assert!(!is_within("/a/bc", "/a/b"));
        assert!(is_within("/anything", "/"));
        assert_eq!(strip_verbatim("\\\\?\\C:\\x"), "C:\\x");
    }
}
