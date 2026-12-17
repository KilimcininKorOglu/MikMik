use std::borrow::Cow;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotText {
    Utf16LeOddLength,
    Utf16Be,
    Utf32Le,
    Nul,
    NotUtf8,
}

impl NotText {
    /// Read's `notText`: why Edit and Write would refuse the file.
    pub fn code(self) -> &'static str {
        match self {
            NotText::Utf16Be => "utf16be",
            NotText::Utf32Le => "utf32le",
            NotText::NotUtf8 => "not_utf8",
            NotText::Nul => "nul",
            NotText::Utf16LeOddLength => "utf16le_odd_length",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

#[derive(Debug)]
pub struct FileText {
    pub content: String,
    pub encoding: Encoding,
    pub line_ending: LineEnding,
    pub not_text: Option<NotText>,
}

// Everything but UTF-8 validity, which decoding checks as it decodes.
fn sniff(bytes: &[u8]) -> (Encoding, Option<NotText>) {
    let head = &bytes[..bytes.len().min(4096)];
    let encoding = if head.len() >= 2 && head[0] == 0xFF && head[1] == 0xFE { Encoding::Utf16Le } else { Encoding::Utf8 };
    if encoding == Encoding::Utf16Le {
        if head.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
            return (encoding, Some(NotText::Utf32Le));
        }
        return (encoding, (bytes.len() % 2 != 0).then_some(NotText::Utf16LeOddLength));
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        return (encoding, Some(NotText::Utf16Be));
    }
    if memchr::memchr(0, &bytes[..bytes.len().min(8000)]).is_some() {
        return (encoding, Some(NotText::Nul));
    }
    (encoding, None)
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// A file's text and why Edit and Write would refuse it. UTF-8 is validated
/// once and borrowed when valid; undecodable bytes show as U+FFFD.
pub fn decode_view(bytes: &[u8]) -> (Cow<'_, str>, Encoding, Option<NotText>) {
    let (encoding, not_text) = sniff(bytes);
    if encoding == Encoding::Utf16Le {
        return (Cow::Owned(decode_utf16le(bytes)), encoding, not_text);
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => (Cow::Borrowed(text), encoding, not_text),
        Err(_) => (String::from_utf8_lossy(bytes), encoding, not_text.or(Some(NotText::NotUtf8))),
    }
}

/// `decode_view` for bytes the caller gives up: valid UTF-8 becomes the
/// text without a copy.
fn decode_owned(bytes: Vec<u8>) -> (String, Encoding, Option<NotText>) {
    let (encoding, not_text) = sniff(&bytes);
    if encoding == Encoding::Utf16Le {
        return (decode_utf16le(&bytes), encoding, not_text);
    }
    match String::from_utf8(bytes) {
        Ok(text) => (text, encoding, not_text),
        Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), encoding, not_text.or(Some(NotText::NotUtf8))),
    }
}

/// `text.replace("\r\n", "\n")`, copied only when the text has a CRLF.
pub fn lf_text(text: &str) -> Cow<'_, str> {
    let mut pairs = memchr::memmem::find_iter(text.as_bytes(), b"\r\n").peekable();
    if pairs.peek().is_none() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for at in pairs {
        out.push_str(&text[start..at]);
        start = at + 1;
    }
    out.push_str(&text[start..]);
    Cow::Owned(out)
}

/// UTF-16 code units in `text` (`encode_utf16().count()`), counted from the
/// UTF-8 bytes: one per character plus one more per 4-byte character.
pub fn utf16_units(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let bytes = text.as_bytes();
    let mut chunks = bytes.chunks_exact(8);
    let mut units = 0usize;
    for chunk in chunks.by_ref() {
        let word = u64::from_le_bytes(chunk.try_into().unwrap());
        // Bit 7 of each byte: set unless the byte continues a character (10xxxxxx).
        let leads = (!word | (word << 1)) & HIGH;
        // Bit 7 of each byte: set when it leads a 4-byte character (11110xxx).
        let wide = word & (word << 1) & (word << 2) & (word << 3) & HIGH;
        units += (leads.count_ones() + wide.count_ones()) as usize;
    }
    for &byte in chunks.remainder() {
        units += usize::from((byte as i8) >= -0x40) + usize::from(byte >= 0xF0);
    }
    units
}

