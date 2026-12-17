use std::collections::BTreeMap;
use std::sync::LazyLock;
use regex::Regex;

type Env = BTreeMap<String, String>;

// The second fast path is only for literal `bash script args...`. Anything
// requiring shell interpretation stays with the outer shell.
fn words(command: &str, env: &Env) -> Option<Vec<String>> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\A(?:([ \t]+)|([a-zA-Z0-9_./:@%+,=-]+)|'([^']*)'|"((?:[^"\\`]|\\[^"\\`$\n])*)"|\$(?:\{([a-zA-Z0-9_]+)\}|([A-Za-z_][a-zA-Z0-9_]*))|(~))"#).unwrap());
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u:\$\{(\w+)\}|\$([A-Za-z_]\w*)|\$)").unwrap());
    static SAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-zA-Z0-9_ ./:@%+,=~\x{a1}-\x{d7ff}-]|\\[a-zA-Z0-9_.\x{a1}-\x{d7ff}])*$").unwrap());
    let mut rest = command.strip_prefix("bash")?.strip_prefix([' ', '\t'])?;
    let home = || env.get("HOME").map(|s| crate::platform::shell::to_posix_path(s));
    let mut args = Vec::new();
    let mut word: Option<String> = None;
    while !rest.is_empty() {
        let part = TOKEN.captures(rest)?;
        rest = &rest[part[0].len()..];
        if part.get(1).is_some() {
            if let Some(value) = word.take() { args.push(value); }
            continue;
        }
        let first = word.is_none();
        let out = word.get_or_insert_with(String::new);
        if let Some(literal) = part.get(2).or(part.get(3)) {
            out.push_str(literal.as_str());
        } else if part.get(7).is_some() {
            if !first || !rest.starts_with('/') { return None; }
            out.push_str(&home()?);
        } else {
            let quoted = part.get(4);
            let text = quoted.map_or(&part[0], |m| m.as_str());
            let mut end = 0;
            for var in VARIABLE.captures_iter(text) {
                let token = var.get(0)?;
                out.push_str(&text[end..token.start()]);
                let key = var.get(1).or(var.get(2))?.as_str();
                let value = match key {
                    "HOME" if first && token.start() == 0 => home()?,
                    "CLAUDE_PROJECT_DIR" | "CLAUDE_PLUGIN_ROOT" | "CLAUDE_PLUGIN_DATA" => env.get(key)?.clone(),
                    _ => return None,
                };
                if value.is_empty() || quoted.is_none() && value.contains(char::is_whitespace) { return None; }
                out.push_str(&value);
                end = token.end();
            }
            out.push_str(&text[end..]);
        }
    }
    if let Some(value) = word { args.push(value); }
    if args.first()?.is_empty() || args[0].starts_with(['-', '+']) { return None; }
    args.iter().all(|arg| !arg.starts_with(['@', '~']) && SAFE.is_match(arg)
        && (!arg.contains('\\') || crate::platform::shell::drive_rooted(arg) && !arg[3..].contains([':', ';', '='])))
        .then_some(args)
}

// The probe compares two ways of invoking the same Bash. Ordinary hook
// values (including per-call ids and project paths) vary between launches.
// Keep shell-sensitive variables and unusual paths in the cache key, not
// the full environment. The command always receives its current values.
fn outer_key(shell: &std::path::Path, env: &Env) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    static SIMPLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[^/\\]*|[A-Za-z]:[/\\][^:;=]*|[a-zA-Z0-9_.][a-zA-Z0-9_./\x{a1}-\x{d7ff}-]*)$").unwrap());
    static SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(_|HOME|IFS|LANG|LC_[A-Z0-9_]+|LD_LIBRARY_PATH|MSYS|OLDPWD|PATH|PWD|SHLVL|TEMP|TERM|TMP|TMPDIR)$").unwrap());
    let mut hash = Sha256::new();
    hash.update(shell.as_os_str().as_encoded_bytes());
    for (key, value) in env {
        let simple = !SHELL.is_match(key) && SIMPLE.is_match(value);
        if simple && key.starts_with("CLAUDE_") { continue; }
        hash.update([0]);
        hash.update(key);
        hash.update(b"=");
        if !simple { hash.update(value); }
    }
    hash.finalize().into()
}

