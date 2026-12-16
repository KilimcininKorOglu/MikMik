use std::cmp::Ordering;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::plugin_market::{self, CacheCopy};

pub(crate) const MARKET: &str = "npm";
pub(crate) type Failure = (String, &'static str);

const VIEW_FIELDS: [&str; 6] = ["name", "version", "dist.tarball", "dist.integrity", "dist.shasum", "dist-tags.latest"];

pub(crate) struct Spec {
    pub(crate) package: String,
    pub(crate) version: Option<String>,
}

impl Spec {
    pub(crate) fn id(&self) -> String {
        format!("{}@{MARKET}", self.package)
    }
}

fn registry_name(name: &str) -> bool {
    let scoped = regex::Regex::new(r"^@[a-z0-9][a-z0-9\-._]*/[a-z0-9][a-z0-9\-._]*$").expect("valid regex");
    let bare = regex::Regex::new(r"^[a-z0-9][a-z0-9\-._]*$").expect("valid regex");
    !name.contains("..") && !name.contains("//") && (scoped.is_match(name) || bare.is_match(name))
}

pub(crate) fn npm_name(name: &str) -> bool {
    registry_name(&name.to_ascii_lowercase())
}

pub(crate) fn spec(arg: &str) -> Option<Spec> {
    let (rest, market) = arg.rsplit_once('@')?;
    if !market.eq_ignore_ascii_case(MARKET) || rest.is_empty() {
        return None;
    }
    let split = if let Some(scoped) = rest.strip_prefix('@') { scoped.find('@').map(|at| at + 1) } else { rest.find('@') };
    let (package, version) = match split {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    (registry_name(package) && version != Some("")).then(|| Spec { package: package.to_string(), version: version.map(str::to_string) })
}

pub(crate) fn plugin_id(arg: &str) -> Option<String> {
    let (rest, market) = arg.rsplit_once('@')?;
    if rest.is_empty() || !market.eq_ignore_ascii_case(MARKET) {
        return None;
    }
    let name = spec(arg).map_or_else(|| rest.to_string(), |spec| spec.package);
    Some(format!("{name}@{MARKET}"))
}

pub(crate) fn is_plugin_id(id: &str) -> bool {
    id.strip_suffix("@npm").is_some_and(registry_name)
}

fn http_url(text: &str) -> bool {
    regex::Regex::new(r"(?i)^https?://[^/\\]").expect("valid regex").is_match(text)
        && reqwest::Url::parse(text).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

pub(crate) fn install_refusal(arg: &str) -> Option<Failure> {
    if spec(arg).is_none() {
        return arg.to_lowercase().ends_with("@npm").then(|| (
            format!("\"{arg}\" is not an npm package spec: expected <package>@npm, e.g. @scope/name@npm, name@npm or name@1.2.3@npm"),
            "not_found",
        ));
    }
    None
}

fn shown(text: &str, max: usize) -> String {
    let escapes = regex::Regex::new(r"\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b[\]PX^_][^\x1b\x07]*(?:\x07|\x1b\\)").expect("valid regex");
    let mut text = text.to_string();
    for _ in 0..4 {
        let next = escapes.replace_all(&text, "").into_owned();
        if next == text {
            break;
        }
        text = next;
    }
    let text = regex::Regex::new(" {2,}").expect("valid regex").replace_all(&text, " ").trim().to_string();
    plugin_market::display_text(&text, max)
}

fn failed(message: String) -> Failure {
    let code = plugin_market::error_code(&message);
    (message, code)
}

pub(crate) fn valid_range(range: &str) -> bool {
    let number = r"(?:0|[1-9]\d*)";
    let part = format!(r"(?:{number}|x|X|\*)");
    let pre_id = format!(r"(?:{number}|\d*[a-zA-Z-][a-zA-Z0-9-]*)");
    let pre = format!(r"(?:-{pre_id}(?:\.{pre_id})*)");
    let build = r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)";
    let plain = format!(r"[v=\s]*{part}(?:\.{part}(?:\.{part}{pre}?{build}?)?)?");
    let loose_id = r"(?:\d+|\d*[a-zA-Z-][a-zA-Z0-9-]*)";
    let loose = format!(r"[v=\s]*\d+\.\d+\.\d+(?:-?{loose_id}(?:\.{loose_id})*)?{build}?");
    let operator = r"(?:<|>)?=?";
    let hyphen = regex::Regex::new(&format!(r"^\s*{plain}\s+-\s+{plain}\s*$")).expect("valid regex");
    let operator_trim = regex::Regex::new(&format!(r"(\s*)({operator})\s*({loose}|{plain})")).expect("valid regex");
    let tilde_trim = regex::Regex::new(r"(\s*)~>?\s+").expect("valid regex");
    let caret_trim = regex::Regex::new(r"(\s*)\^\s+").expect("valid regex");
    let comparator = regex::Regex::new(&format!(r"^(?:\^|~>?|{operator}\s*){plain}$")).expect("valid regex");
    range.split("||").all(|alternative| {
        let alternative = alternative.trim();
        if hyphen.is_match(alternative) {
            return true;
        }
        let alternative = operator_trim.replace_all(alternative, "${1}${2}${3}");
        let alternative = tilde_trim.replace_all(&alternative, "${1}~");
        let alternative = caret_trim.replace_all(&alternative, "${1}^");
        alternative.split_whitespace().all(|part| comparator.is_match(part))
    })
}

pub(crate) fn version_spec(spec: &str) -> bool {
    let tarball = regex::Regex::new(r"(?i)[.](?:tgz|tar.gz|tar)$").expect("valid regex");
    let tag = regex::Regex::new(r"(?i)^[a-z0-9][a-z0-9._-]{0,127}$").expect("valid regex");
    !tarball.is_match(spec) && (valid_range(spec) || tag.is_match(spec))
}

struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

fn parse_version(text: &str) -> Option<Version> {
    let id = r"(?:0|[1-9]\d*|\d*[a-zA-Z-][a-zA-Z0-9-]*)";
    let full = regex::Regex::new(&format!(
        r"^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-({id}(?:\.{id})*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
    )).expect("valid regex");
    let captures = full.captures(text.trim())?;
    let number = |index: usize| captures[index].parse::<u64>().ok();
    Some(Version {
        core: [number(1)?, number(2)?, number(3)?],
        pre: captures.get(4).map_or_else(Vec::new, |pre| pre.as_str().split('.').map(str::to_string).collect()),
    })
}

fn precedence(left: &Version, right: &Version) -> Ordering {
    left.core.cmp(&right.core).then_with(|| match (left.pre.is_empty(), right.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (a, b) in left.pre.iter().zip(&right.pre) {
                let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                    (Ok(a), Ok(b)) => a.cmp(&b),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => a.cmp(b),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
            left.pre.len().cmp(&right.pre.len())
        }
    })
}

struct Run {
    ok: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn npm(work: &Path, args: &[&str], timeout_secs: u64) -> Run {
    let mut command = crate::platform::command("npm");
    command
        .arg(format!("--git={}", work.join("git-is-disabled").display()))
        .args(args)
        .current_dir(work)
        .env("npm_config_ignore_scripts", "true");
    match plugin_market::package_command(&mut command, Duration::from_secs(timeout_secs)) {
        Ok(output) => Run { ok: output.status.success(), stdout: output.stdout, stderr: output.stderr },
        Err(_) => Run { ok: false, stdout: Vec::new(), stderr: Vec::new() },
    }
}

fn npm_error(run: &Run) -> String {
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stdout = stdout.trim();
    let parsed: Value = serde_json::from_str(if stdout.is_empty() { "null" } else { stdout }).unwrap_or(Value::Null);
    let error = parsed.get("error");
    let summary = error.and_then(|error| error.get("summary")).and_then(Value::as_str).filter(|summary| !summary.is_empty());
    let text = match summary {
        Some(summary) => {
            let code = error.and_then(|error| error.get("code")).and_then(Value::as_str).map(|code| format!("{code} ")).unwrap_or_default();
            format!("{code}{summary}")
        }
        None => {
            let prefix = regex::Regex::new(r"^npm (ERR!|error) ?").expect("valid regex");
            String::from_utf8_lossy(&run.stderr)
                .split('\n')
                .map(|line| prefix.replace(line, "").trim().to_string())
                .find(|line| !line.is_empty())
                .unwrap_or_else(|| "npm exited with an error".to_string())
        }
    };
    shown(&text, 300)
}

fn default_http_origin(work: &Path) -> Option<String> {
    let run = npm(work, &["config", "get", "registry", "--workspaces=false"], 30);
    if !run.ok {
        return None;
    }
    let url = reqwest::Url::parse(String::from_utf8_lossy(&run.stdout).trim()).ok()?;
    (url.scheme() == "http").then(|| url.origin().ascii_serialization())
}

fn registry_override(display: &str, registry: Option<&str>, work: &Path) -> Result<Option<String>, Failure> {
    let Some(registry) = registry else { return Ok(None) };
    let url = reqwest::Url::parse(registry).ok().filter(|url| http_url(registry) && url.username().is_empty() && url.password().is_none());
    let Some(url) = url else {
        return Err((format!("\"{}\" was not fetched: the npm registry set for it is not a valid address.", shown(display, 120)), "error_validation"));
    };
    if url.scheme() != "http" {
        return Ok(None);
    }
    let origin = url.origin().ascii_serialization();
    let default = default_http_origin(work);
    if default.as_deref() != Some(origin.as_str()) {
        return Err((format!(
            "\"{}\" was not fetched: its npm registry, {origin}, is unencrypted and isn't your default npm registry, so npm could send your saved registry token to it in the clear. It works once the registry uses https (for a marketplace plugin, the marketplace's owner sets it) or is your default npm registry (npm config set registry <url>).",
            shown(display, 120)
        ), "error_policy"));
    }
    Ok(default)
}

fn registry_args(registry: Option<&str>, package: Option<&str>) -> Vec<String> {
    let Some(registry) = registry.filter(|registry| !registry.is_empty()) else { return Vec::new() };
    let mut args = vec!["--registry".to_string(), registry.to_string()];
    if let Some((scope, _)) = package.filter(|package| package.starts_with('@') && npm_name(package)).and_then(|package| package.split_once('/')) {
        args.push(format!("--{scope}:registry={registry}"));
    }
    args
}

pub(crate) fn link_refusal(url: &str, default_http: Option<&str>) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    let parsed = reqwest::Url::parse(url).ok().filter(|_| lower.starts_with("http://") || lower.starts_with("https://"));
    let Some(parsed) = parsed else { return Some("is not an http or https link".into()) };
    if url.chars().any(|c| c.is_whitespace() || c == '#' || c == '\\' || (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Some("contains a \"#\", whitespace, a backslash or a control character".into());
    }
    let mut host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    let gitlab_api = host == "gitlab.com" && parsed.path().starts_with("/api/v4/") && parsed.path().contains("/-/");
    if ["github.com", "gist.github.com", "gitlab.com", "bitbucket.org", "git.sr.ht"].contains(&host.as_str()) && !gitlab_api {
        return Some("is on GitHub, GitLab, Bitbucket or SourceHut, where npm may fetch it as a git repository and run its setup script".into());
    }
    if parsed.path().starts_with("//") {
        return Some("starts its path with \"//\"".into());
    }
    if parsed.scheme() == "http" && default_http != Some(parsed.origin().ascii_serialization().as_str()) {
        return Some("is an unencrypted http link on a host other than your npm registry, so npm could send your saved registry token to it in the clear".into());
    }
    None
}

fn tarball_refusal(url: &str, registry: Option<&str>, default_http: Option<&str>) -> Option<(String, bool)> {
    if let Some(reason) = link_refusal(url, default_http) {
        return Some((reason, false));
    }
    let registry = registry?;
    let path = reqwest::Url::parse(url).ok()?.path().to_string();
    let reason = match reqwest::Url::parse(registry).and_then(|base| base.join(&path)) {
        Ok(moved) => link_refusal(moved.as_str(), default_http),
        Err(_) => Some("is not an http or https link".into()),
    };
    reason.map(|reason| (reason, true))
}

struct Listed {
    version: String,
    name: Option<String>,
    tarball: Option<String>,
    integrity: Option<String>,
    shasum: Option<String>,
    latest: Option<String>,
}

fn listed(stdout: &[u8]) -> Vec<Listed> {
    let text = String::from_utf8_lossy(stdout);
    let text = text.trim();
    let items = match serde_json::from_str(if text.is_empty() { "null" } else { text }).unwrap_or(Value::Null) {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        other => vec![other],
    };
    items.iter().filter_map(|item| {
        let item = item.as_object()?;
        let text = |key: &str| item.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Listed {
            version: text("version")?,
            name: text("name"),
            tarball: text("dist.tarball"),
            integrity: text("dist.integrity"),
            shasum: text("dist.shasum"),
            latest: text("dist-tags.latest"),
        })
    }).collect()
}

fn pick<'a>(versions: &'a [Listed], spec: Option<&str>) -> Option<&'a Listed> {
    let first = versions.first()?;
    if versions.len() == 1 {
        return Some(first);
    }
    let latest = first.latest.as_deref().filter(|latest| spec.is_some() && versions.iter().any(|listed| listed.version == *latest));
    let chosen = match latest {
        Some(latest) => latest.to_string(),
        None => {
            let mut best: Option<(Version, &str)> = None;
            for listed in versions {
                let Some(version) = parse_version(&listed.version) else { continue };
                if best.as_ref().is_none_or(|(top, _)| precedence(top, &version) == Ordering::Less) {
                    best = Some((version, listed.version.as_str()));
                }
            }
            best.map_or_else(|| versions.last().map(|listed| listed.version.clone()).unwrap_or_default(), |(_, version)| version.to_string())
        }
    };
    versions.iter().find(|listed| listed.version == chosen)
}