pub fn encode(text: &str, encoding: Encoding) -> Cow<'_, [u8]> {
    match encoding {
        Encoding::Utf8 => Cow::Borrowed(text.as_bytes()),
        Encoding::Utf16Le => Cow::Owned(text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
    }
}

fn line_ending_of(text: &str) -> LineEnding {
    let (mut crlf, mut lf) = (0usize, 0usize);
    let mut previous = '\0';
    for ch in text.encode_utf16().take(4096).filter_map(|unit| char::from_u32(unit as u32)) {
        if ch == '\n' {
            if previous == '\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
        previous = ch;
    }
    if crlf > lf { LineEnding::Crlf } else { LineEnding::Lf }
}

pub fn parse(bytes: Vec<u8>) -> FileText {
    parse_for_edit(bytes).0
}

pub(super) fn parse_for_edit(bytes: Vec<u8>) -> (FileText, Option<String>) {
    let (text, encoding, not_text) = decode_owned(bytes);
    let line_ending = line_ending_of(&text);
    if memchr::memmem::find(text.as_bytes(), b"\r\n").is_none() {
        return (FileText { content: text, encoding, line_ending, not_text }, None);
    }
    // Drop the CR of every CRLF; any LF without one makes the file mixed.
    let bytes = text.as_bytes();
    let mut content = String::with_capacity(text.len());
    let mut bare_lf = false;
    let mut start = 0;
    for at in memchr::memchr_iter(b'\n', bytes) {
        if at > 0 && bytes[at - 1] == b'\r' {
            content.push_str(&text[start..at - 1]);
            start = at;
        } else {
            bare_lf = true;
        }
    }
    content.push_str(&text[start..]);
    let mixed = line_ending == LineEnding::Lf || bare_lf;
    (FileText { content, encoding, line_ending, not_text }, mixed.then_some(text))
}

fn edit_crlf(unchanged: bool, dominant_crlf: bool, local_crlf: bool) -> bool {
    local_crlf && (unchanged || dominant_crlf)
}

pub(super) fn mixed_edit_text(file: &FileText, raw: &str, updated: &str) -> Result<String, &'static str> {
    use crate::jsdiff::{self, Op};

    let changes = jsdiff::diff_lines(&file.content, updated, jsdiff::Limits::default(), jsdiff::TOOL_RESULT_SEARCH)
        .ok_or("Could not preserve the file's mixed line endings. No changes were written.")?;
    let dominant = file.line_ending == LineEnding::Crlf;
    let mut old = raw.split_inclusive('\n').peekable();
    let mut new = updated.split_inclusive('\n');
    let mut local = old.peek().is_some_and(|line| line.ends_with("\r\n"));
    let mut out = String::with_capacity(updated.len() + (raw.len() - file.content.len()));
    for (op, count) in changes {
        if op == Op::Removed {
            // Replacements inherit CRLF only from an entirely CRLF run. Pure
            // insertions use the preceding row, or the first row at offset zero.
            let mut removed = None;
            for line in old.by_ref().take(count) {
                if line.ends_with('\n') {
                    removed = Some(removed.unwrap_or(true) && line.ends_with("\r\n"));
                }
            }
            local = removed.unwrap_or(local);
            continue;
        }
        for line in new.by_ref().take(count) {
            if op == Op::Equal {
                local = old.next().is_some_and(|s| s.ends_with("\r\n"));
            }
            if edit_crlf(op == Op::Equal, dominant, local) && line.ends_with('\n') && !line.ends_with("\r\n") {
                out.push_str(&line[..line.len() - 1]);
                out.push_str("\r\n");
            } else {
                out.push_str(line);
            }
        }
    }
    Ok(out)
}

