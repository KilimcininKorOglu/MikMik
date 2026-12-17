use super::{parse_document, propose, save_coded, Answers, Failure, Posture, Session};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use std::path::{Component, Path, PathBuf};

use crate::util::fancy_re;

const USAGE: &str = include_str!("usage.txt");
const APPLY_FILE_CAP: u64 = 1_000_000;

fancy_re!(static REQUEST_ID = r"^--request-id(?:=|\s+(?!--))(\S+)\s*");
fancy_re!(static REQUEST_ID_NO_VALUE = r"^--request-id=?(?=\s|$)");
fancy_re!(static REQUEST_ID_LEADS = r"^--request-id(?:=|\s|$)");
fancy_re!(static UUID = r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$");
fancy_re!(static APPLY_TARGET = r"^--apply-target(?:[= ]\s*(\S+))?(?:\s+|$)");
fancy_re!(static APPLY_TARGET_LEADS = r"^--apply-target(?:[= ]|\s|$)");
fancy_re!(static HASH_OR_FILE = r"^(?:--expect-sha256|--apply-file)(?:\s|$)");
fancy_re!(static HASH_EQUALS = r"^--expect-sha256=");
fancy_re!(static HASH_LEADS = r"^--expect-sha256(?:\s|$)");
fancy_re!(static HASH_VALUE = r"(?s)^--expect-sha256\s+(\S+)\s*(.*)$");
fancy_re!(static APPLY_FILE_LEADS = r"^--apply-file(?:\s|$)");
fancy_re!(static APPLY_FILE_PATH = r"(?s)^--apply-file\s+(.+)$");
fancy_re!(static HASH_LATER = r"(?:^|\s)--expect-sha256(?:=|\s|$)");
fancy_re!(static REQUEST_ID_LATER = r"(?:^|\s)--request-id(?:=|\s|$)");
fancy_re!(static APPLY_TARGET_LATER = r"(?:^|\s)--apply-target(?:=|\s|$)");
fancy_re!(static WIZARD = r"^--wizard posture=(\S+) scope=(\S+) depth=(\S+)\s+--propose$");
fancy_re!(static APPLY_WORD = r"--apply\b");
fancy_re!(static SHA256 = r"^[0-9a-fA-F]{64}$");

fn matches(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

enum Request {
    Usage(String),
    Propose(Answers, &'static str),
    Apply { path: String, target: Option<&'static str>, expected: Option<String> },
}

fn usage_with(prefix: &str) -> Request {
    Request::Usage(format!("{prefix}\n{USAGE}"))
}

fn extract_request_id(text: &str) -> Result<(&str, Option<String>), String> {
    let captures = REQUEST_ID.captures(text).ok().flatten();
    let Some(token) = captures.as_ref().and_then(|found| found.get(1)) else {
        if matches(&REQUEST_ID_NO_VALUE, text) {
            return Err(format!("--request-id needs a value.\n{USAGE}"));
        }
        return Ok((text, None));
    };
    if !matches(&UUID, token.as_str()) {
        return Err(format!("--request-id must be a UUID in canonical 8-4-4-4-12 hex-and-dash form (either case) \u{2014} the token is refused, not echoed.\n{USAGE}"));
    }
    let consumed = captures.as_ref().and_then(|found| found.get(0)).map_or(0, |whole| whole.end());
    Ok((&text[consumed..], Some(token.as_str().to_string())))
}

fn unquoted(path: &str) -> &str {
    let quoted = (path.starts_with('"') && path.ends_with('"')) || (path.starts_with('\'') && path.ends_with('\''));
    if quoted && path.len() >= 2 { &path[1..path.len() - 1] } else { path }
}

fn pick<'a>(value: Option<&str>, choices: &[&'a str]) -> Option<&'a str> {
    choices.iter().copied().find(|choice| Some(*choice) == value)
}

fn parse_flags(text: &str) -> Request {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "--help" || trimmed == "-h" {
        return Request::Usage(USAGE.to_string());
    }
    if matches(&REQUEST_ID_LEADS, trimmed) {
        return usage_with("--request-id was given more than once \u{2014} pass exactly one, as the first flag.");
    }
    let mut rest = trimmed;
    let mut target = None;
    if let Some(found) = APPLY_TARGET.captures(rest).ok().flatten() {
        target = pick(found.get(1).map(|value| value.as_str()), &["user", "project"]);
        if target.is_none() {
            return usage_with("--apply-target must be \"user\" or \"project\".");
        }
        rest = &rest[found.get(0).map_or(0, |whole| whole.end())..];
        if matches(&APPLY_TARGET_LEADS, rest) {
            return usage_with("--apply-target was given more than once \u{2014} pass exactly one.");
        }
        if matches(&REQUEST_ID_LEADS, rest) {
            return usage_with("--request-id must come first, before --apply-target and --expect-sha256.");
        }
        if !matches(&HASH_OR_FILE, rest) {
            return usage_with("--apply-target only applies to --apply-file.");
        }
    }
    let mut expected = None;
    if matches(&HASH_EQUALS, rest) {
        return usage_with("--expect-sha256 takes its value space-separated, not with `=`: --expect-sha256 <64-hex> --apply-file <path>.");
    }
    if matches(&HASH_LEADS, rest) {
        let found = HASH_VALUE.captures(rest).ok().flatten();
        let value = found.as_ref().and_then(|found| found.get(1)).map(|value| value.as_str());
        let Some(value) = value.filter(|value| !value.starts_with("--")) else {
            return usage_with("--expect-sha256 needs the 64-character hex sha256 of the proposal file\u{2019}s exact bytes.");
        };
        expected = Some(value.to_string());
        rest = found.as_ref().and_then(|found| found.get(2)).map_or("", |tail| tail.as_str());
        if !matches(&APPLY_FILE_LEADS, rest) {
            return usage_with("--expect-sha256 applies only to --apply-file and must come directly before it (--apply-target goes before --expect-sha256).");
        }
    }
    if matches(&APPLY_FILE_LEADS, rest) {
        let Some(path) = APPLY_FILE_PATH.captures(rest).ok().flatten().and_then(|found| found.get(1)).map(|path| path.as_str().trim()) else {
            return usage_with("--apply-file needs a path to the reviewed proposal JSON.");
        };
        if matches(&HASH_LATER, path) {
            return usage_with("--expect-sha256 must come before --apply-file, not after it.");
        }
        if matches(&REQUEST_ID_LATER, path) {
            return usage_with("--request-id must come first, before --expect-sha256 and --apply-file \u{2014} not after --apply-file.");
        }
        if matches(&APPLY_TARGET_LATER, path) {
            return usage_with("--apply-target must come before --expect-sha256 and --apply-file \u{2014} not after --apply-file.");
        }
        return Request::Apply { path: unquoted(path).to_string(), target, expected };
    }
    let Some(wizard) = WIZARD.captures(rest).ok().flatten() else {
        if matches(&APPLY_WORD, rest) {
            return Request::Usage("One-shot --apply isn\u{2019}t available (it would write model output with no review). Use --propose, show the result to the user, then --apply-file <path>.".to_string());
        }
        return usage_with("Couldn\u{2019}t parse arguments.");
    };
    let word = |index: usize| wizard.get(index).map(|value| value.as_str());
    let posture = pick(word(1), &["personal", "open-source", "enterprise", "mixed"]);
    let scope = pick(word(2), &["all", "project"]);
    let depth = pick(word(3), &["both", "shell", "repos", "here"]);
    let (Some(posture), Some(scope), Some(depth)) = (posture, scope, depth) else {
        return usage_with("Couldn\u{2019}t parse arguments.");
    };
    let posture = Posture::ALL.into_iter().find(|candidate| candidate.value() == posture).unwrap_or(Posture::Mixed);
    let answers = Answers {
        posture,
        shell_history: matches!(depth, "both" | "shell"),
        home_repos: matches!(depth, "both" | "repos"),
        all_projects: scope == "all",
    };
    Request::Propose(answers, scope)
}

fn parse(args: &str) -> (Request, Option<String>) {
    match extract_request_id(args.trim()) {
        Err(message) => (Request::Usage(message), None),
        Ok((rest, id)) => (parse_flags(rest), id),
    }
}

fn failure(code: &str, reason: impl Into<String>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("ok".into(), json!(false));
    out.insert("code".into(), json!(code));
    out.insert("reason".into(), json!(reason.into()));
    out
}

fn allowed_apply_path(path: &Path) -> bool {
    let target = lexical(path);
    let mut roots = Vec::new();
    for dir in [crate::runtime_env::temp_dir(), crate::config::config_dir()] {
        roots.push(lexical(&dir));
        if let Ok(real) = crate::platform::canonicalize(&dir) {
            roots.push(real);
        }
    }
    roots.iter().any(|root| target != *root && target.strip_prefix(root).is_ok())
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn network_path(path: &str) -> bool {
    path.starts_with("\\\\") || path.starts_with("//")
}

enum Read {
    Failed,
    TooLarge,
    Bytes(Vec<u8>, String),
}

fn read_proposal(path: &Path) -> Read {
    use crate::platform::MetadataExt;
    let Ok(meta) = crate::platform::lstat(path) else { return Read::Failed };
    if !meta.is_file() || meta.nlink() != 1 {
        return Read::Failed;
    }
    if meta.len() > APPLY_FILE_CAP {
        return Read::TooLarge;
    }
    let Ok(bytes) = std::fs::read(path) else { return Read::Failed };
    let text = if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        String::from_utf8_lossy(body).into_owned()
    };
    Read::Bytes(bytes, text)
}

fn apply(rt: &crate::tools::Runtime, path: &str, target: Option<&'static str>, expected: Option<&str>) -> Map<String, Value> {
    let Some(expected) = expected else {
        return failure("missing_hash_arg", "--expect-sha256 is required: pass the 64-character hex sha256 of the proposal file\u{2019}s exact bytes, before --apply-file. Every non-interactive apply is hash-bound.");
    };
    if !matches(&SHA256, expected) {
        return failure("bad_hash_arg", "--expect-sha256 must be the 64-character hex sha256 digest of the proposal file\u{2019}s exact bytes.");
    }
    let file = Path::new(path);
    if !crate::platform::is_absolute(path) || network_path(path) || !allowed_apply_path(file) {
        return failure("bad_path", "Pass an absolute path under the system temp directory or the Claude config directory \u{2014} --apply-file only reads proposal files the reviewing host wrote there.");
    }
    if crate::turn_reminders::read_denied(rt, file) {
        return failure("read_denied", "That path is covered by a permissions.deny read rule. Write the proposal somewhere the session can read.");
    }
    let (bytes, text) = match read_proposal(file) {
        Read::Failed => return failure("read_failed", "Couldn\u{2019}t read the proposal file. Check the path and that it is a regular file."),
        Read::TooLarge => return failure("too_large", "The proposal file is over the 1 MB cap \u{2014} a real proposal is a few KB. Regenerate it with --propose."),
        Read::Bytes(bytes, text) => (bytes, text),
    };
    let expected = expected.to_lowercase();
    if sha256_hex(&bytes) != expected {
        let mut out = failure("hash_mismatch", "The proposal file\u{2019}s bytes do not match the reviewed digest \u{2014} the file changed after it was approved. Nothing was written; regenerate the proposal, re-review, and retry.");
        let reason = out.remove("reason").unwrap_or_default();
        out.insert("expectedSha256".into(), json!(expected));
        out.insert("reason".into(), reason);
        return out;
    }
    let parsed = match parse_document(&text) {
        Ok(parsed) => parsed,
        Err(failed) => {
            let reason = if failed.code == "parse_failed" {
                "That file doesn\u{2019}t contain a proposal this command can read. Regenerate it with --propose and pass that output.".to_string()
            } else {
                match failed.reason.strip_suffix("Re-run to try again.").or_else(|| failed.reason.strip_suffix("Re-run to try again")) {
                    Some(head) => format!("{head}Regenerate the proposal with --propose."),
                    None => failed.reason,
                }
            };
            return failure(failed.code, reason);
        }
    };
    if let Some(target) = target {
        let wanted = if target == "user" { "all" } else { "project" };
        if parsed.scope != Some(wanted) {
            let reason = match parsed.scope {
                None => format!("This proposal was generated before save scope was recorded, so --apply-target {target} can\u{2019}t confirm it matches. Regenerate the proposal with --propose, answering scope={wanted}."),
                Some(scope) => format!("This proposal was generated for a different save scope ({scope}) than --apply-target {target} expects ({wanted}). Regenerate the proposal with --propose, answering scope={wanted}."),
            };
            return failure("scope_mismatch", reason);
        }
    }
    match save_coded(parsed.mode, Some(&parsed.proposal.auto_mode()), &parsed.proposal.remove_from_permissions_allow) {
        Err((code, message)) => failure(code, message),
        Ok(saved) => {
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            out.insert("filePath".into(), json!(saved.file_path.display().to_string()));
            out.insert("autoModeKeysWritten".into(), json!(saved.keys_written));
            out.insert("environmentEntriesPreserved".into(), json!(saved.environment_preserved));
            out.insert("permissionsAllowRemoved".into(), json!(saved.removed));
            out.insert("permissionsAllowNotFound".into(), json!(saved.not_found));
            out.insert("permissionsAllowSkipped".into(), json!(saved.skipped));
            out.insert("warnings".into(), json!(saved.warnings));
            if let Some(target) = target {
                out.insert("target".into(), json!(target));
            }
            if parsed.dropped > 0 {
                out.insert("droppedUnsafeAllowCount".into(), json!(parsed.dropped));
            }
            out
        }
    }
}

async fn propose_scan(rt: &crate::tools::Runtime, answers: Answers, scope: &'static str) -> Map<String, Value> {
    if let Some(text) = crate::tui::auto_mode_setup_blocked(rt.bare) {
        let code = if text.contains("has expired") { "login_expired" } else { "not_logged_in" };
        return failure(code, text);
    }
    let session = match Session::for_runtime(rt) {
        Ok(session) => session,
        Err(error) => {
            crate::skills::debug_log_line(&format!("auto-mode-setup sideQuery failed: {error}"));
            return failure("api_failed", "The model call didn\u{2019}t complete. This is usually temporary \u{2014} re-run to try again.");
        }
    };
    match propose(session, rt.cwd(), answers).await {
        Err(Failure { code, reason }) => failure(code, reason),
        Ok(proposal) => {
            let mut body = Map::new();
            body.insert("environment".into(), json!(proposal.environment));
            body.insert("allow".into(), json!(proposal.allow));
            body.insert("soft_deny".into(), json!(proposal.soft_deny));
            body.insert("hard_deny".into(), json!(proposal.hard_deny));
            body.insert("remove_from_permissions_allow".into(), json!(proposal.remove_from_permissions_allow));
            body.insert("notes".into(), json!(proposal.notes));
            body.insert("mode".into(), json!("append"));
            body.insert("scope".into(), json!(scope));
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            out.insert("proposal".into(), Value::Object(body));
            out
        }
    }
}

pub fn headless(rt: &crate::tools::Runtime, args: &str) -> String {
    let (request, request_id) = parse(args);
    let mut result = match request {
        Request::Usage(message) => {
            let mut out = failure("usage", message);
            out.insert("usage".into(), json!(USAGE));
            out
        }
        Request::Apply { path, target, expected } => apply(rt, &path, target, expected.as_deref()),
        Request::Propose(answers, scope) => tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(propose_scan(rt, answers, scope))
        }),
    };
    if let Some(id) = request_id {
        result.insert("requestId".into(), json!(id));
    }
    serde_json::to_string_pretty(&Value::Object(result)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111-2222-3333-4444-555555555555";

    fn usage_reason(args: &str) -> Option<String> {
        match parse(args).0 {
            Request::Usage(message) => Some(message),
            _ => None,
        }
    }

    #[test]
    fn the_request_id_leads_and_is_checked() {
        assert_eq!(usage_reason("").as_deref(), Some(USAGE));
        assert_eq!(parse(&format!("--request-id {ID} --help")).1.as_deref(), Some(ID));
        assert!(usage_reason("--request-id").unwrap().starts_with("--request-id needs a value.\n"));
        assert!(usage_reason("--request-id abc").unwrap().starts_with("--request-id must be a UUID"));
        assert!(usage_reason(&format!("--request-id {ID} --request-id {ID}")).unwrap().starts_with("--request-id was given more than once"));
    }

    #[test]
    fn apply_flags_ride_in_the_documented_order() {
        let hash = "a".repeat(64);
        assert!(matches!(parse(&format!("--apply-target user --expect-sha256 {hash} --apply-file /tmp/x")).0, Request::Apply { target: Some("user"), .. }));
        assert!(usage_reason(&format!("--apply-file /tmp/x --expect-sha256 {hash}")).unwrap().starts_with("--expect-sha256 must come before --apply-file"));
        assert!(usage_reason("--apply-target bad").unwrap().starts_with("--apply-target must be"));
        assert!(usage_reason("--apply-target user").unwrap().starts_with("--apply-target only applies to --apply-file."));
        assert!(usage_reason("--apply foo").unwrap().starts_with("One-shot --apply"));
        assert!(matches!(parse("--wizard posture=mixed scope=project depth=here --propose").0, Request::Propose(_, "project")));
        assert!(usage_reason("--wizard posture=nope scope=all depth=both --propose").unwrap().starts_with("Couldn\u{2019}t parse arguments."));
    }
}
