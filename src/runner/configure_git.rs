use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::git_proxy::{make_dirs, node_error, remove, replace_file, run_git, shell_quote};

const MIN_GIT: (u32, u32) = (2, 34);
const VERSION_TIMEOUT: Duration = Duration::from_millis(15_000);
const CONFIG_TIMEOUT: Duration = Duration::from_millis(10_000);

const STUB_HOOKS: [&str; 16] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "reference-transaction",
    "fsmonitor-watchman",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "post-index-change",
];

const PASS_THROUGH: &str = r#"#!/bin/sh
common_dir=$(git rev-parse --git-common-dir 2>/dev/null) || common_dir=.git
local_hook="$common_dir/hooks/$(basename "$0")"
[ -x "$local_hook" ] && exec "$local_hook" "$@"
exit 0
"#;

const CO_AUTHOR: &str = r#"#!/bin/sh
common_dir=$(git rev-parse --git-common-dir 2>/dev/null) || common_dir=.git
local_hook="$common_dir/hooks/$(basename "$0")"
if [ -x "$local_hook" ]; then
  "$local_hook" "$@" || exit $?
fi
email="$CCR_SESSION_ACCOUNT_EMAIL"
nl='
'
case "$email" in
  ''|*'<'*|*'>'*|*"$nl"*) email='' ;;
esac
if [ -n "$email" ] && printf %s "$email" | LC_ALL=C grep -q '[^ -~]'; then
  email=''
fi
if [ -n "$email" ]; then
  name="${email%%@*}"
  git interpret-trailers --in-place \
    --if-exists addIfDifferent \
    --trailer "Co-authored-by: $name <$email>" "$1"
fi
exit 0
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) content: String,
    pub(super) mode: u32,
}

#[derive(Debug, Clone)]
pub(super) struct Artifacts {
    pub(super) hook_stubs: Vec<Artifact>,
    pub(super) signing: Vec<Artifact>,
}

impl Artifacts {
    pub(super) fn new(base_dir: &str, exec_path: &str) -> Self {
        Self { hook_stubs: hook_stubs(base_dir), signing: signing_artifacts(base_dir, exec_path) }
    }
}

pub(super) fn parse_version(text: &str) -> Option<(u32, u32)> {
    let found = regex::Regex::new(r"git version (\d+)\.(\d+)").expect("pattern").captures(text)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?))
}