#[test]
fn direct_hook_reuses_probe_across_provider_and_project_values_not_shell_changes() {
    let shell = std::path::Path::new(r"C:\Git\usr\bin\bash.exe");
    for name in ["AWS_REGION", "CLOUD_ML_REGION", "ANTHROPIC_FOUNDRY_RESOURCE"] {
        let mut env = Env::from([(name.into(), "east".into()), ("PATH".into(), r"C:\Git".into())]);
        let key = outer_key(shell, &env);
        env.insert(name.into(), "west".into());
        env.insert("CLAUDE_PROJECT_DIR".into(), r"C:\Other Project".into());
        assert_eq!(outer_key(shell, &env), key);
        env.insert("CLAUDE_PROJECT_DIR".into(), r"\\server\share".into());
        assert_ne!(outer_key(shell, &env), key);
        env.remove("CLAUDE_PROJECT_DIR");
        env.insert("PATH".into(), r"C:\Other".into());
        assert_ne!(outer_key(shell, &env), key);
    }
}

#[cfg(windows)]
pub(super) use launch::{completed, prepare};

#[cfg(windows)]
mod launch {
    use super::{words, Env, LazyLock, Regex};
    use parking_lot::Mutex;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::future::Future;
    use std::os::windows::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tokio::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    const CHECK: &str = r#"\builtin set -o pipefail; { \builtin export -p; \builtin echo "$0 $BASH $-"; \command git --version; } | /usr/bin/cat"#;
    const OUTER: &str = r#"{ export -p; echo "$0 $# $_ $BASH $-"; for a; do echo "$a"; done; } | /usr/bin/sha256sum"#;
    const SAMPLE: &str = r#" ~/a "$HOME/a b" C:/a a/b 'C:\a b\.c' """#;
    const KEYS: &[&str] = &["EXEPATH", "HOME", "HOMEDRIVE", "HOMEPATH", "MSYS", "MSYSTEM", "PATH", "PLINK_PROTOCOL", "USERPROFILE"];
    type Key = [u8; 32];
    type Stamp = Vec<(u64, u64, u64)>;
    type Checks<T> = LazyLock<Mutex<HashMap<Key, (Instant, Option<T>)>>>;
    static SYNC: LazyLock<Mutex<HashMap<Key, bool>>> = LazyLock::new(Default::default);
    static INSTALLS: Checks<(&'static str, Stamp)> = LazyLock::new(Default::default);
    static OUTER_OK: Checks<()> = LazyLock::new(Default::default);

    pub(in crate::hooks) fn completed(command: &str, asynchronous: bool) {
        let mut seen = SYNC.lock();
        let key = Sha256::digest(command).into();
        if asynchronous { seen.insert(key, false); } else { seen.entry(key).or_insert(true); }
    }

    fn checked<T, F>(cache: &'static Checks<T>, max: usize, key: Key, probe: impl FnOnce() -> F) -> Option<T>
    where T: Clone + Send + 'static, F: Future<Output = Option<T>> + Send + 'static {
        let mut entries = cache.lock();
        if let Some((at, result)) = entries.get(&key) {
            if at.elapsed() < Duration::from_secs(600) { return result.clone(); }
        } else if entries.len() >= max { return None; }
        let now = Instant::now();
        entries.insert(key, (now, None));
        drop(entries);
        let check = probe();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let result = check.await;
            if let Some((at, slot)) = cache.lock().get_mut(&key) {
                if *at == now { *slot = result; }
            }
        });
        None
    }

