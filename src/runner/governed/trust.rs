use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::api::ca_certs;

pub(in crate::runner) const SYSTEM_ROOTS: [&str; 2] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"];
const OPERATOR_FILE_MAX: u64 = 1_048_576;
const ROOTS_FILE_MAX: u64 = 8_388_608;
pub(in crate::runner) const GIT_READS_ENV_CONFIG: (u64, u64) = (2, 31);
const GITHUB: &str = "github.com";
const SOURCE: &str = "git trust bundle";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) struct Var {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::runner) struct Operator {
    pub certificate_file: Vec<Var>,
    pub skip_verification: Vec<Var>,
}

fn spellings(env: &[(String, String)], name: &str, windows: bool) -> Vec<Var> {
    let mut out = Vec::new();
    for (key, value) in env {
        if key == name {
            out.insert(0, Var { name: key.clone(), value: value.clone() });
        } else if windows && key.to_uppercase() == name {
            out.push(Var { name: key.clone(), value: value.clone() });
        }
    }
    out
}

pub(in crate::runner) fn operator(env: &[(String, String)], windows: bool) -> Operator {
    Operator { certificate_file: spellings(env, "GIT_SSL_CAINFO", windows), skip_verification: spellings(env, "GIT_SSL_NO_VERIFY", windows) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) struct Routing {
    pub governed_hosts: Vec<String>,
    pub mount_base_url: String,
    pub push_base_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) enum Bundle {
    Built { path: PathBuf, left_out: usize, unjudged: usize },
    Unavailable(&'static str),
}

fn reason(reason: &str) -> Option<(&'static str, &'static str)> {
    Some(match reason {
        "file_unreadable" => ("the file the variable names could not be read (missing, not a regular file, or not readable by the runner's account)", "Fix the path or its permissions: git cannot read it either."),
        "file_too_large" => ("the file the variable names is larger than 1 MiB", "Cut it down to your company's own certificate authorities; the runner adds the public ones itself."),
        "file_not_pem" => ("the file the variable names holds no certificate in PEM form", "Put your certificate authorities in it in PEM form: git cannot use it as it is either."),
        "file_other_certificate_kinds" => (
            "the file the variable names holds a TRUSTED CERTIFICATE or X509 CERTIFICATE block, which the certificate file the runner builds cannot carry",
            "Give every certificate authority in it as a plain CERTIFICATE block (openssl x509 without -trustout).",
        ),
        "bundle_write_failed" => (
            "the runner could not finish building the file in the _sessions folder under its --base-dir (a read of the certificate file, the check against Claude Code's deny list, or a write in that folder failed or did not complete)",
            "Check that folder's permissions and free space; if those are in order, run with --log-level debug, which prints the error for a failed deny-list check or a step that did not complete.",
        ),
        "no_system_roots" => (
            "this machine has no usable file of public certificate authorities at a standard Linux location (one the runner can read, holding a certificate that is not on Claude Code's deny list)",
            "On Linux, install or update your distribution's ca-certificates package.",
        ),
        "shared_with_other_sessions" => (
            "this runner runs more than one session at a time (--capacity above 1), and another session's process, which runs under the same account, could rewrite a certificate file the runner builds",
            "Run with --capacity 1, or put the public certificate authorities into your company's file yourself.",
        ),
        _ => return None,
    })
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { one.into() } else { many.into() }
}

fn noun(n: usize, word: &str) -> String {
    plural(n, word, &format!("{word}s"))
}

fn blocks(text: &str) -> Vec<&str> {
    static BLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----").expect("pattern"));
    BLOCK.find_iter(text).map(|m| m.as_str()).collect()
}

fn squeeze(block: &str) -> String {
    block.chars().filter(|c| !c.is_whitespace()).collect()
}

enum FileRead {
    Text(String),
    TooLarge,
    Unreadable,
}

fn read_capped(path: &str, max: u64) -> FileRead {
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path) else { return FileRead::Unreadable };
    let Ok(meta) = file.metadata() else { return FileRead::Unreadable };
    if !meta.is_file() {
        return FileRead::Unreadable;
    }
    if meta.len() > max {
        return FileRead::TooLarge;
    }
    let mut bytes = Vec::new();
    if (&mut file).take(max + 1).read_to_end(&mut bytes).is_err() {
        return FileRead::Unreadable;
    }
    if bytes.len() as u64 > max {
        return FileRead::TooLarge;
    }
    FileRead::Text(String::from_utf8_lossy(&bytes).into_owned())
}

fn deny_checked(text: &str, debug: &mut dyn FnMut(String)) -> Option<(String, Vec<String>)> {
    let filtered = ca_certs::filter(text, SOURCE, &ca_certs::CLI_DENY);
    for line in filtered.log {
        debug(line);
    }
    let kept = filtered.text;
    if kept != text && ca_certs::pem_blocks(&kept).is_empty() {
        return None;
    }
    let unjudged = ca_certs::unjudged_blocks(&kept).into_iter().map(str::to_string).collect();
    Some((kept, unjudged))
}

pub(in crate::runner) fn build(file: &str, path: &Path, roots: &[&str], debug: &mut dyn FnMut(String)) -> Bundle {
    let text = match read_capped(file, OPERATOR_FILE_MAX) {
        FileRead::Text(text) => text,
        FileRead::TooLarge => return Bundle::Unavailable("file_too_large"),
        FileRead::Unreadable => return Bundle::Unavailable("file_unreadable"),
    };
    static OTHER_KIND: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^-----BEGIN [A-Z0-9 ]*CERTIFICATE-----").expect("pattern"));
    if OTHER_KIND.find_iter(&text).any(|m| m.as_str() != "-----BEGIN CERTIFICATE-----") {
        return Bundle::Unavailable("file_other_certificate_kinds");
    }
    let operator_raw = blocks(&text);
    if operator_raw.is_empty() {
        return Bundle::Unavailable("file_not_pem");
    }
    let mut unjudged: Vec<String> = Vec::new();
    let mut system: Option<(String, Vec<String>)> = None;
    for root in roots {
        let FileRead::Text(roots_text) = read_capped(root, ROOTS_FILE_MAX) else { continue };
        if let Some((kept, loose)) = deny_checked(&roots_text, debug).filter(|(kept, _)| !blocks(kept).is_empty()) {
            unjudged.extend(loose);
            system = Some((kept, blocks(&roots_text).into_iter().map(str::to_string).collect()));
            break;
        }
    }
    let Some((kept_roots, raw_roots)) = system else { return Bundle::Unavailable("no_system_roots") };
    let operator_kept = match deny_checked(&text, debug) {
        Some((kept, loose)) => {
            unjudged.extend(loose);
            blocks(&kept).into_iter().map(str::to_string).collect()
        }
        None => Vec::new(),
    };
    let mut have: Vec<String> = blocks(&kept_roots).into_iter().map(str::to_string).collect();
    let mut bundle = if kept_roots.ends_with('\n') { kept_roots.clone() } else { format!("{kept_roots}\n") };
    for block in operator_kept {
        if !have.contains(&block) {
            bundle.push_str(&block);
            bundle.push('\n');
            have.push(block);
        }
    }
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut out| {
            out.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            std::io::Write::write_all(&mut out, bundle.as_bytes())
        });
    if let Err(error) = written {
        debug(format!("[runner:session] governed git: the trust bundle could not be written: {error}"));
        let _ = std::fs::remove_file(path);
        return Bundle::Unavailable("bundle_write_failed");
    }
    let kept: HashSet<String> = have.iter().map(|b| squeeze(b)).collect();
    let offered: HashSet<String> = raw_roots.iter().map(String::as_str).chain(operator_raw).map(squeeze).filter(|b| !kept.contains(b)).collect();
    let in_bundle: HashSet<&str> = blocks(&bundle).into_iter().collect();
    let unjudged: HashSet<String> = unjudged.iter().filter(|b| in_bundle.contains(b.as_str())).map(|b| squeeze(b)).collect();
    if !unjudged.is_empty() {
        debug(format!(
            "[runner:session] governed git: kept {} certificate block(s) in the trust bundle without checking their keys against the deny list, because this runtime could not parse them or read their keys",
            unjudged.len()
        ));
    }
    Bundle::Built { path: path.to_path_buf(), left_out: offered.len(), unjudged: unjudged.len() }
}