struct Resolution {
    name: String,
    version: String,
    tarball: String,
    integrity: Option<String>,
    shasum: Option<String>,
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch, Failure> {
        use crate::platform::DirBuilderExt;
        let parent = plugin_market::plugins_dir().join("cache");
        let path = parent.join(format!(".npm-scratch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&parent)
            .and_then(|()| std::fs::DirBuilder::new().mode(0o700).create(&path))
            .map_err(|error| failed(error.to_string()))?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn resolve(package: &str, spec: Option<&str>, registry: Option<&str>, work: &Path) -> Result<Resolution, Failure> {
    let selector = format!("{package}@{}", spec.unwrap_or("latest"));
    if !npm_name(package) {
        return Err(failed(format!(
            "\"{}\" was not fetched: it is not a valid npm package name. Valid names look like \"my-plugin\" or \"@scope/my-plugin\".",
            shown(package, 120)
        )));
    }
    if let Some(spec) = spec.filter(|spec| !version_spec(spec)) {
        return Err(failed(format!("{package} was not resolved: \"{}\" is not a version, a semver range or a dist-tag", shown(spec, 120))));
    }
    registry_override(package, registry, work)?;
    let overrides = registry_args(registry, Some(package));
    let mut args = vec!["view", "--json"];
    args.extend(overrides.iter().map(String::as_str));
    args.push("--");
    args.push(&selector);
    args.extend(VIEW_FIELDS);
    let run = npm(work, &args, 60);
    if !run.ok {
        return Err(failed(format!("Could not resolve {selector} from the npm registry: {}", npm_error(&run))));
    }
    let versions = listed(&run.stdout);
    let Some(chosen) = pick(&versions, spec) else {
        return Err(failed(format!("Could not resolve {selector} from the npm registry: no version matches")));
    };
    let Some(tarball) = chosen.tarball.clone() else {
        return Err(failed(format!("Could not resolve {selector} from the npm registry: the registry did not report a tarball URL")));
    };
    Ok(Resolution {
        name: chosen.name.clone().unwrap_or_else(|| package.to_string()),
        version: chosen.version.clone(),
        tarball,
        integrity: chosen.integrity.clone(),
        shasum: chosen.shasum.clone(),
    })
}

pub(crate) fn versions(package: &str, registry: Option<&str>, work: &Path) -> Result<Vec<String>, Failure> {
    if !npm_name(package) {
        return Err(failed(format!(
            "\"{}\" was not fetched: it is not a valid npm package name. Valid names look like \"my-plugin\" or \"@scope/my-plugin\".",
            shown(package, 120)
        )));
    }
    registry_override(package, registry, work)?;
    let overrides = registry_args(registry, Some(package));
    let mut args = vec!["view", "--json"];
    args.extend(overrides.iter().map(String::as_str));
    args.extend(["--", package, "versions"]);
    let run = npm(work, &args, 60);
    if !run.ok {
        return Err(failed(format!("Could not list the versions of {package} on the npm registry: {}", npm_error(&run))));
    }
    let text = String::from_utf8_lossy(&run.stdout);
    let text = text.trim();
    Ok(match serde_json::from_str(if text.is_empty() { "null" } else { text }).unwrap_or(Value::Null) {
        Value::Array(items) => items.into_iter().filter_map(|item| item.as_str().map(str::to_string)).collect(),
        Value::String(version) => vec![version],
        _ => Vec::new(),
    })
}

fn integrity_matches(bytes: &[u8], integrity: &str) -> bool {
    use base64::Engine;
    let parts: Vec<&str> = integrity.split_whitespace().filter(|part| part.contains('-')).collect();
    let Some(algorithm) = ["sha512", "sha384", "sha256", "sha1"].into_iter()
        .find(|algorithm| parts.iter().any(|part| part.split('-').next() == Some(*algorithm)))
    else {
        return false;
    };
    let digest = match algorithm {
        "sha512" => ring::digest::digest(&ring::digest::SHA512, bytes),
        "sha384" => ring::digest::digest(&ring::digest::SHA384, bytes),
        "sha256" => ring::digest::digest(&ring::digest::SHA256, bytes),
        _ => ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, bytes),
    };
    let expected = format!("{algorithm}-{}", base64::engine::general_purpose::STANDARD.encode(digest.as_ref()));
    parts.contains(&expected.as_str())
}

fn pack(link: &str, display: &str, registry: Option<&str>, work: &Path, refusal: impl Fn(&str, bool) -> String) -> Result<Vec<u8>, Failure> {
    let default_http = match registry_override(display, registry, work)? {
        Some(origin) => Some(origin),
        None if link.to_ascii_lowercase().starts_with("http:") => default_http_origin(work),
        None => None,
    };
    if let Some((reason, moved)) = tarball_refusal(link, registry, default_http.as_deref()) {
        return Err((refusal(&reason, moved), "error_policy"));
    }
    let overrides = registry_args(registry, None);
    let mut args = vec!["pack", "--ignore-scripts", "--loglevel=error"];
    args.extend(overrides.iter().map(String::as_str));
    args.push("--");
    args.push(link);
    let run = npm(work, &args, 300);
    if !run.ok {
        return Err(failed(format!("Could not download {display} from the npm registry: {}", npm_error(&run))));
    }
    let tarball = std::fs::read_dir(work).map_err(|error| failed(error.to_string()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .find(|name| name.ends_with(".tgz"));
    let Some(tarball) = tarball else {
        return Err(failed(format!("Could not download {display}: npm pack finished without writing a tarball")));
    };
    let mut bytes = Vec::new();
    std::fs::File::open(work.join(tarball))
        .and_then(|file| file.take(PACKED_LIMIT as u64 + 1).read_to_end(&mut bytes))
        .map_err(|error| failed(error.to_string()))?;
    if bytes.len() > PACKED_LIMIT {
        return Err(failed(format!("{display} is larger than {} MB and was not installed", PACKED_LIMIT / MIB)));
    }
    Ok(bytes)
}

fn download(resolution: &Resolution, registry: Option<&str>, work: &Path) -> Result<Vec<u8>, Failure> {
    let display = format!("{}@{}", resolution.name, resolution.version);
    let bytes = pack(&resolution.tarball, &display, registry, work, |reason, moved| {
        let why = if moved {
            format!("npm may move this package's download address onto the npm registry the marketplace sets, and there it {reason}. The marketplace's owner can fix that.")
        } else {
            format!("its registry lists a download address that {reason}. The package's publisher can fix that.")
        };
        format!("\"{}\" was not installed: {why}", shown(&display, 120))
    })?;
    verify(&bytes, resolution)?;
    Ok(bytes)
}

fn verify(bytes: &[u8], resolution: &Resolution) -> Result<(), Failure> {
    let display = format!("{}@{}", resolution.name, resolution.version);
    let mismatch = |what: String| failed(format!("{display} was not installed: the downloaded tarball does not match the {what} the registry reported"));
    if let Some(integrity) = resolution.integrity.as_deref().filter(|integrity| !integrity.is_empty()) {
        return if integrity_matches(bytes, integrity) { Ok(()) } else { Err(mismatch(format!("integrity ({})", shown(integrity, 120)))) };
    }
    if let Some(shasum) = resolution.shasum.as_deref().filter(|shasum| !shasum.is_empty()) {
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, bytes);
        let actual: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
        return if actual == shasum.to_lowercase() { Ok(()) } else { Err(mismatch("shasum".into())) };
    }
    crate::skills::debug_log_at("WARN", &format!("npm: no integrity reported for {display}; installing the packed tarball unverified"));
    Ok(())
}

const MIB: usize = 1_048_576;
pub(crate) const PACKED_LIMIT: usize = 256 * MIB;
const UNPACKED_LIMIT: usize = 512 * MIB;
const ENTRY_LIMIT: usize = 256 * MIB;
const ENTRIES_LIMIT: usize = 100_000;

fn refused(reason: String) -> Failure {
    failed(format!("The npm package was not installed: {reason}"))
}

fn field_text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn field_number(bytes: &[u8]) -> i128 {
    if bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
        return bytes[1..].iter().fold(0i128, |total, byte| total.saturating_mul(256).saturating_add(*byte as i128));
    }
    let text = field_text(bytes);
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let value = digits.bytes().take_while(|byte| (b'0'..=b'7').contains(byte))
        .fold(0i128, |total, byte| total.saturating_mul(8).saturating_add((byte - b'0') as i128));
    if negative { -value } else { value }
}

fn pax_records(data: &[u8]) -> Vec<(String, String)> {
    let mut records = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let Some(space) = data[at..].iter().position(|byte| *byte == b' ').map(|offset| at + offset) else { break };
        let digits = String::from_utf8_lossy(&data[at..space]);
        let digits = digits.trim_start();
        let length: usize = digits.bytes().take_while(u8::is_ascii_digit).fold(0usize, |total, byte| total.saturating_mul(10).saturating_add((byte - b'0') as usize));
        if length == 0 {
            break;
        }
        let end = at.saturating_add(length).saturating_sub(1).min(data.len());
        let record = String::from_utf8_lossy(data.get(space + 1..end).unwrap_or_default());
        if let Some(equals) = record.find('=').filter(|equals| *equals > 0) {
            records.push((record[..equals].to_string(), record[equals + 1..].to_string()));
        }
        at = at.saturating_add(length);
    }
    records
}

fn stays_inside(path: &str) -> bool {
    let dot_dot = regex::Regex::new(r"(?:^|[\\/])\.\.(?:[\\/]|$)").expect("valid regex");
    let spaced = regex::Regex::new(r"^\.\. [ .]*$").expect("valid regex");
    !dot_dot.is_match(path) && !path.split(['/', '\\']).any(|part| spaced.is_match(part)) && !path.starts_with('/')
}

fn package_relative(path: &str) -> Option<String> {
    let path = path.strip_prefix("./").unwrap_or(path);
    let slash = path.find('/')?;
    let rest = path[slash + 1..].trim_end_matches('/');
    (!rest.is_empty()).then(|| rest.to_string())
}

enum Entry<'a> {
    Directory(String),
    File(String, &'a [u8], i128),
}

fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut tar = Vec::new();
    match flate2::read::MultiGzDecoder::new(bytes).take(UNPACKED_LIMIT as u64 + 1).read_to_end(&mut tar) {
        Ok(_) if tar.len() > UNPACKED_LIMIT => {
            Err(failed(format!("The npm package unpacks to more than {} MB and was not installed", UNPACKED_LIMIT / MIB)))
        }
        Ok(_) => Ok(tar),
        Err(_) => Err(failed("The npm package tarball is not valid gzip data and was not installed".into())),
    }
}

fn tar_entries(tar: &[u8]) -> Result<Vec<Entry<'_>>, Failure> {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut pax_path: Option<String> = None;
    let mut long_name: Option<String> = None;
    let mut at = 0usize;
    while at + 512 <= tar.len() {
        let header = &tar[at..at + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let sum: i128 = header.iter().enumerate().map(|(index, byte)| if (148..156).contains(&index) { 32 } else { *byte as i128 }).sum();
        if sum != field_number(&header[148..156]) {
            return Err(refused("a header checksum does not match (corrupt tarball)".into()));
        }
        let name = field_text(&header[..100]);
        let size = field_number(&header[124..136]);
        if size < 0 {
            return Err(refused("an entry declares a negative size (corrupt tarball)".into()));
        }
        if size > ENTRY_LIMIT as i128 {
            return Err(refused(format!("an entry is larger than {} MB ({})", ENTRY_LIMIT / MIB, shown(&name, 120))));
        }
        let size = size as usize;
        let data_at = at + 512;
        if data_at + size > tar.len() {
            return Err(refused("an entry runs past the end of the archive (truncated tarball)".into()));
        }
        let data = &tar[data_at..data_at + size];
        at = data_at + size.div_ceil(512) * 512;
        let kind = match header[156] {
            0 => '0',
            byte => byte as char,
        };
        let named = pax_path.clone().or_else(|| long_name.clone());
        match kind {
            'x' => {
                if let Some((_, path)) = pax_records(data).into_iter().rev().find(|(key, _)| key == "path") {
                    pax_path = Some(path);
                }
                continue;
            }
            'L' => {
                long_name = Some(field_text(data));
                continue;
            }
            'g' | 'K' => continue,
            '1' | '2' => {
                let link = if kind == '1' { "hard link" } else { "symbolic link" };
                return Err(refused(format!(
                    "it contains a {link} ({}); links are not allowed in a plugin package",
                    shown(named.as_deref().unwrap_or(&name), 120)
                )));
            }
            '3' | '4' | '6' => return Err(refused("it contains a device or FIFO entry".into())),
            '0' | '7' | '5' => {}
            other => return Err(refused(format!("it contains an entry of unsupported type \"{}\"", shown(&other.to_string(), 4)))),
        }
        let full = named.unwrap_or_else(|| {
            let prefix = if field_text(&header[257..263]).starts_with("ustar") { field_text(&header[345..500]) } else { String::new() };
            if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") }
        });
        pax_path = None;
        long_name = None;
        let Some(relative) = package_relative(&full) else { continue };
        if !stays_inside(&relative) || relative.contains('\\') {
            return Err(refused(format!("it contains an entry outside the package folder ({})", shown(&full, 120))));
        }
        if entries.len() >= ENTRIES_LIMIT {
            return Err(refused(format!("it contains more than {ENTRIES_LIMIT} entries")));
        }
        if !seen.insert(relative.clone()) {
            return Err(refused(format!("it contains the same path twice ({})", shown(&full, 120))));
        }
        entries.push(if kind == '5' { Entry::Directory(relative) } else { Entry::File(relative, data, field_number(&header[100..108])) });
    }
    if !entries.iter().any(|entry| matches!(entry, Entry::File(..))) {
        return Err(refused("it contains no files".into()));
    }
    Ok(entries)
}

pub(crate) fn unpack(bytes: &[u8], target: &Path) -> Result<Vec<String>, Failure> {
    use std::io::Write;
    let tar = gunzip(bytes)?;
    let entries = tar_entries(&tar)?;
    let io = |error: std::io::Error| failed(error.to_string());
    std::fs::create_dir_all(target).map_err(io)?;
    let mut written = Vec::new();
    for entry in entries {
        match entry {
            Entry::Directory(path) => std::fs::create_dir_all(target.join(path)).map_err(io)?,
            Entry::File(path, data, mode) => {
                let file_path = target.join(&path);
                if let Some(parent) = file_path.parent() {
                    std::fs::create_dir_all(parent).map_err(io)?;
                }
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&file_path).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        refused(format!("two entries name the same file on this filesystem ({})", shown(&path, 120)))
                    } else {
                        failed(error.to_string())
                    }
                })?;
                file.write_all(data).map_err(io)?;
                #[cfg(unix)]
                if mode & 0o111 != 0 {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = file.set_permissions(std::fs::Permissions::from_mode((mode & 0o755) as u32));
                }
                written.push(path);
            }
        }
    }
    crate::skills::debug_log_at("DEBUG", &format!("Unpacked npm tarball to {}: {} files", target.display(), written.len()));
    Ok(written)
}