fn git_version(limit: Duration) -> Result<String, String> {
    let mut child = crate::platform::command("git")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn git {}", super::start::errno_name(&error)))?;
    let started = Instant::now();
    loop {
        if child.try_wait().map_err(|error| error.to_string())?.is_some() {
            let output = child.wait_with_output().map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err("Command failed: git --version".into());
            }
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("`git --version` did not answer within {} s. Check for a git wrapper that waits, or a mount that hangs", limit.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn check_git(log: &super::start::Log) -> Option<String> {
    check_git_with(VERSION_TIMEOUT, log)
}

fn check_git_with(limit: Duration, log: &super::start::Log) -> Option<String> {
    let text = match git_version(limit) {
        Ok(text) => text,
        Err(error) if error.starts_with("`git --version`") => return Some(error),
        Err(error) => return Some(format!("{error}. Check git is on PATH")),
    };
    match parse_version(&text) {
        None => {
            log.line(&format!("[runner:git] --configure-git: could not parse git version from \"{}\"; proceeding without version check", text.trim()));
            None
        }
        Some(found) if found < MIN_GIT => Some(format!(
            "--configure-git requires git >= {}.{} for SSH commit signing (found: {}). Upgrade git in your runner image, or omit --configure-git and manage git identity yourself",
            MIN_GIT.0,
            MIN_GIT.1,
            text.trim()
        )),
        Some(_) => None,
    }
}

fn shim(exec_path: &str) -> String {
    format!("#!/bin/sh\nBIN=\"$CLAUDE_RUNNER_CLAUDE_BIN\"\n[ -n \"$BIN\" ] || BIN='{}'\nexec \"$BIN\" self-hosted-runner code-sign \"$@\"\n", shell_quote(exec_path))
}

pub(super) fn signing_artifacts(base_dir: &str, exec_path: &str) -> Vec<Artifact> {
    let runner = Path::new(base_dir).join(".runner");
    vec![
        Artifact { path: runner.join("code-sign"), content: shim(exec_path), mode: 0o755 },
        Artifact { path: runner.join("commit_signing_key.pub"), content: String::new(), mode: 0o644 },
    ]
}

pub(super) fn hook_stubs(base_dir: &str) -> Vec<Artifact> {
    let hooks = Path::new(base_dir).join(".runner").join("git-hooks");
    STUB_HOOKS
        .iter()
        .map(|name| Artifact { path: hooks.join(name), content: PASS_THROUGH.to_string(), mode: 0o755 })
        .chain(["commit-msg", "prepare-commit-msg"].iter().map(|name| Artifact { path: hooks.join(name), content: CO_AUTHOR.to_string(), mode: 0o755 }))
        .collect()
}

pub(super) fn overlay_entries(runner_dir: &Path) -> Vec<(String, String)> {
    let path = |name: &str| runner_dir.join(name).to_string_lossy().into_owned();
    vec![
        ("user.name".into(), "Claude".into()),
        ("user.email".into(), "noreply@anthropic.com".into()),
        ("user.signingkey".into(), path("commit_signing_key.pub")),
        ("gpg.format".into(), "ssh".into()),
        ("gpg.ssh.program".into(), path("code-sign")),
        ("commit.gpgsign".into(), "true".into()),
        ("tag.gpgsign".into(), "true".into()),
        ("push.negotiate".into(), "true".into()),
        ("core.hooksPath".into(), path("git-hooks")),
    ]
}

pub(super) fn governed_entries(base_dir: &str) -> Vec<(String, String)> {
    overlay_entries(&Path::new(base_dir).join(".runner"))
}

pub(super) fn quote_for_log(value: &str) -> String {
    let json = serde_json::to_string(value).unwrap_or_default();
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        static FORMAT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{Cf}$").expect("pattern"));
        let code = c as u32;
        if (127..=159).contains(&code) || code == 0x2028 || code == 0x2029 || FORMAT.is_match(c.encode_utf8(&mut [0u8; 4])) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn config_get(args: &[&str]) -> String {
    let Ok(mut child) = crate::platform::command("git")
        .args(args)
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return String::new();
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < CONFIG_TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
        }
    }
    match child.wait_with_output() {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => String::new(),
    }
}

fn configured_hooks_path(file: Option<&str>) -> String {
    if let Some(file) = file {
        return config_get(&["config", "--file", file, "--includes", "--type=path", "--get", "core.hooksPath"]).trim().to_string();
    }
    let global = config_get(&["config", "--global", "--includes", "--type=path", "--get", "core.hooksPath"]).trim().to_string();
    if !global.is_empty() {
        return global;
    }
    let system = config_get(&["config", "--system", "--includes", "--show-origin", "-z", "--type=path", "--get", "core.hooksPath"]);
    match system.find('\0') {
        Some(at) => system[at + 1..].trim_end_matches('\0').trim().to_string(),
        None => system.trim().to_string(),
    }
}

fn runners_own(path: &str, ours: &Path) -> bool {
    let resolved = |p: &Path| {
        let text = super::git_proxy::normalize(p).to_string_lossy().into_owned();
        let trimmed = text.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() { text } else { trimmed.to_string() }
    };
    let shown = resolved(Path::new(path));
    shown == resolved(ours) || shown.ends_with("/.runner/git-hooks")
}

fn write_mode(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).map_err(|error| node_error(error, "open", path).to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| node_error(error, "chmod", path).to_string())
}

pub(super) fn configure(base_dir: &str, exec_path: &str, file: Option<&Path>, log: &super::start::Log) -> Result<(), String> {
    let file_text = file.map(|f| f.to_string_lossy().into_owned());
    let scope: Vec<&str> = match &file_text {
        Some(file) => vec!["--file", file.as_str()],
        None => vec!["--global"],
    };
    let set = |name: &str, value: &str| {
        let mut args = vec!["config"];
        args.extend_from_slice(&scope);
        args.extend_from_slice(&["--replace-all", name, value]);
        run_git(&args)
    };
    let runner = Path::new(base_dir).join(".runner");
    make_dirs(&runner).map_err(|error| error.to_string())?;
    let program = runner.join("code-sign");
    let key = runner.join("commit_signing_key.pub");
    write_mode(&program, &shim(exec_path), 0o755)?;
    std::fs::write(&key, "").map_err(|error| node_error(error, "open", &key).to_string())?;
    let program_text = program.to_string_lossy().into_owned();
    let key_text = key.to_string_lossy().into_owned();
    let entries = [
        ("user.name", "Claude"),
        ("user.email", "noreply@anthropic.com"),
        ("gpg.format", "ssh"),
        ("gpg.ssh.program", program_text.as_str()),
        ("user.signingkey", key_text.as_str()),
        ("commit.gpgsign", "true"),
        ("tag.gpgsign", "true"),
        ("push.negotiate", "true"),
    ];
    for (name, value) in entries {
        set(name, value)?;
    }
    log.line(&format!("[runner:git] --configure-git: identity=Claude <noreply@anthropic.com>, gpg.ssh.program={program_text}"));
    let hooks = runner.join("git-hooks");
    let existing = configured_hooks_path(file_text.as_deref());
    if !existing.is_empty() && !runners_own(&existing, &hooks) {
        log.line(&format!(
            "[runner:git] --configure-git: core.hooksPath already set ({}); skipping Co-authored-by hook install so existing hooks keep running for the session's own git (lifecycle hooks follow the system config / runner environment only \u{2014} see the lifecycle-hooks status line)",
            quote_for_log(&existing)
        ));
        return Ok(());
    }
    make_dirs(&hooks).map_err(|error| error.to_string())?;
    for stub in hook_stubs(base_dir) {
        write_mode(&stub.path, &stub.content, stub.mode)?;
    }
    let hooks_text = hooks.to_string_lossy().into_owned();
    set("core.hooksPath", &hooks_text)?;
    log.line(&format!("[runner:git] --configure-git: core.hooksPath={hooks_text}"));
    Ok(())
}

pub(super) fn restore_hook_stubs(artifacts: &Artifacts, log: &super::start::Log) -> Result<(), String> {
    let Some(first) = artifacts.hook_stubs.first() else { return Ok(()) };
    let hooks = first.path.parent().map(Path::to_path_buf).unwrap_or_default();
    let runner = hooks.parent().map(Path::to_path_buf).unwrap_or_default();
    let restored = (|| -> std::io::Result<()> {
        match std::fs::symlink_metadata(&runner) {
            Err(_) => make_dirs(&runner)?,
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                remove(&runner)?;
                make_dirs(&runner)?;
            }
            Ok(_) => {}
        }
        for artifact in &artifacts.signing {
            replace_file(&artifact.path, &artifact.content, artifact.mode)?;
        }
        remove(&hooks)?;
        make_dirs(&hooks)?;
        for stub in &artifacts.hook_stubs {
            replace_file(&stub.path, &stub.content, 0o755)?;
        }
        Ok(())
    })();
    match restored {
        Ok(()) => {
            log.debug(&format!("[runner:session] clean-slated {} and rewrote {} hook stubs (cross-session isolation)", hooks.display(), artifacts.hook_stubs.len()));
            Ok(())
        }
        Err(error) => Err(format!("--configure-git: could not restore hook stubs under {} \u{2014} {error}", hooks.display())),
    }
}

#[cfg(test)]
mod tests;