#[derive(Clone, Debug)]
pub(in crate::runner) struct Trust {
    pub operator: Operator,
    pub routing: Option<Routing>,
    pub path: PathBuf,
    pub bundle: Bundle,
    pub shared: bool,
    pub any_source_on_mount: bool,
}

impl Trust {
    pub fn new(operator: Operator, routing: Option<Routing>, path: PathBuf, shared: bool) -> Trust {
        Trust { operator, routing, path, bundle: Bundle::Unavailable("variable_unset"), shared, any_source_on_mount: false }
    }

    pub fn build(&mut self, roots: &[&str], debug: &mut dyn FnMut(String)) {
        let file = self.operator.certificate_file.first().map(|v| v.value.trim().to_string()).unwrap_or_default();
        self.bundle = if self.routing.is_none() || file.is_empty() {
            Bundle::Unavailable("variable_unset")
        } else if self.shared {
            Bundle::Unavailable("shared_with_other_sessions")
        } else {
            build(&file, &self.path.clone(), roots, debug)
        };
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) struct Decision {
    pub certificate_file: &'static str,
    pub skip_verification: &'static str,
    pub mount_entries: bool,
    pub mount_verification_pinned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::runner) struct GitEnv {
    pub unset: Vec<String>,
    pub entries: Vec<(String, String)>,
    pub file_seed_lines: String,
    pub decision: Decision,
}

impl GitEnv {
    pub fn is_empty(&self) -> bool {
        self.unset.is_empty() && self.entries.is_empty()
    }
}

fn names(vars: &[Var]) -> Vec<String> {
    vars.iter().map(|v| v.name.clone()).collect()
}

fn answer(unset: Vec<String>, entries: Vec<(String, String)>, certificate_file: &'static str, skip_verification: &'static str, mount_entries: bool, pinned: bool) -> GitEnv {
    GitEnv { unset, entries, file_seed_lines: String::new(), decision: Decision { certificate_file, skip_verification, mount_entries, mount_verification_pinned: pinned } }
}

fn mount_addresses(routing: &Routing) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for base in std::iter::once(&routing.mount_base_url).chain(routing.push_base_url.as_ref()) {
        let Ok(url) = reqwest::Url::parse(base) else { continue };
        for address in [url.origin().ascii_serialization(), base.clone()] {
            if !address.contains('=') && !out.contains(&address) {
                out.push(address);
            }
        }
    }
    out
}