fn redacted_link(link: &str) -> String {
    match reqwest::Url::parse(link) {
        Ok(mut url) if url.has_host() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string().trim_end_matches('/').to_string()
        }
        _ => "[redacted]".to_string(),
    }
}

fn split_package_spec(package: &str) -> Option<(&str, &str)> {
    let at = package.get(1..)?.find('@')? + 1;
    let (name, version) = (&package[..at], &package[at + 1..]);
    (npm_name(name) && version_spec(version)).then_some((name, version))
}

pub(crate) fn fetch_source(package: &str, version: Option<&str>, registry: Option<&str>, target: &Path, work: &Path) -> Result<(), Failure> {
    std::fs::create_dir_all(work).map_err(|error| failed(error.to_string()))?;
    if !npm_name(package) {
        if version.is_none() {
            if let Some((name, version)) = split_package_spec(package) {
                return fetch_source(name, Some(version), registry, target, work);
            }
        }
        return fetch_link(package, version, registry, target, work);
    }
    let resolution = resolve(package, version, registry, work)?;
    crate::skills::debug_log_at("DEBUG", &format!(
        "npm: {package}@{} resolved to {}@{} from {}",
        version.unwrap_or("latest"),
        resolution.name,
        resolution.version,
        redacted_link(&resolution.tarball)
    ));
    let bytes = download(&resolution, registry, work)?;
    unpack(&bytes, target)?;
    Ok(())
}

