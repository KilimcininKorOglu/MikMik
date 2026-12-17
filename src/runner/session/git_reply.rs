use super::{git_run, outcome, Log};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

// The helper has to relay protocol v2 as bytes after negotiation. For v0/v1
// only relay lock records that name pack files in this repository.
const FILTER: &str = r#"with_programs() { (PATH=/usr/bin:/bin:/run/current-system/sw/bin:$PATH; "$@"); }; pass_reply() { case $1 in *[[:cntrl:]]*|"lock $packs/pack-"*[!0-9a-f]*.keep) ;; ''|ok|'ok '*|'option '*|error*|unsupported|fallback|[0-9a-f@:?]*' '*|"lock $packs/pack-"?*.keep) printf '%s\n' "$1" ;; esac; }; filter_replies() { export LC_ALL=C PATH="/usr/bin:/bin:/run/current-system/sw/bin:$PATH"; unset GREP_OPTIONS; case $packs in ''|*[[:cntrl:]]*) packs=/dev/null ;; esac; while IFS= read -r reply && printf '%s\n' "$reply" && [ -n "$reply" ]; do :; done; while IFS= read -r reply; do pass_reply "$reply"; case $reply in '') [ "$version" != 2 ] || exec cat; break ;; ok|error*|unsupported) ;; *) break ;; esac; done; pattern=$(printf '%s\n' "$packs" | sed 's/[][\\.*^$+?(){}|]/\\&/g') && grep -aE --line-buffered -e '^$' -e '^(ok|unsupported|fallback|(ok |option |error|[0-9a-f@:?][^[:cntrl:]]* )[^[:cntrl:]]*)$' -e "^lock $pattern/pack-[0-9a-f]+\.keep\$" 2>/dev/null || while IFS= read -r reply; do pass_reply "$reply"; done; };
filter_own_replies() {
  packs=$([ -n "$GIT_DIR" ] && git rev-parse --git-path objects/pack </dev/null 2>/dev/null)
  version=$(unset GIT_CONFIG; git config --default 2 --get protocol.version </dev/null)
  [ "$GIT_DIR" != . ] || [ -z "$packs" ] || packs=./$packs
  filter_replies
}
"#;
const PROBE: [&str; 3] = ["-c", r#"alias.probe=!printf 'capabilities\n\n' | CLAUDE_RUNNER_GIT_PROBE=1 git remote-https probe https://probe.invalid/"#, "probe"];
const CHECK_FAILED: &str = "git did not answer through the check";

#[derive(Clone, Default)]
pub(in crate::runner) enum Check {
    #[default]
    Off,
    Unchecked,
    Ready { helper: Arc<str>, aliases: bool },
}

tokio::task_local!(pub(super) static ACTIVE: Check);

pub(super) struct Overlay(PathBuf);

impl Drop for Overlay {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn overlay(command: &mut Command, helper: &str, aliases: bool) -> Result<Overlay, String> {
    let root = crate::temp_root::host_root()?;
    if let Err(error) = DirBuilder::new().mode(0o700).create(&root) {
        if error.kind() != std::io::ErrorKind::AlreadyExists { return Err(error.to_string()); }
    }
    crate::temp_root::verify(&root)?;
    let dir = root.join(format!("git-{}", uuid::Uuid::new_v4()));
    DirBuilder::new().mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    let dir = Overlay(dir);
    for name in ["remote-http", "remote-https"] {
        let body = format!(r#"f() {{ eval "$CLAUDE_RUNNER_GIT_HELPER"; }}; f {name}"#);
        if aliases {
            command.arg("-c").arg(format!("alias.{name}=!{body}")).arg("-c").arg(format!("alias.{name}.command=!{body}"));
        } else {
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o700).open(dir.0.join(format!("git-{name}"))).map_err(|e| e.to_string())?;
            writeln!(file, "#!/bin/sh\n{body} \"$@\"").map_err(|e| e.to_string())?;
        }
    }
    command.env("GIT_EXEC_PATH", &dir.0).env("CLAUDE_RUNNER_GIT_HELPER", helper).env_remove("CLAUDE_RUNNER_GIT_PROBE");
    Ok(dir)
}

impl Check {
    pub(super) fn label(&self) -> &'static str {
        match self { Self::Off => "off", Self::Ready { .. } => "ok", Self::Unchecked => "unchecked" }
    }

    pub(super) fn attach(&self, command: &mut Command) -> Result<Option<Overlay>, String> {
        match self {
            Self::Ready { helper, aliases } => overlay(command, helper, *aliases).map(Some),
            _ => Ok(None),
        }
    }
}

async fn probe(args: &[&str], check: &Check, log: &Log) -> Result<String, String> {
    let mut command = crate::platform::command_async("git");
    command.args(outcome::QUIET_CONFIG).args(["-c", "alias.remote-none=", "-c", "fetch.bundleURI=", "-c", "http.proxyAuthMethod=basic"]);
    let _dir = check.attach(&mut command)?;
    git_run::run(command, None, args, Some(log), &CancellationToken::new()).await
}

async fn discover(log: &Log) -> Result<Check, String> {
    let version = probe(&["version"], &Check::Off, log).await?;
    let exec = probe(&["--exec-path"], &Check::Off, log).await?;
    let exec = exec.trim();
    if !std::path::Path::new(exec).is_absolute() || exec.chars().any(char::is_control) || !version.contains("git version") {
        return Err(CHECK_FAILED.into());
    }
    let exec = super::super::git_proxy::shell_quote(exec);
    let helper: Arc<str> = format!(r#"{FILTER}helper='{exec}/git-'$1
shift
export MSYS2_ENV_CONV_EXCL='GIT_;CLAUDE_'
[ -z "$CLAUDE_RUNNER_GIT_PROBE" ] || echo checked | with_programs cat
exec 3>&1
exit $({{ {{ "$helper" "$@" 3>&- 4>&-; echo $? >&4; }} | filter_own_replies >&3 3>&- 4>&-; }} 4>&1)
"#).into();
    let mut reasons = Vec::new();
    for aliases in [false, true] {
        let check = Check::Ready { helper: helper.clone(), aliases };
        match probe(&PROBE, &check, log).await {
            Ok(answer) if answer.lines().next() == Some("checked") => return Ok(check),
            Ok(_) => reasons.push(CHECK_FAILED.to_string()),
            Err(error) => reasons.push(error),
        }
    }
    Err(reasons.join("; "))
}

pub(in crate::runner) async fn startup(log: &Log) -> Check {
    if crate::runtime_env::var("CLAUDE_RUNNER_DISABLE_GIT_REPLY_CHECK").as_deref() == Ok("1") { return Check::Off; }
    match discover(log).await {
        Ok(check) => check,
        Err(reason) => {
            log.line(&format!("[runner:warn] The runner's check on its git fetches could not be set up ({reason}), so git runs without the check. A later release will refuse http(s) fetches here. It needs a writable temporary folder (CLAUDE_CODE_TMPDIR) or cache folder of Claude Code, not noexec on a Mac or before git 2.29, cat, and a git that answers --exec-path and version. CLAUDE_RUNNER_DISABLE_GIT_REPLY_CHECK=1 skips the check."));
            Check::Unchecked
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn git_replies_only_keep_locks_in_the_checkout_pack_directory() {
        let program = format!("{FILTER}\npacks=.git/objects/pack; version=1; filter_replies <<'EOF'\nfetch\n\nok\n\nlock /tmp/pack-a.keep\nlock .git/objects/pack/pack-abc.keep\nlock .git/objects/pack/pack-other.keep\nEOF");
        let result = std::process::Command::new("/bin/sh").args(["-c", &program]).output().unwrap();
        assert_eq!(result.stdout, b"fetch\n\nok\n\nlock .git/objects/pack/pack-abc.keep\n");
    }
}