fn verify_entries(addresses: &[String], hosts: &[String]) -> Vec<(String, String)> {
    addresses.iter().cloned().chain(hosts.iter().map(|h| format!("https://{h}/"))).map(|url| (format!("http.{url}.sslVerify"), "true".into())).collect()
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

pub(in crate::runner) fn prep(trust: &Trust, url: &str, mount_routed: bool) -> GitEnv {
    let has_file = !trust.operator.certificate_file.is_empty();
    let skip = !trust.operator.skip_verification.is_empty();
    if trust.routing.is_none() {
        return answer(Vec::new(), Vec::new(), if has_file { "left_no_routing" } else { "left_unset" }, if skip { "left" } else { "unset" }, false, false);
    }
    if !mount_routed {
        return answer(Vec::new(), Vec::new(), if has_file { "left_direct_target" } else { "left_unset" }, if skip { "left" } else { "unset" }, false, false);
    }
    let unset_skip = names(&trust.operator.skip_verification);
    let pinned = if skip { "pinned_off" } else { "unset" };
    if !has_file {
        return answer(unset_skip, Vec::new(), "left_unset", pinned, false, false);
    }
    let parsed = reqwest::Url::parse(url).ok();
    let (Bundle::Built { path, .. }, Some(parsed)) = (&trust.bundle, parsed.as_ref()) else {
        let why = if matches!(trust.bundle, Bundle::Built { .. }) { "left_unparseable_target" } else { "left_no_trust_bundle" };
        return answer(unset_skip, Vec::new(), why, pinned, false, false);
    };
    let path = path.to_string_lossy().into_owned();
    let entries = [String::new(), format!("{}.", parsed.origin().ascii_serialization()), format!("{url}.")].into_iter().map(|at| (format!("http.{at}sslCAInfo"), path.clone())).collect();
    let mut unset = names(&trust.operator.certificate_file);
    unset.extend(unset_skip);
    answer(unset, entries, "moved", pinned, true, false)
}

pub(in crate::runner) fn hook(trust: &Trust, reaches_git_mount: bool) -> GitEnv {
    let has_file = !trust.operator.certificate_file.is_empty();
    let skip = !trust.operator.skip_verification.is_empty();
    let Some(routing) = &trust.routing else {
        return answer(Vec::new(), Vec::new(), if has_file { "left_no_routing" } else { "left_unset" }, if skip { "left" } else { "unset" }, false, false);
    };
    let certificate_file = if has_file { "left_operators_hook" } else { "left_unset" };
    if !reaches_git_mount {
        return answer(Vec::new(), Vec::new(), certificate_file, if skip { "left" } else { "unset" }, false, false);
    }
    let addresses = if reqwest::Url::parse(&routing.mount_base_url).is_ok() { mount_addresses(routing) } else { Vec::new() };
    let pinned = verify_entries(&addresses, &[]);
    let moved = skip && !addresses.is_empty();
    let mut entries = if moved { vec![("http.sslVerify".to_string(), "false".to_string())] } else { Vec::new() };
    entries.extend(pinned);
    let unset = if skip { names(&trust.operator.skip_verification) } else { Vec::new() };
    answer(unset, entries, certificate_file, if !skip { "unset" } else if moved { "moved" } else { "pinned_off" }, false, !addresses.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::runner) struct Served {
    pub certificate_file: Option<String>,
    pub sets_skip_verification: bool,
}

fn served_value<'a>(env: &'a serde_json::Map<String, serde_json::Value>, name: &str, windows: bool) -> Option<&'a serde_json::Value> {
    if let Some(value) = env.get(name) {
        return Some(value);
    }
    if !windows {
        return None;
    }
    env.iter().find(|(key, _)| key.to_uppercase() == name).map(|(_, value)| value)
}