pub fn with_line_endings(text: &str, line_ending: LineEnding) -> Cow<'_, str> {
    match line_ending {
        LineEnding::Lf => Cow::Borrowed(text),
        LineEnding::Crlf => {
            // Every LF without a CR before it gains one.
            let bytes = text.as_bytes();
            let mut out = String::with_capacity(text.len() + text.len() / 16);
            let mut start = 0;
            for at in memchr::memchr_iter(b'\n', bytes) {
                if at == 0 || bytes[at - 1] != b'\r' {
                    out.push_str(&text[start..at]);
                    out.push('\r');
                    start = at;
                }
            }
            out.push_str(&text[start..]);
            Cow::Owned(out)
        }
    }
}

pub fn keep_bom<'a>(existing: Option<&str>, text: Cow<'a, str>) -> Cow<'a, str> {
    if !text.is_empty() && existing.is_some_and(|old| old.starts_with('\u{FEFF}')) && !text.starts_with('\u{FEFF}') {
        Cow::Owned(format!("\u{FEFF}{text}"))
    } else {
        text
    }
}

pub fn refusal(kind: NotText) -> String {
    match kind {
        NotText::Utf16LeOddLength => format!(
            "File {}. Saving it would drop its last byte, so nothing was written. Fix its length with a shell command, or ask the user, then Read it again.",
            reason(kind)
        ),
        _ => format!(
            "File {}. These tools write UTF-8 (or UTF-16LE behind its byte-order mark) and never convert a file's encoding on their own, so nothing was written. If the file is text, make the change with a shell command that reads and writes it in its own encoding (iconv, or PowerShell Get-Content/Set-Content -Encoding), or ask the user whether to convert it to UTF-8 first. To replace the whole file with new UTF-8 text anyway, delete it first, then Write it.",
            reason(kind)
        ),
    }
}

pub fn read_note(kind: NotText) -> String {
    match kind {
        NotText::Utf16LeOddLength => format!(
            "\n\n[This file {}. Its last byte is not shown above. Edit will refuse it until its length is fixed; Write can replace it.]",
            reason(kind)
        ),
        _ => {
            let undecodable = if kind == NotText::NotUtf8 { " Its undecodable bytes show above as U+FFFD." } else { "" };
            format!(
                "\n\n[This file {}.{undecodable} Edit and Write will refuse it: change it with a shell command that keeps its encoding, or ask the user whether to convert it to UTF-8.]",
                reason(kind)
            )
        }
    }
}

fn reason(kind: NotText) -> &'static str {
    match kind {
        NotText::NotUtf8 => "is not valid UTF-8: it uses a legacy encoding such as Windows-1252, Shift-JIS or GBK, or it is binary",
        NotText::Nul => "has NUL bytes in its first 8 KB: binary data, UTF-32, UTF-16 without a byte-order mark, or text with embedded NULs",
        NotText::Utf16Be => "is UTF-16 big-endian (it starts FE FF), which these tools cannot write",
        NotText::Utf32Le => "is UTF-32 little-endian (it starts FF FE 00 00), which these tools cannot write",
        NotText::Utf16LeOddLength => "starts with the UTF-16LE byte-order mark (FF FE) but has an odd number of bytes",
    }
}

pub fn perforce_mode() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_PERFORCE_MODE").is_ok_and(|value| {
        matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    })
}

pub const PERFORCE_READ_ONLY: &str = "File is read-only \u{2014} it has not been opened for edit in Perforce. Run `p4 edit <file>` to check it out, then retry. Do not chmod the file writable; that bypasses Perforce tracking.";

#[cfg(unix)]
pub fn perforce_read_only(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    perforce_mode() && meta.permissions().mode() & 0o200 == 0
}

#[cfg(not(unix))]
pub fn perforce_read_only(meta: &std::fs::Metadata) -> bool {
    perforce_mode() && meta.permissions().readonly()
}

fn fsync(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `fsync` on a descriptor `file` owns for this call.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(unix))]
    file.sync_all()
}

