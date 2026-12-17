use crate::util::ValueExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_ENTRIES: usize = 256;
const MAX_FILES: usize = 20;
const MAX_FILES_VERIFIED: usize = 16;
const MAX_VERIFIED_BYTES: u64 = 31_457_280;
const MAX_BYTES: u64 = 524_288_000;
const NAME_LIMIT: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub file_uuid: String,
    pub file_name: String,
    pub sha256: Option<String>,
    pub file_size: Option<u64>,
    pub is_image: bool,
    pub position: Option<usize>,
}

fn canonical_uuid(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut bare = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        let low = &lower[raw.len() - rest.len()..];
        if low.starts_with("urn:") || low.starts_with("uuid:") {
            rest = &rest[if low.starts_with("urn:") { 4 } else { 5 }..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if !matches!(ch, '{' | '}' | '-') {
            bare.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    if bare.len() == 32 && bare.chars().all(|ch| ch.is_ascii_hexdigit()) {
        format!("{}-{}-{}-{}-{}", &bare[..8], &bare[8..12], &bare[12..16], &bare[16..20], &bare[20..])
    } else {
        raw.to_string()
    }
}

pub fn parse(frame: &Value) -> Vec<Attachment> {
    let Some(entries) = frame.array_at("file_attachments") else { return Vec::new() };
    let parsed: Vec<(Attachment, Option<f64>)> = entries
        .iter()
        .take(MAX_ENTRIES)
        .filter_map(|entry| {
            let file_uuid = canonical_uuid(entry.get("file_uuid")?.as_str()?);
            let file_name = entry.get("file_name")?.as_str()?.to_string();
            let sha256 = entry.str_at("sha256").map(str::to_string);
            let file_size = entry.f64_at("file_size").filter(|size| *size >= 0.0).map(|size| size as u64);
            let position = entry.f64_at("position");
            let is_image = entry.get("is_image") == Some(&Value::Bool(true));
            Some((Attachment { file_uuid, file_name, sha256, file_size, is_image, position: None }, position))
        })
        .collect();
    let mut sorted = parsed.clone();
    sorted.sort_by(|a, b| a.1.unwrap_or(0.0).total_cmp(&b.1.unwrap_or(0.0)));
    let ordered = parsed.len() == entries.len() && sorted.iter().enumerate().all(|(index, (_, position))| *position == Some((index + 1) as f64));
    (if ordered { sorted } else { parsed }).into_iter().enumerate().map(|(i, (mut attachment, _))| {
        attachment.position = ordered.then_some(i + 1);
        attachment
    }).collect()
}

fn safe_name(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let mut cleaned: String = base.chars().map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') { ch } else { '_' }).collect();
    if cleaned.is_empty() {
        cleaned = "attachment".into();
    }
    let dot = cleaned.rfind('.').filter(|dot| *dot > 0 && cleaned.len() - dot <= 16);
    let (stem, ext) = match dot {
        Some(dot) => cleaned.split_at(dot),
        None => (cleaned.as_str(), ""),
    };
    let room = NAME_LIMIT - ext.len();
    format!("{}{ext}", &stem[..stem.len().min(room)])
}

fn reserved(name: &str) -> bool {
    let name = name.trim_end_matches('_');
    static DEVICE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)\.(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])$").unwrap());
    let trailing = name.len() != name.trim_end_matches(['.', ' ', '\t', '\n', '\r']).len();
    trailing || DEVICE.is_match(name)
}

pub fn saved_name(attachment: &Attachment) -> String {
    let prefix: String = attachment.file_uuid.chars().take(8).map(|ch| if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') { ch } else { '_' }).collect();
    let prefix = if prefix.is_empty() { uuid::Uuid::new_v4().simple().to_string()[..8].to_string() } else { prefix };
    let name = safe_name(&attachment.file_name);
    let name = if reserved(&name) { format!("{name}_") } else { name };
    format!("{prefix}-{name}")
}

pub fn uploads_dir(session_id: &str) -> PathBuf {
    crate::config::config_dir().join("uploads").join(session_id)
}

#[derive(Clone)]
struct Saved {
    path: PathBuf,
    sha256: String,
    size: u64,
    bearer: String,
}

static SAVED: LazyLock<Mutex<HashMap<String, Saved>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        crate::runtime_env::http_builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default()
    });
    &CLIENT
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Download,
    TooLarge,
    DigestMismatch,
    Write,
}