pub(in crate::runner) fn served(env: &serde_json::Map<String, serde_json::Value>, windows: bool) -> Served {
    Served {
        certificate_file: served_value(env, "GIT_SSL_CAINFO", windows).and_then(serde_json::Value::as_str).map(str::to_string),
        sets_skip_verification: served_value(env, "GIT_SSL_NO_VERIFY", windows).is_some(),
    }
}

pub(in crate::runner) fn config_parameters(env: &serde_json::Map<String, serde_json::Value>, windows: bool) -> Option<String> {
    let text = |value: &serde_json::Value| match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "null".into(),
        other => other.to_string(),
    };
    served_value(env, "GIT_CONFIG_PARAMETERS", windows).filter(|v| !v.is_null()).map(text).or_else(|| {
        let own: Vec<(String, String)> = crate::runtime_env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect();
        own.iter().find(|(k, _)| k == "GIT_CONFIG_PARAMETERS").or_else(|| own.iter().find(|(k, _)| windows && k.to_uppercase() == "GIT_CONFIG_PARAMETERS")).map(|(_, v)| v.clone())
    })
}

fn child_with(trust: &Trust, served: &Served, git_config_arm: bool, reads_env_config: bool, bundle: &Bundle) -> GitEnv {
    let skip = !trust.operator.skip_verification.is_empty() || served.sets_skip_verification;
    let has_file = served.certificate_file.is_some() || !trust.operator.certificate_file.is_empty();
    let Some(routing) = &trust.routing else {
        return answer(Vec::new(), Vec::new(), if has_file { "left_no_routing" } else { "left_unset" }, if skip { "left" } else { "unset" }, false, false);
    };
    let file = served.certificate_file.clone().or_else(|| trust.operator.certificate_file.first().map(|v| v.value.clone())).map(|f| f.trim().to_string()).filter(|f| !f.is_empty() && !f.contains(['\n', '\r', '\0']));
    let certificate_file = if !has_file {
        "left_unset"
    } else if !git_config_arm {
        "left_git_config_arm_off"
    } else if file.is_none() {
        "left_unusable_value"
    } else if !reads_env_config {
        "left_old_git"
    } else {
        "moved"
    };
    let addresses = mount_addresses(routing);
    let skip_verification = if !skip {
        "unset"
    } else if git_config_arm && reads_env_config && !addresses.is_empty() {
        "moved"
    } else {
        "left"
    };
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut seed = String::new();
    let mut unset: Vec<String> = Vec::new();
    if let (true, Some(file)) = (certificate_file == "moved", &file) {
        entries.push(("http.sslCAInfo".into(), file.clone()));
        seed.push_str(&format!("\n[http]\n\tsslCAInfo = {}\n", quoted(file)));
        if let Bundle::Built { path, .. } = bundle {
            let path = path.to_string_lossy().into_owned();
            for address in &addresses {
                entries.push((format!("http.{address}.sslCAInfo"), path.clone()));
                seed.push_str(&format!("[http {}]\n\tsslCAInfo = {}\n", quoted(address), quoted(&path)));
            }
        }
        unset.push("GIT_SSL_CAINFO".into());
        unset.extend(names(&trust.operator.certificate_file));
    }
    if skip_verification == "moved" {
        entries.push(("http.sslVerify".into(), "false".into()));
        seed.push_str(&format!("{}[http]\n\tsslVerify = false\n", if seed.is_empty() { "\n" } else { "" }));
        unset.push("GIT_SSL_NO_VERIFY".into());
        unset.extend(names(&trust.operator.skip_verification));
    }
    let pinned = verify_entries(&addresses, if git_config_arm { &routing.governed_hosts[..] } else { &[] });
    if !pinned.is_empty() {
        if seed.is_empty() {
            seed.push('\n');
        }
        for (key, value) in &pinned {
            seed.push_str(&format!("[http {}]\n\tsslVerify = {value}\n", quoted(&key[5..key.len() - 10])));
        }
    }
    entries.extend(pinned);
    let mut seen = HashSet::new();
    unset.retain(|name| seen.insert(name.clone()));
    GitEnv {
        unset,
        entries,
        file_seed_lines: seed,
        decision: Decision {
            certificate_file,
            skip_verification,
            mount_entries: certificate_file == "moved" && matches!(bundle, Bundle::Built { .. }) && !addresses.is_empty(),
            mount_verification_pinned: !addresses.is_empty(),
        },
    }
}