fn temp_path(target: &Path) -> PathBuf {
    let hex: String = uuid::Uuid::new_v4().simple().to_string().chars().take(12).collect();
    let mut name = target.as_os_str().to_os_string();
    name.push(format!(".tmp.{}.{hex}", std::process::id()));
    PathBuf::from(name)
}

#[cfg(unix)]
fn original_mode(target: &Path) -> Result<Option<u32>, String> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::symlink_metadata(target) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "Refusing to write through symlink: {}. Resolve the symlink and pass the real target path explicitly.",
            target.display()
        )),
        Ok(meta) => Ok(Some(meta.permissions().mode())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not write {}: {error}", target.display())),
    }
}

#[cfg(not(unix))]
fn original_mode(_target: &Path) -> Result<Option<u32>, String> {
    Ok(None)
}

pub struct WriteFailure {
    pub message: String,
    pub thrown: Option<super::Thrown>,
}

impl From<String> for WriteFailure {
    fn from(message: String) -> Self {
        WriteFailure { message, thrown: None }
    }
}

impl From<&str> for WriteFailure {
    fn from(message: &str) -> Self {
        WriteFailure { message: message.to_string(), thrown: None }
    }
}

impl From<WriteFailure> for String {
    fn from(failure: WriteFailure) -> Self {
        failure.message
    }
}

impl WriteFailure {
    pub fn io(message: String, error: &std::io::Error) -> Self {
        let thrown = errno_name(error).map(|errno| super::Thrown::fs(errno, &message));
        WriteFailure { message, thrown }
    }

    pub fn into_output(self, wrap: fn(String) -> super::ToolOutput) -> super::ToolOutput {
        let mut output = wrap(self.message);
        output.thrown = self.thrown;
        output
    }
}

pub fn errno_name(error: &std::io::Error) -> Option<&'static str> {
    Some(match crate::platform::errno(error)? {
        libc::ENOENT => "ENOENT",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::ELOOP => "ELOOP",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::EROFS => "EROFS",
        libc::ENOSPC => "ENOSPC",
        libc::ENFILE => "ENFILE",
        libc::EMFILE => "EMFILE",
        libc::EIO => "EIO",
        libc::EDEADLK => "EDEADLK",
        libc::EINTR => "EINTR",
        libc::ENXIO => "ENXIO",
        libc::ENODEV => "ENODEV",
        libc::ECANCELED => "ECANCELED",
        libc::ENOMEM => "ENOMEM",
        libc::EEXIST => "EEXIST",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EBUSY => "EBUSY",
        libc::EXDEV => "EXDEV",
        libc::EAGAIN => "EAGAIN",
        libc::EINVAL => "EINVAL",
        libc::EFBIG => "EFBIG",
        libc::EBADF => "EBADF",
        libc::ETXTBSY => "ETXTBSY",
        #[cfg(unix)]
        libc::ESTALE => "ESTALE",
        #[cfg(unix)]
        libc::EDQUOT => "EDQUOT",
        #[cfg(target_os = "macos")]
        libc::ENEEDAUTH => "ENEEDAUTH",
        _ => "UNKNOWN",
    })
}