fn fetch_link(package: &str, version: Option<&str>, registry: Option<&str>, target: &Path, work: &Path) -> Result<(), Failure> {
    let link = match version {
        Some(version) if !version.is_empty() => format!("{package}@{version}"),
        _ => package.to_string(),
    };
    let bytes = pack(&link, &link, registry, work, |reason, moved| {
        let why = if moved {
            format!("npm may move this link onto the npm registry the marketplace sets, and there it {reason}. The marketplace's owner can fix that.")
        } else {
            format!("it {reason}. An npm plugin source must name a registry package (name or name@version) or link to a tarball file. For a plugin in a git repository, use a \"github\", \"url\" or \"git-subdir\" source.")
        };
        format!("\"{}\" was not installed: {why}", shown(&link, 120))
    })?;
    unpack(&bytes, target)?;
    Ok(())
}

fn check_package(root: &Path, resolution: &Resolution) -> Result<(), Failure> {
    let manifest: Value = std::fs::read_to_string(root.join("package.json")).ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let name = manifest.get("name").and_then(Value::as_str);
    let version = manifest.get("version").and_then(Value::as_str);
    if name == Some(resolution.name.as_str()) && version == Some(resolution.version.as_str()) {
        return Ok(());
    }
    let calls = format!("{}@{}", name.unwrap_or("(no name)"), version.unwrap_or("(no version)"));
    Err(failed(format!("{}@{} was not installed: the downloaded package calls itself {}", resolution.name, resolution.version, shown(&calls, 120))))
}