pub(in crate::runner) fn child(
    trust: &Trust,
    served: &Served,
    git_config_arm: bool,
    git_reads_env_config: &mut dyn FnMut() -> bool,
    build_served: &mut dyn FnMut(&str) -> Bundle,
) -> (GitEnv, Bundle) {
    let first = child_with(trust, served, git_config_arm, true, &trust.bundle);
    if first.decision.certificate_file != "moved" && first.decision.skip_verification != "moved" {
        return (first, trust.bundle.clone());
    }
    if !git_reads_env_config() {
        return (child_with(trust, served, git_config_arm, false, &trust.bundle), trust.bundle.clone());
    }
    if first.decision.certificate_file != "moved" {
        return (first, trust.bundle.clone());
    }
    let own = trust.operator.certificate_file.first().map(|v| v.value.trim().to_string());
    let Some(file) = served.certificate_file.as_deref().map(str::trim).filter(|file| own.as_deref() != Some(*file)) else {
        return (first, trust.bundle.clone());
    };
    let bundle = if trust.shared { Bundle::Unavailable("shared_with_other_sessions") } else { build_served(file) };
    (child_with(trust, served, git_config_arm, true, &bundle), bundle)
}

pub(in crate::runner) fn config_count(count: Option<&str>, entries: &[(String, String)]) -> Vec<(String, Option<String>)> {
    let first = count
        .map(str::trim)
        .and_then(|c| if c.is_empty() { Some(0.0) } else { c.parse::<f64>().ok() })
        .filter(|n| n.is_finite() && n.fract() == 0.0 && *n > 0.0)
        .map_or(0, |n| n as usize);
    let mut out = vec![("GIT_CONFIG_COUNT".to_string(), Some((first + entries.len()).to_string()))];
    for (at, (key, value)) in entries.iter().enumerate() {
        out.push((format!("GIT_CONFIG_KEY_{}", first + at), Some(key.clone())));
        out.push((format!("GIT_CONFIG_VALUE_{}", first + at), Some(value.clone())));
    }
    out
}

pub(in crate::runner) fn child_env(env: Option<&GitEnv>, count: Option<&str>, include_path: Option<&str>, parameters: Option<&str>) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = env.map(|e| e.unset.iter().map(|n| (n.clone(), None)).collect()).unwrap_or_default();
    let mut entries: Vec<(String, String)> = include_path.map(|p| vec![("include.path".to_string(), p.to_string())]).unwrap_or_default();
    entries.extend(env.map(|e| e.entries.clone()).unwrap_or_default());
    if !entries.is_empty() {
        out.extend(config_count(count, &entries));
    }
    static VERIFY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^http\..+\.sslVerify$").expect("pattern"));
    static CA: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^http\..+\.sslCAInfo$").expect("pattern"));
    let carried: Vec<&(String, String)> = env.map(|e| e.entries.iter().filter(|(k, v)| VERIFY.is_match(k) && v == "true" || CA.is_match(k)).collect()).unwrap_or_default();
    if !carried.is_empty() {
        let own = parameters.unwrap_or_default();
        if own.trim().is_empty() || carried.iter().any(|(k, _)| k.contains('=')) {
            out.push(("GIT_CONFIG_PARAMETERS".into(), None));
        } else {
            let quoted = carried.iter().map(|(k, v)| format!("'{}'", format!("{k}={v}").replace('\'', "'\\''")));
            out.push(("GIT_CONFIG_PARAMETERS".into(), Some(std::iter::once(own.to_string()).chain(quoted).collect::<Vec<_>>().join(" "))));
        }
    }
    out
}