pub fn write_bytes(target: &Path, bytes: &[u8]) -> Result<(), WriteFailure> {
    let existing_mode = original_mode(target)?;
    let temp = temp_path(target);
    let mut in_place = false;
    let staged = (|| -> Result<(), std::io::Error> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use crate::platform::OpenOptionsExt;
            options.mode(existing_mode.unwrap_or(0o666) & 0o7777);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777));
        }
        let _ = fsync(&file);
        drop(file);
        std::fs::rename(&temp, target)
    })();
    if let Err(error) = staged {
        let fallback = existing_mode.is_some()
            && matches!(
                crate::platform::errno(&error),
                Some(code) if code == libc::EXDEV || code == libc::EPERM || code == libc::EEXIST || code == libc::EBUSY || code == libc::EACCES
            );
        let _ = std::fs::remove_file(&temp);
        if !fallback {
            return Err(WriteFailure::io(format!("Could not write {}: {error}", target.display()), &error));
        }
        in_place = true;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(target)
            .map_err(|error| WriteFailure::io(format!("Could not write {}: {error}", target.display()), &error))?;
        file.write_all(bytes)
            .and_then(|()| fsync(&file))
            .map_err(|error| WriteFailure::io(format!("Could not write {}: {error}", target.display()), &error))?;
    }
    let size = std::fs::metadata(target).map(|meta| meta.len()).unwrap_or(0);
    if size != bytes.len() as u64 {
        return Err(WriteFailure::from(format!(
            "Write verification failed: {} is {size} bytes on disk, expected {}. The filesystem may have silently truncated the write (network drive / cloud sync).",
            target.display(),
            bytes.len()
        )));
    }
    if in_place && bytes.len() <= 10 * 1024 * 1024 {
        if let Ok(back) = std::fs::read(target) {
            if back != bytes {
                return Err(WriteFailure::from(format!(
                    "Write verification failed: {} does not hold what was written. The filesystem may have silently kept only part of the write, or another process may have changed the file.",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_encodings_and_refusals() {
        // Both decoders classify alike; the borrowed one is Read's.
        let detect = |bytes: &[u8]| {
            let (text, encoding, not_text) = decode_view(bytes);
            let (owned, owned_encoding, owned_not_text) = decode_owned(bytes.to_vec());
            assert_eq!((text.as_ref(), encoding, not_text), (owned.as_str(), owned_encoding, owned_not_text));
            (encoding, not_text)
        };
        assert_eq!(detect(&[0xFE, 0xFF, 0x80, b'a']).1, Some(NotText::Utf16Be));
        assert_eq!(detect(b"a\0\x80").1, Some(NotText::Nul));
        assert_eq!(decode_view(b"a\x80b").0, "a\u{FFFD}b");
        assert!(matches!(decode_view(b"plain").0, Cow::Borrowed("plain")));
        assert_eq!(detect(b"plain"), (Encoding::Utf8, None));
        assert_eq!(detect(&[0xFF, 0xFE, b'a', 0]), (Encoding::Utf16Le, None));
        assert_eq!(detect(&[0xFF, 0xFE, b'a']), (Encoding::Utf16Le, Some(NotText::Utf16LeOddLength)));
        assert_eq!(detect(&[0xFE, 0xFF, 0, b'a']).1, Some(NotText::Utf16Be));
        assert_eq!(detect(b"a\0b").1, Some(NotText::Nul));
        assert_eq!(detect(&[0x80, 0x81]).1, Some(NotText::NotUtf8));
        assert_eq!(detect(&[0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]).1, Some(NotText::Utf32Le));
        assert_eq!(detect(&[0xFF, 0xFE, 0, 0, b'a']).1, Some(NotText::Utf32Le));
        assert_eq!(detect(&[0xFF, 0xFE, 0, b'a']), (Encoding::Utf16Le, None));
    }

    // The old two-step forms, kept here as the reference the fast paths match.
    fn reference_parse(bytes: &[u8]) -> (String, LineEnding, Option<String>) {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let line_ending = line_ending_of(&text);
        if text.contains("\r\n") {
            let content = text.replace("\r\n", "\n");
            let mixed = line_ending == LineEnding::Lf || text.split_inclusive('\n').any(|s| s.ends_with('\n') && !s.ends_with("\r\n"));
            (content, line_ending, mixed.then_some(text))
        } else {
            (text, line_ending, None)
        }
    }

    fn reference_crlf(text: &str) -> String {
        let mut out = String::new();
        for line in text.split_inclusive('\n') {
            if let Some(body) = line.strip_suffix('\n') {
                out.push_str(body.strip_suffix('\r').unwrap_or(body));
                out.push_str("\r\n");
            } else {
                out.push_str(line);
            }
        }
        out
    }

    #[test]
    fn line_ending_folds_match_the_string_forms() {
        let texts = [
            "", "\n", "\r", "\r\n", "\r\r\n", "\n\r", "a\r\nb\r\nc", "a\nb\r\nc\n", "a\r\nb\nc\r\n", "\r\r\na\r\nb\r",
            "caf\u{e9}\r\n\u{1F600}\n", "\u{feff}x\r\ny\r\n", "no newline", "a\n\n\r\n\r\n\n", "\r\n\r\n\r\n",
        ];
        for text in texts {
            let (file, mixed) = parse_for_edit(text.as_bytes().to_vec());
            let (content, line_ending, reference_mixed) = reference_parse(text.as_bytes());
            assert_eq!((file.content.as_str(), file.line_ending, mixed.as_deref()), (content.as_str(), line_ending, reference_mixed.as_deref()), "{text:?}");
            assert_eq!(lf_text(text), text.replace("\r\n", "\n"), "{text:?}");
            assert_eq!(with_line_endings(text, LineEnding::Crlf), reference_crlf(text), "{text:?}");
            assert_eq!(utf16_units(text), text.encode_utf16().count(), "{text:?}");
        }
        assert!(matches!(lf_text("a\nb"), Cow::Borrowed("a\nb")));
        let long = "\u{1F600}a\u{e9}\u{4e2d}b\n".repeat(37);
        assert_eq!(utf16_units(&long), long.encode_utf16().count());
    }


    #[test]
    fn mixed_edits_preserve_context_and_choose_endings_per_change() {
        for (old, updated, expected) in [
            ("a\r\nb\nc\n", "a\nB\nc\n", "a\r\nB\nc\n"),
            ("a\nb\r\nc\n", "a\nB\nc\n", "a\nB\nc\n"),
            ("a\r\nb\nc\r\nd\r\n", "A\nb\nC\nd\n", "A\r\nb\nC\r\nd\r\n"),
            ("a\r\nb\nc\r\nd\r\n", "X\nY\nZ\nd\n", "X\nY\nZ\nd\r\n"),
            ("a\r\nb\nc\r\nd\r\n", "a\nb\nX\nc\nd\n", "a\r\nb\nX\nc\r\nd\r\n"),
            ("a\r\nb\nc\r\nd", "a\nb\nc\nD\nE", "a\r\nb\nc\r\nD\r\nE"),
        ] {
            let (file, raw) = parse_for_edit(old.as_bytes().to_vec());
            assert_eq!(mixed_edit_text(&file, &raw.unwrap(), updated).unwrap(), expected);
        }
    }

    #[test]
    fn crlf_files_keep_their_line_endings() {
        let parsed = parse(b"a\r\nb\r\nc\n".to_vec());
        assert_eq!(parsed.content, "a\nb\nc\n");
        assert_eq!(parsed.line_ending, LineEnding::Crlf);
        assert_eq!(with_line_endings("x\ny\n", parsed.line_ending), "x\r\ny\r\n");
        assert_eq!(with_line_endings("x\r\ny\n", LineEnding::Crlf), "x\r\ny\r\n");
        assert_eq!(with_line_endings("\r\r\n\nend\r", LineEnding::Crlf), "\r\r\n\r\nend\r");
        assert_eq!(parse(b"a\nb\r\n".to_vec()).line_ending, LineEnding::Lf);
    }

    #[test]
    fn the_byte_order_mark_stays() {
        assert_eq!(keep_bom(Some("\u{FEFF}old"), "new".into()), "\u{FEFF}new");
        assert_eq!(keep_bom(Some("old"), "new".into()), "new");
        assert_eq!(keep_bom(Some("\u{FEFF}old"), "".into()), "");
    }

    #[test]
    fn utf16le_round_trips() {
        let bytes = encode("\u{FEFF}h\u{e9}", Encoding::Utf16Le);
        assert_eq!(bytes, vec![0xFF, 0xFE, b'h', 0, 0xE9, 0]);
        assert_eq!(decode_view(&bytes).0, "\u{FEFF}h\u{e9}");
    }

    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_mode_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("file-io-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("f.txt");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
        write_bytes(&target, b"new text").map_err(String::from).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new text");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o444);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