fn package_folder(package: &str) -> String {
    let mut out = String::with_capacity(package.len());
    for c in package.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            out.push(c);
        } else if (c as u32) <= 0xff {
            out.push_str(&format!("_{:02x}", c as u32));
        } else {
            out.push_str(&format!("__{:x}_", c as u32));
        }
    }
    out
}

fn version_folder(version: &str) -> String {
    let mut out = String::with_capacity(version.len());
    for c in version.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    if out == "." || out == ".." { "-".to_string() } else { out }
}

fn cache_path(package: &str, version: &str) -> PathBuf {
    plugin_market::plugins_dir().join("cache").join(MARKET).join(package_folder(package)).join(version_folder(version))
}

fn fetch(package: &str, spec: Option<&str>, registry: Option<&str>) -> Result<(Resolution, CacheCopy, Option<plugin_market::compatible::Older>), Failure> {
    let work = Scratch::new()?;
    // The range the refused newest copy stated, for the older-version note.
    let missed = std::cell::RefCell::new(None);
    let attempt = |spec: Option<&str>| -> Result<_,Failure> {
    let resolution = resolve(package, spec, registry, &work.0)?;
    if resolution.name != package {
        return Err(failed(format!("{package} was not installed: the registry answered with a different package name ({})", shown(&resolution.name, 120))));
    }
    let bytes = download(&resolution, registry, &work.0)?;
    let mut cache = CacheCopy::at(cache_path(package, &resolution.version)).map_err(failed)?;
    let staged = cache.stage().map_err(failed)?;
    let unpacked = unpack(&bytes, &staged).map(|_| ()).and_then(|()| check_package(&staged, &resolution));
    if let Err((message, code)) = unpacked {
        return Err((cache.abort(message), code));
    }
    if let Some((message,code)) = plugin_market::compatible::npm_refusal(package,&staged) {
        missed.replace(plugin_market::compatible::npm_range_text(&staged));
        return Err((cache.abort(message),code));
    }
    Ok((resolution, cache))
    };
    match attempt(spec) {
        Err(failure) if failure.1 == "engine_range" => {
            let original = resolve(package,spec,registry,&work.0)?;
            let range = missed.take().unwrap_or_default();
            for version in plugin_market::compatible::older_npm(package,spec,registry,&work.0,&original.version) {
                if let Ok((resolution, cache)) = attempt(Some(&version)) {
                    let older = plugin_market::compatible::Older { version: resolution.version.clone(), rejected: Some(original.version.clone()), range };
                    return Ok((resolution, cache, Some(older)));
                }
            }
            Err(failure)
        }
        result => result.map(|(resolution, cache)| (resolution, cache, None)),
    }
}