#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    Saved(PathBuf, Option<Value>),
    LeftInPlace(PathBuf),
    Failed(Failure, Option<u16>),
}

fn failure_words(failure: Failure) -> &'static str {
    match failure {
        Failure::Download | Failure::TooLarge => "it could not be downloaded",
        Failure::DigestMismatch => "it failed integrity verification",
        Failure::Write => "it could not be written to the uploads directory",
    }
}

fn not_delivered(name: &str, why: &str) -> String {
    format!("[SendFile: \"{}\" was not delivered \u{2014} {why}]", safe_name(name))
}

fn did_not_arrive(missing: usize, of: usize) -> String {
    if of == 1 {
        "[attachment did not arrive]".to_string()
    } else if missing == of {
        format!("[{of} attachments did not arrive]")
    } else {
        format!("[{missing} of {of} attachments did not arrive]")
    }
}

fn left_in_place(path: &Path) -> String {
    format!(
        "[attachment not saved: \"{}\" holds something else (possibly a copy changed during this session), which was left in place. If this message shows the attachment's text, that text is what was sent, not what is at the path]",
        path.display()
    )
}

fn inline_image(bytes: &[u8], limits: Option<&crate::image_input::Limits>) -> Option<Value> {
    let image = crate::image_input::image_block(bytes, limits?);
    image.is_image().then_some(image.block)
}

async fn fetch(attachment: &Attachment, dir: &Path, base: &str, token: &str, limits: Option<&crate::image_input::Limits>) -> Fetched {
    let limit = if attachment.sha256.is_some() { MAX_VERIFIED_BYTES } else { MAX_BYTES };
    if attachment.file_size.is_some_and(|size| size > limit) {
        return Fetched::Failed(Failure::TooLarge, None);
    }
    let key = attachment.file_uuid.to_lowercase();
    let bearer = sha_hex(token.as_bytes());
    let recorded = SAVED.lock().get(&key).cloned();
    if let Some(saved) = recorded {
        let usable = saved.path.parent() == Some(dir)
            && saved.bearer == bearer
            && saved.size <= limit
            && attachment.sha256.as_ref().is_none_or(|sha| sha.eq_ignore_ascii_case(&saved.sha256));
        if let Some(bytes) = usable.then(|| std::fs::read(&saved.path).ok()).flatten().filter(|bytes| sha_hex(bytes) == saved.sha256) {
            crate::skills::debug_log_line(&format!("[bridge:inbound-attach] reused {} from this session ({})", attachment.file_uuid, saved.path.display()));
            return Fetched::Saved(saved.path, inline_image(&bytes, limits));
        }
        SAVED.lock().remove(&key);
    }
    let url = format!(
        "{}/api/oauth/files/{}/content",
        base.trim_end_matches('/'),
        crate::claudeai_plugins::uri_component(&attachment.file_uuid)
    );
    let response = client()
        .get(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("user-agent", super::api::user_agent())
        .header("anthropic-client-version", crate::config::VERSION)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            crate::skills::debug_log_line(&format!("[bridge:inbound-attach] fetch {} failed: {error}", attachment.file_uuid));
            return Fetched::Failed(Failure::Download, None);
        }
    };
    let status = response.status().as_u16();
    if status != 200 {
        crate::skills::debug_log_line(&format!("[bridge:inbound-attach] fetch {} failed: status={status}", attachment.file_uuid));
        return Fetched::Failed(Failure::Download, Some(status));
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(_) => return Fetched::Failed(Failure::Download, None),
    };
    if bytes.len() as u64 > limit {
        return Fetched::Failed(Failure::TooLarge, None);
    }
    let sha = sha_hex(&bytes);
    if attachment.sha256.as_ref().is_some_and(|expected| !expected.eq_ignore_ascii_case(&sha)) {
        return Fetched::Failed(Failure::DigestMismatch, None);
    }
    let path = dir.join(saved_name(attachment));
    match std::fs::read(&path) {
        Ok(existing) if existing == bytes.as_ref() => {}
        Ok(_) => return Fetched::LeftInPlace(path),
        Err(_) => {
            if write_private(dir, &path, &bytes).is_err() {
                return Fetched::Failed(Failure::Write, None);
            }
        }
    }
    SAVED.lock().insert(key, Saved { path: path.clone(), sha256: sha, size: bytes.len() as u64, bearer });
    Fetched::Saved(path, inline_image(&bytes, limits))
}

