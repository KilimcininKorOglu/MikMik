pub(crate) fn path_to_file_url(path: &str) -> String {
    let resolved = crate::node_path::resolve(path);
    // win32 `pathToFileURL`: `\` becomes `/`, a drive path gets a leading
    // `/` (`file:///C:/x`), and a UNC path's server is the URL's host.
    #[cfg(windows)]
    let resolved = {
        let slashed = resolved.replace('\\', "/");
        match slashed.strip_prefix("//") {
            Some(unc) => unc.to_string(),
            None => format!("/{slashed}"),
        }
    };
    let mut out = String::with_capacity(resolved.len() + 7);
    out.push_str("file://");
    for &byte in resolved.as_bytes() {
        let keep = byte.is_ascii_graphic()
            && !matches!(byte, b'"' | b'#' | b'%' | b'<' | b'>' | b'?' | b'`' | b'{' | b'}' | b'\\');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn decode_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub(crate) fn file_url_to_path(uri: &str) -> Result<String, String> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| "The URL must be of scheme file".to_string())?;
    let (host, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    if !host.is_empty() && host != "localhost" {
        return Err(format!("File URL host must be \"localhost\" or empty on {}", std::env::consts::OS));
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if path.to_ascii_lowercase().contains("%2f") {
        return Err("File URL path must not include encoded / characters".to_string());
    }
    decode_component(path).ok_or_else(|| format!("URI malformed: {uri}"))
}

pub(crate) fn loose_path(uri: &str) -> String {
    let mut path = uri.strip_prefix("file://").unwrap_or(uri).to_string();
    if drive_prefixed(&path) {
        path.remove(0);
    }
    decode_component(&path).unwrap_or(path)
}

pub(crate) fn drive_prefixed(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
}

pub(crate) fn extname(path: &str) -> String {
    let base = crate::node_path::basename(path);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(dot) => base[dot..].to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn file_urls_encode_like_node() {
        assert_eq!(path_to_file_url("/tmp/a b/c#d?.ts"), "file:///tmp/a%20b/c%23d%3F.ts");
        assert_eq!(path_to_file_url("/tmp/é.rs"), "file:///tmp/%C3%A9.rs");
        assert_eq!(path_to_file_url("/tmp/x/../y.ts"), "file:///tmp/y.ts");
        assert_eq!(file_url_to_path("file:///tmp/a%20b/c%23d.ts").unwrap(), "/tmp/a b/c#d.ts");
        assert!(file_url_to_path("file:///tmp/a%2Fb").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn file_urls_encode_like_node_on_windows() {
        assert_eq!(path_to_file_url("C:\\tmp\\a b\\c#d?.ts"), "file:///C:/tmp/a%20b/c%23d%3F.ts");
        assert_eq!(path_to_file_url("C:\\tmp\\x\\..\\y.ts"), "file:///C:/tmp/y.ts");
        assert_eq!(path_to_file_url("\\\\server\\share\\a.ts"), "file://server/share/a.ts");
    }

    #[test]
    fn extname_follows_node() {
        assert_eq!(extname("/x/a.ts"), ".ts");
        assert_eq!(extname("/x/.bashrc"), "");
        assert_eq!(extname("/x/a."), ".");
        assert_eq!(extname("/x/Makefile"), "");
        assert_eq!(extname("/x/a.test.TS"), ".TS");
    }
}