    fn stamp(root: &Path, folder: &str) -> Option<Stamp> {
        [root.to_owned(), root.join(r"bin\bash.exe"), root.join(folder).join(r"bin\git.exe"), root.join(r"usr\bin\bash.exe")]
            .into_iter().map(|path| {
                let file = path.metadata().ok()?;
                Some((file.creation_time(), file.file_size(), file.last_write_time()))
            }).collect()
    }

    fn direct(root: &Path, folder: &str, mut env: Env) -> Env {
        let home = PathBuf::from(&env["HOME"]);
        env.insert("MSYSTEM".into(), folder.to_ascii_uppercase());
        env.insert("EXEPATH".into(), root.join("bin").display().to_string());
        env.entry("PLINK_PROTOCOL".into()).or_insert_with(|| "ssh".into());
        env.insert("PATH".into(), format!("{};{};{};{}", root.join(folder).join("bin").display(), root.join(r"usr\bin").display(), home.join("bin").display(), env["PATH"]));
        env
    }

    async fn output(shell: &Path, args: &[&str], cwd: &Path, env: &Env) -> Option<Vec<u8>> {
        let mut cmd = Command::new(shell);
        cmd.args(args).current_dir(cwd).env_clear().envs(env).stdin(Stdio::null()).stderr(Stdio::null())
            .stdout(Stdio::piped()).kill_on_drop(true).creation_flags(CREATE_NO_WINDOW);
        let out = tokio::time::timeout(Duration::from_secs(10), cmd.output()).await.ok()?.ok()?;
        (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
    }

    async fn probe(root: PathBuf, env: Env, home: String) -> Option<(&'static str, Stamp)> {
        let mut candidates = ["mingw64", "ucrt64", "clangarm64", "mingw32"].into_iter().filter_map(|folder| Some((folder, stamp(&root, folder)?)));
        let install = candidates.next()?;
        if candidates.next().is_some() { return None; }
        let before = output(&root.join(r"bin\bash.exe"), &["-c", CHECK], &root, &env).await?;
        let mut next = env;
        next.insert("HOME".into(), home);
        let after = output(&root.join(r"usr\bin\bash.exe"), &["-c", CHECK], &root, &direct(&root, install.0, next)).await?;
        (before == after).then_some(install)
    }

    async fn probe_outer(shell: PathBuf, mut env: Env) -> Option<()> {
        let cwd = shell.parent()?;
        let args = words(&format!("bash{SAMPLE}"), &env)?;
        let before = output(&shell, &["-c", &format!("bash -c '{OUTER}' x{SAMPLE}")], cwd, &env).await?;
        env.insert("_".into(), "/usr/bin/bash".into());
        let mut direct = vec!["-c", OUTER, "x"];
        direct.extend(args.iter().map(String::as_str));
        (before == output(&shell, &direct, cwd, &env).await?).then_some(())
    }

    fn outer(shell: &Path, env: &Env, command: &str, cwd: &Path) -> Option<Vec<String>> {
        static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(BASH_(ENV|FUNC_.*|COMPAT|XTRACEFD|ARGV0|LOADABLES_PATH)|BASHOPTS|ENV|EXECIGNORE|SHELLOPTS|POSIXLY_CORRECT|SSH2?_CLIENT|TMOUT)$").unwrap());
        let args = words(command, env)?;
        if !crate::platform::shell::drive_rooted(cwd.to_str()?) || env.keys().any(|k| UNSAFE.is_match(k))
            || crate::env_registry::env_bool("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG")
            || crate::config::growthbook_feature("tengu_rosy_lighthouse") == Some(false.into()) { return None; }
        checked(&OUTER_OK, 16, super::outer_key(shell, env), || probe_outer(shell.to_owned(), env.clone()))?;
        Some(args)
    }

    // Never cache the hook environment: copy the scrubbed overrides, including
    // removed names, onto the new command only after both launchers agree.
    pub(in crate::hooks) fn prepare(child: &mut Command, command: &str, allow_outer: bool) -> Option<()> {
        let id: Key = Sha256::digest(command).into();
        if SYNC.lock().get(&id) != Some(&true) { return None; }
        let original = child.as_std();
        let launcher = Path::new(original.get_program());
        if Some(launcher) != crate::platform::shell::git_bash() { return None; }
        let root = launcher.parent()?.parent()?;
        if !crate::platform::shell::drive_rooted(root.to_str()?) || !launcher.ends_with(r"bin\bash.exe") || root.ends_with("usr")
            || crate::config::setting_by_source("disableWindowsBashCommandSplit").iter().any(|(s, v)| s == "policySettings" && v == true)
            || crate::config::growthbook_feature("tengu_groovy_crane") == Some(false.into()) { return None; }
        let mut env = Env::new();
        for (name, value) in crate::runtime_env::vars_os() {
            if env.insert(name.to_str()?.to_ascii_uppercase(), value.into_string().ok()?).is_some() { return None; }
        }
        for (name, value) in original.get_envs() {
            let key = name.to_str()?.to_ascii_uppercase();
            if let Some(value) = value { env.insert(key, value.to_str()?.into()); } else { env.remove(&key); }
        }
        let mut hash = Sha256::new();
        hash.update(launcher.as_os_str().as_encoded_bytes());
        for &key in KEYS {
            if let Some(value) = env.get(key) {
                if value.is_empty() { return None; }
                hash.update([0]); hash.update(key);
                if key != "PATH" { hash.update(value); }
            }
        }
        if env.get("PATH")?.encode_utf16().count() > 30000 { return None; }
        let home = match env.get("HOME") {
            Some(home) => home.clone(),
            None => {
                let home = format!("{}{}", env.get("HOMEDRIVE")?, env.get("HOMEPATH")?);
                if !home.eq_ignore_ascii_case(env.get("USERPROFILE")?) { return None; }
                home
            }
        };
        let key = hash.finalize().into();
        let (folder, found) = checked(&INSTALLS, 8, key, || {
            let limited = KEYS.iter().filter_map(|&name| Some((name.into(), env.get(name)?.clone()))).collect();
            probe(root.to_owned(), limited, home.clone())
        })?;
        if stamp(root, folder).as_ref() != Some(&found) {
            if let Some(entry) = INSTALLS.lock().get_mut(&key) { entry.1 = None; }
            return None;
        }
        env.insert("HOME".into(), home);
        let env = direct(root, folder, env);
        let cwd = original.get_current_dir()?;
        let shell = root.join(r"usr\bin\bash.exe");
        let mut next = Command::new(&shell);
        next.current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (key, value) in original.get_envs() {
            if let Some(value) = value { next.env(key, value); } else { next.env_remove(key); }
        }
        for key in ["HOME", "MSYSTEM", "EXEPATH", "PLINK_PROTOCOL", "PATH"] { next.env(key, &env[key]); }
        if let Some(args) = allow_outer.then(|| outer(&shell, &env, original.get_args().nth(1)?.to_str()?, cwd)).flatten() {
            next.args(args).env("_", "/usr/bin/bash");
        } else {
            next.args(original.get_args());
        }
        *child = next;
        Some(())
    }
}

#[test]
fn direct_hook_preserves_quoted_script_arguments_and_rejects_shell_expansion() {
    let env = Env::from([("HOME".into(), r"C:\Me".into()), ("CLAUDE_PLUGIN_ROOT".into(), r"C:\A B".into())]);
    assert_eq!(words(r#"bash "$CLAUDE_PLUGIN_ROOT/run.sh" ~/x 'a b' """#, &env).unwrap(), [r"C:\A B/run.sh", "/c/Me/x", "a b", ""]);
    for command in ["bash -c echo", "bash a | b", "bash $CLAUDE_PLUGIN_ROOT/x", "bash a $(date)", "bash a $MISSING", "bash `whoami`", "bash a *", "bash a; echo changed"] {
        assert_eq!(words(command, &env), None, "{command}");
    }
}