fn write_private(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(path)?, bytes)
}

#[derive(Default)]
pub struct Resolved {
    pub prefix: String,
    pub images: Vec<crate::api::ContentBlock>,
    pub reminders: Vec<String>,
}

fn quoted(path: &str) -> String {
    let safe = crate::tools::path_display::escape_controls(path).replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    format!("\"{safe}\"")
}

fn image_paths(paths: &[String], names: &[String], positions: &[usize], count: usize) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let single = paths.len() == 1;
    let named = if names.len() == paths.len() {
        let names = names.iter().map(|name| quoted(name)).collect::<Vec<_>>().join(" ");
        if single { format!(", named {names} by its sender,") } else { format!(" named {names} by their sender,") }
    } else {
        String::new()
    };
    let shown = paths.iter().map(|path| quoted(path)).collect::<Vec<_>>().join(" ");
    let mut text = if single {
        format!("The attached image{named} is also saved at {shown}. Use this file path only if a task needs the image file itself (for example, copying it into a file you are creating) — the image is already visible to you, so do not read the file just to view it.")
    } else {
        format!("The {} attached images, in display order,{named} are also saved at {shown}. Use these file paths only if a task needs the image files themselves (for example, copying them into a file you are creating) — the images are already visible to you, so do not read the files just to view them.", paths.len())
    };
    if positions.len() == paths.len() && paths.len() < count {
        let label = if single { "The image is number" } else { "The images are numbers" };
        let numbers = positions.iter().map(usize::to_string).collect::<Vec<_>>();
        let list = match &numbers[..] {
            [one] => one.clone(),
            [a, b] => format!("{a} and {b}"),
            [others @ .., last] => format!("{}, and {last}", others.join(", ")),
            [] => unreachable!(),
        };
        text.push_str(&format!(" The user attached {count} separate files to this message. {label} {list} in the order attached. The files named with @ fill the other places, in the order named."));
    }
    Some(format!("<system-reminder>\n{text}\n</system-reminder>"))
}

fn sender_name(name: &str) -> Option<String> {
    static DISALLOWED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[^\p{L}\p{M}\p{N}._-]|\p{Default_Ignorable_Code_Point}").unwrap());
    static MARKS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(^|[._-])\p{M}+|(\p{M}{8})\p{M}+").unwrap());
    if name.is_ascii() { return None; }
    let base = crate::unicode_norm::nfc(name.rsplit('/').next()?);
    let clean = DISALLOWED.replace_all(&base, "_");
    let clean = MARKS.replace_all(&clean, "${1}${2}_");
    let ext = clean.rfind('.').filter(|&i| i > 0 && clean.len() - i <= 16).unwrap_or(clean.len());
    let (stem, suffix) = clean.split_at(ext);
    let end = stem.floor_char_boundary(NAME_LIMIT - suffix.len());
    let name = format!("{}{suffix}", &stem[..end]);
    let name = name.trim_start_matches(['.', '-']);
    (!name.is_ascii()).then(|| name.to_string())
}