pub(in crate::runner) fn bundle_warning(trust: &Trust) -> Option<String> {
    let Bundle::Unavailable(why) = trust.bundle else { return None };
    if trust.routing.is_none() || trust.operator.certificate_file.is_empty() || why == "variable_unset" {
        return None;
    }
    let (because, first) = reason(why)?;
    let otherwise = if why == "shared_with_other_sessions" { "Otherwise unset" } else { "Otherwise add the public certificate authorities to the file, or unset" };
    Some(format!(
        "[runner:warn] governed git: GIT_SSL_CAINFO is set on this runner and {because}, so the runner did not build the certificate file it gives its own git for Anthropic-managed git (the git mount): the public certificate authorities plus yours. The runner's own fetches from the mount keep the variable as it is, and fail if the file holds only your company's certificate authority, because the mount presents a public certificate. {first} {otherwise} the variable for the runner and name your company's file for your own server in the machine's system git config (an http.<your server's URL>.sslCAInfo entry)."
    ))
}

pub(in crate::runner) fn left_out_warning(bundles: &[&Bundle]) -> Option<String> {
    let most = bundles.iter().map(|b| if let Bundle::Built { left_out, .. } = b { *left_out } else { 0 }).max().unwrap_or(0);
    (most > 0).then(|| {
        format!(
            "[runner:warn] governed git: the certificate file the runner builds for Anthropic-managed git (the git mount) leaves out {most} {} because of Claude Code's deny list, from this machine's public certificate authorities or the file GIT_SSL_CAINFO names. A git given this file does not trust {} for the mount.",
            noun(most, "certificate"),
            plural(most, "it", "them")
        )
    })
}

pub(in crate::runner) fn hosts_covered_by_no_proxy(governed: &[String], no_proxy: Option<&str>) -> Vec<String> {
    let Some(no_proxy) = no_proxy else { return Vec::new() };
    let lower = no_proxy.to_lowercase();
    let entries: Vec<&str> = lower.split(|c: char| c == ',' || c.is_whitespace()).filter(|e| !e.is_empty()).collect();
    if entries.contains(&"*") {
        return governed.to_vec();
    }
    static PORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r":\d+$").expect("pattern"));
    let bare: Vec<String> = entries
        .iter()
        .map(|e| {
            let e = e.strip_prefix("*.").or_else(|| e.strip_prefix('.')).unwrap_or(e);
            PORT.replace(e, "").trim_end_matches('.').to_string()
        })
        .filter(|e| !e.is_empty())
        .collect();
    governed.iter().filter(|h| bare.iter().any(|b| *h == b || h.ends_with(&format!(".{b}")))).cloned().collect()
}

pub(in crate::runner) fn no_proxy() -> Option<String> {
    let get = |name: &str| crate::runtime_env::var(name).ok().filter(|v| !v.is_empty());
    let (lower, upper) = (get("no_proxy"), get("NO_PROXY"));
    if lower.as_deref() == Some("*") || upper.as_deref() == Some("*") {
        return Some("*".into());
    }
    match (lower, upper) {
        (Some(l), Some(u)) if l != u => Some(format!("{l},{u}")),
        (l, u) => l.or(u),
    }
}

pub(in crate::runner) struct Advice<'a> {
    pub governed_hosts: &'a [String],
    pub git_config_arm: bool,
    pub child: &'a Decision,
    pub child_bundle: &'a Bundle,
    pub server_sets_certificate_file: bool,
    pub runner_mount_git: &'a Decision,
    pub raw_git_version: &'a str,
    pub hosts_covered_by_no_proxy: &'a [String],
    pub client_certificate_variables_set: &'a [&'a str],
}