fn set_or_remove(record: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    match value {
        Some(value) => {
            record.insert(key.to_string(), json!(value));
        }
        None => {
            record.shift_remove(key);
        }
    }
}

pub(crate) fn install(spec: &Spec, scope: &str) -> Result<(String, String), Failure> {
    let id = spec.id();
    let cwd = plugin_market::cwd();
    let project = plugin_market::project_path(scope, &cwd);
    let io = |error: std::io::Error| (error.to_string(), "install_failed");
    let (before, mut installed) = plugin_market::load_installed_state().map_err(io)?;
    let mut records = installed.get(&id).and_then(Value::as_array).cloned().unwrap_or_default();
    let position = records.iter().position(|record| plugin_market::record_matches(record, scope, project.as_deref()));
    if let (None, Some(position)) = (&spec.version, position) {
        let promoted = records[position].get("auto").and_then(Value::as_bool) == Some(true);
        if promoted {
            if let Some(record) = records[position].as_object_mut() {
                record.shift_remove("auto");
            }
            installed.insert(id.clone(), Value::Array(records));
            plugin_market::commit(&[plugin_market::stage_installed_from(&installed, None, &before).map_err(io)?]).map_err(io)?;
        }
        let marked = if promoted { " \u{2014} marked as manually installed" } else { "" };
        let message = format!("Plugin \"{id}\" is already installed (scope: {scope}){marked}");
        return Ok((id, message));
    }
    let (resolution, mut cache, older) = match fetch(&spec.package, spec.version.as_deref(), None) {
        Ok(fetched) => fetched,
        Err(failure) => {
            plugin_market::settle_failed_fetch(scope);
            return Err(failure);
        }
    };
    let now = plugin_market::now_iso();
    let mut record = Map::new();
    record.insert("scope".into(), json!(scope));
    record.insert("installPath".into(), json!(cache.path.display().to_string()));
    record.insert("version".into(), json!(resolution.version));
    record.insert("installedAt".into(), json!(now));
    record.insert("lastUpdated".into(), json!(now));
    let kept_project = position.and_then(|position| records[position].get("projectPath").cloned()).or_else(|| project.map(Value::String));
    if let Some(project) = kept_project {
        record.insert("projectPath".into(), project);
    }
    set_or_remove(&mut record, "npmVersionSpec", spec.version.as_deref());
    set_or_remove(&mut record, "npmResolved", Some(resolution.tarball.as_str()));
    set_or_remove(&mut record, "npmIntegrity", resolution.integrity.as_deref());
    set_or_remove(&mut record, "npmRegistry", None);
    plugin_market::install_join::installed_here(&id, &Value::Object(record.clone()));
    let index = match position {
        Some(position) => {
            records[position] = Value::Object(record);
            position
        }
        None => {
            records.push(Value::Object(record));
            records.len() - 1
        }
    };
    installed.insert(id.clone(), Value::Array(records));
    let publication = (|| -> Result<(), String> {
        cache.publish()?;
        let settings = plugin_market::stage_enabled(scope, &cwd, |table| {
            table.insert(id.clone(), Value::Bool(true));
        }).map_err(|error| error.to_string())?;
        let registry = plugin_market::stage_installed_from(&installed, Some((&id, index)), &before).map_err(|error| error.to_string())?;
        plugin_market::commit(&[settings, registry]).map_err(|error| error.to_string())
    })();
    if let Err(message) = publication {
        let message = cache.abort(message);
        plugin_market::settle_failed_fetch(scope);
        return Err((message, "install_failed"));
    }
    plugin_market::lease_in_use(&cache.path);
    if let Err(error) = cache.settle() {
        eprintln!("Warning: {error}");
    }
    let message = match older {
        Some(older) => format!("Successfully installed plugin: {id} (scope: {scope}). {}.", plugin_market::compatible::older_note(&older, None)),
        None => format!("Successfully installed plugin: {id} (scope: {scope})"),
    };
    Ok((id, message))
}