fn attached_file_names(files: &[(String, String)]) -> Option<String> {
    let mut lines = files.iter().filter_map(|(path, name)| {
        let name = sender_name(name)?;
        Some(format!("The file saved at {} was named \"{name}\" by its sender.", quoted(path)))
    }).collect::<Vec<_>>();
    if lines.is_empty() { return None; }
    lines.push(if lines.len() == 1 { "Use the path to read it." } else { "Use the paths to read them." }.to_string());
    Some(format!("<system-reminder>\n{}\n</system-reminder>", lines.join("\n")))
}

pub async fn resolve(attachments: &[Attachment], dir: &Path, base: &str, token: Option<&str>, model: Option<&str>) -> Resolved {
    let mut resolved = Resolved::default();
    if attachments.is_empty() {
        return resolved;
    }
    let verified = attachments.iter().filter(|attachment| attachment.sha256.is_some()).count();
    let cap = if verified == 0 { MAX_FILES } else { MAX_FILES_VERIFIED };
    let Some(token) = token else {
        crate::skills::debug_log_line("[bridge:inbound-attach] skip: no oauth token");
        let unverified = attachments.len() - verified;
        let mut notes: Vec<String> = attachments
            .iter()
            .filter(|attachment| attachment.sha256.is_some())
            .take(MAX_FILES_VERIFIED)
            .map(|attachment| not_delivered(&attachment.file_name, "it could not be downloaded (not signed in)"))
            .collect();
        if verified > MAX_FILES_VERIFIED {
            notes.push(dropped_note(verified - MAX_FILES_VERIFIED));
        }
        if unverified > 0 {
            notes.push(did_not_arrive(unverified, unverified));
        }
        resolved.prefix = format!("{} ", notes.join(" "));
        return resolved;
    };
    crate::skills::debug_log_line(&format!("[bridge:inbound-attach] resolving {} attachment(s)", attachments.len()));
    let over = attachments.len() > cap;
    let taken = &attachments[..attachments.len().min(cap)];
    let mut paths = Vec::new();
    let mut notes = Vec::new();
    if over && verified > 0 {
        notes.push(dropped_note(attachments.len() - cap));
    }
    let mut missing = 0usize;
    let mut statuses = std::collections::BTreeSet::new();
    let limits = model.map(crate::image_input::limits_for);
    let names_enabled = model.is_some() && crate::flags::on("tengu_plain_locket");
    let mut images = Vec::new();
    let mut names = Vec::new();
    let mut positions = Vec::new();
    let mut files = Vec::new();
    for attachment in taken {
        let inline = limits.as_ref().filter(|_| attachment.is_image && attachment.sha256.is_none());
        match fetch(attachment, dir, base, token, inline).await {
            Fetched::Saved(path, image) => {
                let path = path.to_string_lossy().into_owned();
                if let Some(block) = image.and_then(|block| serde_json::from_value(block).ok()) {
                    resolved.images.push(block);
                    images.push(path);
                    positions.extend(attachment.position);
                    if names_enabled && !attachment.file_name.is_empty() {
                        names.push(safe_name(&attachment.file_name));
                    }
                } else {
                    paths.push(format!("@\"{path}\""));
                    if names_enabled && attachment.sha256.is_none() && !attachment.file_name.is_ascii() {
                        files.push((path, attachment.file_name.clone()));
                    }
                }
            }
            Fetched::LeftInPlace(path) => notes.push(left_in_place(&path)),
            Fetched::Failed(failure, status) => {
                if attachment.sha256.is_some() {
                    notes.push(not_delivered(&attachment.file_name, failure_words(failure)));
                } else {
                    missing += 1;
                    statuses.extend(status);
                }
            }
        }
    }
    // Unverified files over the cap count as missing (`count_cap`).
    let capped = if verified == 0 { attachments.len() - taken.len() } else { 0 };
    let taken_verified = taken.iter().filter(|attachment| attachment.sha256.is_some()).count();
    if missing > 0 || capped > 0 {
        notes.push(did_not_arrive(missing + capped, taken.len() - taken_verified + capped));
    }
    if capped > 0 {
        notes.push(format!("[a message takes at most {cap} attachments]"));
    }
    if !statuses.is_empty() {
        let list: Vec<String> = statuses.iter().map(u16::to_string).collect();
        notes.push(format!("[A file could not be downloaded: HTTP {}]", list.join(", ")));
    }
    if images.len() + paths.len() != attachments.len() { positions.clear(); }
    resolved.reminders.extend(image_paths(&images, &names, &positions, attachments.len()));
    resolved.reminders.extend(attached_file_names(&files));
    paths.extend(notes);
    if !paths.is_empty() { resolved.prefix = format!("{} ", paths.join(" ")); }
    resolved
}