pub(in crate::runner) fn advice(a: &Advice<'_>) -> Vec<String> {
    let hosts = a.governed_hosts;
    if hosts.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let n = hosts.len();
    let that = plural(n, "that host", "those hosts");
    let runner_has_file = a.runner_mount_git.certificate_file != "left_unset";
    let version = if a.raw_git_version.is_empty() { "version not readable" } else { a.raw_git_version };
    let min = format!("{}.{}", GIT_READS_ENV_CONFIG.0, GIT_READS_ENV_CONFIG.1);
    if a.git_config_arm && matches!(a.child.certificate_file, "moved" | "left_old_git" | "left_unusable_value") {
        let who = if !a.server_sets_certificate_file {
            "GIT_SSL_CAINFO is set on this runner"
        } else if runner_has_file {
            "GIT_SSL_CAINFO is set on this runner, a value the server delivers with the session (the variables configured on your self-hosted environment) replaces it inside a session,"
        } else {
            "GIT_SSL_CAINFO is set for this session by a value the server delivers with it (the variables configured on your self-hosted environment), not on this runner,"
        };
        let undo = if a.server_sets_certificate_file { "take the variable out of the variables configured on your self-hosted environment" } else { "unset the variable for the runner" };
        let mut text = format!("[runner:warn] governed git: {who} and the server governs {} {}. git lets that variable override the CA file named in git config, for every host, ", noun(n, "host"), hosts.join(", "));
        let todo: String;
        if a.child.certificate_file == "left_old_git" {
            text.push_str(&format!("so inside a session git rejects the session relay's certificate for {that}. This machine's git ({version}) could not be confirmed as {min} or newer, so the runner leaves the variable as it is."));
            todo = format!("Upgrade git, or add your CA to the machine's system certificate bundle and {undo}.");
        } else if a.child.certificate_file == "left_unusable_value" {
            text.push_str(&format!("so if git takes a file from it, inside a session git rejects the session relay's certificate for {that}. Its value cannot be written into git config (it is blank or holds a line break), so the runner leaves the variable as it is."));
            todo = format!("Name the file on one line, or {undo}.");
        } else {
            text.push_str(&format!("so inside a session it would make git reject the session relay's certificate for {that}. For a session the runner takes the variable out of the environment and gives git the same file as http.sslCAInfo instead. Governed hosts use the relay's certificate file. "));
            let why = match a.child_bundle {
                Bundle::Unavailable(r) if *r != "variable_unset" => reason(r),
                _ => None,
            };
            if a.child.mount_entries {
                text.push_str("Anthropic-managed git (the git mount) is checked against a certificate file the runner writes for the session: the public certificate authorities plus that file's. ");
            } else {
                text.push_str("For Anthropic-managed git (the git mount) the runner would have written the session a certificate file, the public certificate authorities plus that file's, and did not");
                if let Some((because, _)) = why {
                    text.push_str(&format!(": {because}"));
                }
                text.push_str(". So git inside the session that goes to the mount checks it against that file alone, as it did under the variable, and fails there if the file holds only your company's certificate authority. ");
            }
            text.push_str("Hosts the server does not govern keep trusting that file, with differences from the variable that the runner guide lists (Git authentication), the one that matters most being that an http.<url>.sslCAInfo for a host, in any git config file, now takes precedence over that file for that host.");
            todo = if a.child.mount_entries {
                "Nothing for you to do for git inside a session unless one of those differences touches one of your hosts.".into()
            } else {
                why.map_or("Add the public certificate authorities to that file if git inside a session has to reach the mount.", |(_, first)| first).into()
            };
        }
        if a.runner_mount_git.certificate_file == "moved" {
            text.push_str(" The runner's own fetches from Anthropic-managed git (the git mount), before and after the session, do not use the variable: they check the mount against a certificate file the runner builds for the session, the public certificate authorities plus yours.");
        }
        if runner_has_file {
            text.push_str(" The runner leaves your lifecycle hooks (checkout, post-session) alone: they inherit this variable from the runner's environment as it is.");
        }
        out.push(format!("{text} {todo}"));
    }
    if a.runner_mount_git.skip_verification == "pinned_off" || matches!(a.child.skip_verification, "left" | "moved") {
        let on_runner = a.runner_mount_git.skip_verification != "unset";
        let mut text = format!(
            "[runner:warn] governed git: {}, which tells git to check no server's certificate.",
            if on_runner { "GIT_SSL_NO_VERIFY is set on this runner" } else { "GIT_SSL_NO_VERIFY is set for this session by a value the server delivers with it (the variables configured on your self-hosted environment), not on this runner" }
        );
        if a.runner_mount_git.skip_verification == "pinned_off" {
            text.push_str(" The runner's own fetches from Anthropic-managed git (the git mount) ignore it, because they carry the session's token: they check the mount's certificate, and fail if git knows no certificate authority that vouches for what the mount presents (behind a proxy that re-signs traffic, name your company's certificate authority in GIT_SSL_CAINFO).");
        }
        if a.child.skip_verification == "moved" {
            text.push_str(&format!(
                " Inside a session the runner takes it out of the environment and gives git http.sslVerify=false instead, which still applies to your own servers (with one exception the runner guide describes: the git that makes a new working copy), and no longer to Anthropic-managed git (the git mount) or to the {} the server governs ({}): their certificates are checked, because git inside a session carries the session's token to the mount and reaches the governed {} through the session's relay. An http.<url>.sslVerify of your own for a server, in any git config file, now takes precedence over it for that server. If git inside a session then fails a certificate check at the mount or a governed host (behind a proxy that re-signs traffic, say), name your company's certificate authority in GIT_SSL_CAINFO.",
                noun(n, "host"),
                hosts.join(", "),
                noun(n, "host")
            ));
        } else if a.child.skip_verification == "left" {
            let undo = if on_runner { "unset the switch for the runner" } else { "take it out of the variables configured on your self-hosted environment" };
            text.push_str(&if a.git_config_arm {
                format!(" This machine's git ({version}) could not be confirmed as {min} or newer, so it cannot take the switch's meaning from git config:")
            } else {
                " The session's git is not routed through a git config of the session's own, which is what could carry the switch's meaning:".into()
            });
            text.push_str(&format!(
                " inside a session the runner leaves it as it is, so git there checks no certificate, for your own servers, for {}, and for Anthropic-managed git (the git mount), to which it carries the session's token.",
                plural(n, "the governed host", "the governed hosts")
            ));
            text.push_str(&if a.git_config_arm {
                format!(" Upgrade git, or {undo}.")
            } else if on_runner {
                " Unset the switch for the runner if you can.".into()
            } else {
                " Take it out of the variables configured on your self-hosted environment if you can.".into()
            });
        }
        out.push(if on_runner {
            format!("{text} The runner leaves your lifecycle hooks (checkout, post-session) alone, with one exception: the hooks of a session that has a repository on Anthropic-managed git, which can reach it with the session's token. That is every checkout hook of such a session, whether or not the runner hands it an address there (CLAUDE_RUNNER_GIT_MOUNT_URL), and its post-session hook. For such a hook the runner takes the switch out of the environment and gives git http.sslVerify=false instead, with http.<url>.sslVerify=true for the mount: every git that hook starts checks the mount's certificate and, as before, no other server's. The hooks of every other session inherit the switch from the runner's environment as it is. If such a hook's fetch from the mount, or its push to it, then fails a certificate check (behind a proxy that re-signs traffic, say), name your company's certificate authority in GIT_SSL_CAINFO.")
        } else {
            text
        });
    }
    let covered = a.hosts_covered_by_no_proxy;
    if a.git_config_arm && !covered.is_empty() {
        let c = covered.len();
        let tail = if a.child.certificate_file == "moved" {
            format!(", and checks {} certificate against the relay's certificate file, because GIT_SSL_CAINFO no longer applies inside a session: a host that only that variable's file vouches for fails the certificate check, and fetch or push to a private repository on any other will most likely fail.", plural(c, "its", "their"))
        } else {
            ", and fetch or push to a private repository there will most likely fail.".into()
        };
        out.push(format!(
            "[runner:warn] governed git: this machine's NO_PROXY appears to cover governed {} {}. git hands NO_PROXY to its HTTP library, which may then skip the session relay for {} even though the relay is set in git config. If it does, git inside the session reaches {} over this machine's own network path without the relay's credential{tail} The clone before the session starts is not affected. To route {} through the relay, take {} out of NO_PROXY and no_proxy in the runner's environment; if the entry must stay (a parent domain, say), ask Anthropic to list {} as direct instead.",
            noun(c, "host"),
            covered.join(", "),
            plural(c, "that host", "those hosts"),
            plural(c, "it", "them"),
            plural(c, "the host", "the hosts"),
            plural(c, "it", "them"),
            plural(c, "the host", "the hosts")
        ));
    }
    let others: Vec<&String> = hosts.iter().filter(|h| *h != GITHUB).collect();
    let set = a.client_certificate_variables_set;
    if a.git_config_arm && !set.is_empty() && !others.is_empty() {
        let c = others.len();
        let w = set.len();
        out.push(format!(
            "[runner:warn] governed git: {} {} set on this runner, a TLS client certificate that git offers to every server, and the server governs {} {}. Inside a session git reaches {} through the session's relay, so it is the relay that git would offer the certificate to, and not your company's server: a server that demands a client certificate will refuse the session's git. The runner leaves {}. If {} one, ask Anthropic to list {} as direct; otherwise unset the {} for the runner, or scope the certificate to the servers that need it (http.<url>.sslCert and http.<url>.sslKey in the machine's system git config).",
            set.join(" and "),
            plural(w, "is", "are"),
            noun(c, "host"),
            others.iter().map(|h| h.as_str()).collect::<Vec<_>>().join(", "),
            plural(c, "that host", "those hosts"),
            plural(w, "the variable as it is", "both variables as they are"),
            plural(c, "that host demands", "those hosts demand"),
            plural(c, "it", "them"),
            plural(w, "variable", "variables")
        ));
    }
    out
}

pub(in crate::runner) fn git_version(text: &str) -> Option<(u64, u64)> {
    static VERSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"git version (\d+)\.(\d+)").expect("pattern"));
    let found = VERSION.captures(text)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?))
}

pub(in crate::runner) fn at_least(version: Option<(u64, u64)>, min: (u64, u64)) -> bool {
    version.is_some_and(|(major, minor)| major > min.0 || major == min.0 && minor >= min.1)
}

#[cfg(test)]
#[path = "trust_tests.rs"]
mod tests;