pub(crate) struct Updated {
    pub(crate) outcome: &'static str,
    pub(crate) message: String,
    pub(crate) scope: String,
    pub(crate) old: Option<String>,
    pub(crate) new: String,
}

fn default_scope(records: &[Value], cwd: &Path) -> String {
    fn scope(record: &Value) -> Option<&str> {
        record.get("scope").and_then(Value::as_str)
    }
    let here = cwd.to_string_lossy();
    let relevant: Vec<&Value> = records.iter()
        .filter(|record| matches!(scope(record), Some("user" | "managed"))
            || record.get("projectPath").and_then(Value::as_str) == Some(&*here))
        .collect();
    let pool: Vec<&Value> = if relevant.is_empty() { records.iter().collect() } else { relevant };
    ["local", "project", "user"].into_iter()
        .find(|wanted| pool.iter().any(|record| scope(record) == Some(*wanted)))
        .unwrap_or("managed")
        .to_string()
}

pub(crate) fn update(id: &str, scope: Option<&str>) -> Result<Updated, Failure> {
    let name = id.rsplit_once('@').map_or(id, |(name, _)| name);
    let cwd = plugin_market::cwd();
    let io = |error: std::io::Error| (error.to_string(), "update_failed");
    let (before, mut installed) = plugin_market::load_installed_state().map_err(io)?;
    let mut records = installed.get(id).and_then(Value::as_array).cloned().unwrap_or_default();
    if records.is_empty() {
        return Err((format!("Plugin \"{name}\" is not installed"), "not_installed"));
    }
    let scope = scope.map_or_else(|| default_scope(&records, &cwd), str::to_string);
    let project = matches!(scope.as_str(), "project" | "local").then(|| cwd.to_string_lossy().into_owned());
    let at_scope = |record: &Value| record.get("scope").and_then(Value::as_str) == Some(scope.as_str());
    let position = records.iter()
        .position(|record| at_scope(record) && (project.is_none() || record.get("projectPath").and_then(Value::as_str) == project.as_deref()))
        .or_else(|| records.iter().position(at_scope));
    let Some(position) = position else {
        let shown_scope = project.as_ref().map_or_else(|| scope.clone(), |project| format!("{scope} ({project})"));
        return Err((format!("Plugin \"{name}\" is not installed at scope {shown_scope}"), "not_installed_at_scope"));
    };
    if scope == "managed" {
        return Err((format!("Plugin \"{name}\" is installed by managed settings and is not updated here"), "not_installed_at_scope"));
    }
    let record = records[position].clone();
    let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_string);
    let old = text("version");
    let spec = text("npmVersionSpec");
    let registry = text("npmRegistry");
    let old_path = text("installPath");
    let tracking = spec.as_ref().map(|spec| format!(" (tracking {spec})")).unwrap_or_default();
    let latest = {
        let work = Scratch::new()?;
        resolve(name, spec.as_deref(), registry.as_deref(), &work.0)?.version
    };
    if old.as_deref() == Some(latest.as_str()) || old_path.as_deref() == Some(cache_path(name, &latest).display().to_string().as_str()) {
        return Ok(Updated { outcome: "up_to_date", message: format!("{name} is already at the latest version{tracking} ({latest})."), scope, old, new: latest });
    }
    let (resolution, mut cache, _) = fetch(name, Some(latest.as_str()), registry.as_deref())?;
    let new = resolution.version.clone();
    let new_path = cache.path.display().to_string();
    let mut updated = record.as_object().cloned().unwrap_or_default();
    updated.insert("installPath".into(), json!(new_path));
    if updated.contains_key("version") {
        updated.insert("version".into(), json!(new));
    }
    updated.shift_remove("resolvedVersion");
    updated.insert("lastUpdated".into(), json!(plugin_market::now_iso()));
    updated.shift_remove("gitCommitSha");
    set_or_remove(&mut updated, "npmVersionSpec", spec.as_deref());
    set_or_remove(&mut updated, "npmResolved", Some(resolution.tarball.as_str()));
    set_or_remove(&mut updated, "npmIntegrity", resolution.integrity.as_deref());
    set_or_remove(&mut updated, "npmRegistry", registry.as_deref());
    updated.shift_remove("sourceCommand");
    records[position] = Value::Object(updated);
    installed.insert(id.to_string(), Value::Array(records));
    let publication = (|| -> Result<(), String> {
        cache.publish()?;
        let staged = plugin_market::stage_installed_from(&installed, None, &before).map_err(|error| error.to_string())?;
        plugin_market::commit(&[staged]).map_err(|error| error.to_string())
    })();
    if let Err(message) = publication {
        return Err((cache.abort(message), "update_failed"));
    }
    plugin_market::lease_in_use(&cache.path);
    if let Err(error) = cache.settle() {
        eprintln!("Warning: {error}");
    }
    if let Some(old_path) = old_path.filter(|path| *path != new_path) {
        plugin_market::mark_orphaned(&old_path, &installed);
    }
    let from = old.as_deref().filter(|version| !version.is_empty()).unwrap_or("unknown");
    let shown_scope = text("projectPath").map_or_else(|| scope.clone(), |project| format!("{scope} ({project})"));
    let message = format!("Plugin \"{name}\" updated from {from} to {new}{tracking} for scope {shown_scope}. Restart to apply changes.");
    Ok(Updated { outcome: "updated", message, scope, old, new })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_install_specs() {
        let parsed = spec("@scope/name@1.2.3@npm").unwrap();
        assert_eq!((parsed.package.as_str(), parsed.version.as_deref()), ("@scope/name", Some("1.2.3")));
        assert!(spec("name@NPM").is_some_and(|parsed| parsed.version.is_none()));
        assert!(spec("Name@npm").is_none());
        assert!(spec("name@@npm").is_none());
        assert_eq!(plugin_id("@scope/name@1.2.3@npm").as_deref(), Some("@scope/name@npm"));
    }

    #[test]
    fn checks_version_specs() {
        for good in ["1.2.3", "latest", "^1.2.0", "~1.2", ">= 1.0.0 < 2", "1.x || 3", "1.0.0 - 2.0.0", "*", "beta"] {
            assert!(version_spec(good), "{good}");
        }
        for bad in ["pkg.tgz", "<", "^", "1.2.3 ~", "a b"] {
            assert!(!version_spec(bad), "{bad}");
        }
    }

    #[test]
    fn picks_latest_then_highest() {
        let listed = |version: &str, latest: Option<&str>| Listed { version: version.into(), name: None, tarball: None, integrity: None, shasum: None, latest: latest.map(str::to_string) };
        let versions = [listed("1.0.0", Some("1.1.0")), listed("1.1.0", Some("1.1.0")), listed("1.2.0-rc.1", Some("1.1.0"))];
        assert_eq!(pick(&versions, Some("^1")).unwrap().version, "1.1.0");
        let versions = [listed("1.0.0", None), listed("1.10.0", None), listed("1.9.0", None)];
        assert_eq!(pick(&versions, Some("^1")).unwrap().version, "1.10.0");
    }

    #[test]
    fn a_source_naming_no_registry_package_must_link_a_tarball() {
        let work = std::env::temp_dir().join(format!("npm-link-{}", uuid::Uuid::new_v4()));
        let refusal = fetch_source("github:owner/repo", None, None, &work.join("out"), &work).err().unwrap();
        let _ = std::fs::remove_dir_all(&work);
        assert_eq!(refusal, (
            "\"github:owner/repo\" was not installed: it is not an http or https link. An npm plugin source must name a registry package (name or name@version) or link to a tarball file. For a plugin in a git repository, use a \"github\", \"url\" or \"git-subdir\" source.".to_string(),
            "error_policy",
        ));
    }

    #[test]
    fn names_cache_folders() {
        assert_eq!(package_folder("@scope/my.plugin"), "_40scope_2fmy_2eplugin");
        assert_eq!(version_folder("1.0.0+build/1"), "1.0.0-build-1");
    }

    #[test]
    fn verifies_the_strongest_integrity() {
        use base64::Engine;
        let digest = ring::digest::digest(&ring::digest::SHA512, b"x");
        let good = format!("sha512-{}", base64::engine::general_purpose::STANDARD.encode(digest.as_ref()));
        assert!(integrity_matches(b"x", &good));
        assert!(!integrity_matches(b"y", &good));
        assert!(!integrity_matches(b"x", &format!("sha1-AAAA {good}?x")));
    }

    #[test]
    fn refuses_unsafe_download_links() {
        assert!(link_refusal("http://127.0.0.1:4873/p/-/p-1.0.0.tgz", Some("http://127.0.0.1:4873")).is_none());
        assert!(link_refusal("http://other.example/p.tgz", Some("http://127.0.0.1:4873")).is_some());
        assert!(link_refusal("https://github.com/o/r/archive.tgz", None).is_some());
        assert!(link_refusal("https://registry.npmjs.org/p/-/p-1.0.0.tgz#x", None).is_some());
    }
}