fn dropped_note(count: usize) -> String {
    format!("[SendFile: {count} additional attachment(s) were dropped \u{2014} max {MAX_FILES_VERIFIED} per message]")
}

pub fn with_prefix(text: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return text.to_string();
    }
    if text.trim().is_empty() {
        return prefix.trim_end().to_string();
    }
    static WRAPPER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^<cross-session-message\b[^>]*>\n?").unwrap());
    match WRAPPER.find(text) {
        Some(head) => format!("{}{prefix}{}", head.as_str(), &text[head.end()..]),
        None => format!("{prefix}{text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            TempDir(std::env::temp_dir().join(format!("rc-attach-{}", uuid::Uuid::new_v4())))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn inlined_image_paths_require_an_inline_copy_and_keep_mixed_order() {
        assert!(image_paths(&[], &[], &[], 1).is_none());
        assert_eq!(image_paths(&["/a.png".into()], &["a.png".into()], &[2], 3).unwrap(), "<system-reminder>\nThe attached image, named \"a.png\" by its sender, is also saved at \"/a.png\". Use this file path only if a task needs the image file itself (for example, copying it into a file you are creating) — the image is already visible to you, so do not read the file just to view it. The user attached 3 separate files to this message. The image is number 2 in the order attached. The files named with @ fill the other places, in the order named.\n</system-reminder>");
    }

    #[test]
    fn attached_file_names_say_only_names_lost_in_ascii_paths() {
        assert!(attached_file_names(&[("/id-a.txt".into(), "a.txt".into())]).is_none());
        assert_eq!(attached_file_names(&[("/id-_.txt".into(), "猫.txt".into())]).unwrap(), "<system-reminder>\nThe file saved at \"/id-_.txt\" was named \"猫.txt\" by its sender.\nUse the path to read it.\n</system-reminder>");
    }

    #[test]
    fn entries_parse_with_canonical_ids_and_run_in_position_order() {
        let frame = json!({"file_attachments": [
            {"file_uuid": "{AABBCCDD11223344556677889900AABB}", "file_name": "b.png", "position": 2, "sha256": null},
            {"file_uuid": "urn:uuid:00112233-4455-6677-8899-aabbccddeeff", "file_name": "a.pdf", "position": 1, "file_size": 10},
        ]});
        let parsed = parse(&frame);
        assert_eq!(parsed.iter().map(|a| a.file_name.as_str()).collect::<Vec<_>>(), ["a.pdf", "b.png"]);
        assert_eq!(parsed[0].file_uuid, "00112233-4455-6677-8899-aabbccddeeff");
        assert_eq!(parsed[1].file_uuid, "AABBCCDD-1122-3344-5566-77889900AABB");
        assert_eq!(parsed[0].file_size, Some(10));
        let frame = json!({"file_attachments": [
            {"file_uuid": "x", "file_name": "b", "position": 2},
            {"file_uuid": "y", "file_name": "a", "position": 1},
            {"file_name": "no id"},
        ]});
        assert_eq!(parse(&frame).iter().map(|a| a.file_name.as_str()).collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn saved_names_are_safe_and_keep_their_extension() {
        let named = |uuid: &str, name: &str| saved_name(&Attachment { file_uuid: uuid.into(), file_name: name.into(), sha256: None, file_size: None, is_image: false, position: None });
        assert_eq!(named("0123abcd-0000", "My Report (final).pdf"), "0123abcd-My_Report__final_.pdf");
        assert_eq!(named("0123abcd-0000", "../../etc/passwd"), "0123abcd-passwd");
        assert_eq!(named("0123abcd-0000", "notes."), "0123abcd-notes._");
        assert_eq!(named("0123abcd-0000", "x.CON"), "0123abcd-x.CON_");
        let long = format!("{}.txt", "a".repeat(300));
        assert_eq!(named("0123abcd", &long).len(), 9 + NAME_LIMIT);
    }

    #[test]
    fn the_prefix_goes_before_the_prompt_or_inside_a_peer_wrapper() {
        assert_eq!(with_prefix("look", "@\"/u/a.png\" "), "@\"/u/a.png\" look");
        assert_eq!(with_prefix("  ", "@\"/u/a.png\" "), "@\"/u/a.png\"");
        assert_eq!(with_prefix("<cross-session-message from=\"x\">\nhi", "@\"p\" "), "<cross-session-message from=\"x\">\n@\"p\" hi");
        assert_eq!(did_not_arrive(1, 1), "[attachment did not arrive]");
        assert_eq!(did_not_arrive(2, 2), "[2 attachments did not arrive]");
        assert_eq!(did_not_arrive(1, 3), "[1 of 3 attachments did not arrive]");
    }

    fn serve(count: usize, body: &'static [u8]) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut connections = 0;
            while seen.len() < count {
                let Ok((mut stream, _)) = listener.accept() else { break };
                connections += 1;
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                loop {
                    let mut buffer = [0u8; 4096];
                    let mut request = Vec::new();
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    if request.is_empty() {
                        break;
                    }
                    let line = String::from_utf8_lossy(&request).lines().next().unwrap_or_default().to_string();
                    seen.push(format!("{connections} {line}"));
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                    if seen.len() >= count {
                        break;
                    }
                }
            }
            seen
        });
        (base, handle)
    }

    #[tokio::test]
    async fn downloads_share_a_connection_and_a_saved_file_is_not_fetched_again() {
        let (base, server) = serve(2, b"hello");
        let dir = TempDir::new();
        let first = Attachment { file_uuid: "11111111-aaaa".into(), file_name: "a.txt".into(), sha256: None, file_size: None, is_image: false, position: None };
        let second = Attachment { file_uuid: "22222222-bbbb".into(), file_name: "b.txt".into(), sha256: Some(sha_hex(b"hello")), file_size: Some(5), is_image: false, position: None };
        let prefix = resolve(&[first.clone(), second.clone()], &dir.0, &base, Some("tok"), None).await.prefix;
        let a = &dir.0.join("11111111-a.txt");
        let b = &dir.0.join("22222222-b.txt");
        assert_eq!(prefix, format!("@\"{}\" @\"{}\" ", a.display(), b.display()));
        assert_eq!(std::fs::read(&a).unwrap(), b"hello");
        let again = resolve(&[first], &dir.0, &base, Some("tok"), None).await.prefix;
        assert_eq!(again, format!("@\"{}\" ", a.display()));
        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|line| line.starts_with("1 GET /api/oauth/files/")), "{seen:?}");
    }

    #[tokio::test]
    async fn a_signed_out_session_fetches_nothing_and_says_so() {
        let dir = TempDir::new();
        let plain = Attachment { file_uuid: "33333333".into(), file_name: "a".into(), sha256: None, file_size: None, is_image: false, position: None };
        let checked = Attachment { file_uuid: "44444444".into(), file_name: "b c".into(), sha256: Some("00".into()), file_size: None, is_image: false, position: None };
        assert_eq!(
            resolve(&[plain, checked], &dir.0, "http://127.0.0.1:9", None, None).await.prefix,
            "[SendFile: \"b_c\" was not delivered \u{2014} it could not be downloaded (not signed in)] [attachment did not arrive] "
        );
    }
}
