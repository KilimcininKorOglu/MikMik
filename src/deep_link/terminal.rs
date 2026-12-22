use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use base64::Engine;

use super::link::{self, Link};

struct Terminal {
    name: &'static str,
    bundle_id: &'static str,
    app: &'static str,
    aliases: &'static [&'static str],
}

static TERMINALS: [Terminal; 6] = [
    Terminal { name: "iTerm2", bundle_id: "com.googlecode.iterm2", app: "iTerm", aliases: &[] },
    Terminal { name: "Ghostty", bundle_id: "com.mitchellh.ghostty", app: "Ghostty", aliases: &[] },
    Terminal { name: "Kitty", bundle_id: "net.kovidgoyal.kitty", app: "kitty", aliases: &[] },
    Terminal { name: "Alacritty", bundle_id: "org.alacritty", app: "Alacritty", aliases: &[] },
    Terminal { name: "WezTerm", bundle_id: "com.github.wez.wezterm", app: "WezTerm", aliases: &[] },
    Terminal { name: "Terminal.app", bundle_id: "com.apple.Terminal", app: "Terminal", aliases: &["apple_terminal"] },
];

static TERMINAL_APP: &Terminal = &TERMINALS[5];

struct Launch {
    query: Option<String>,
    cwd: String,
    repo: Option<String>,
    last_fetch_ms: Option<i64>,
}

pub(super) fn handle_uri(uri: &str) -> i32 {
    let link = match link::parse(uri) {
        Ok(link) => link,
        Err(message) => {
            eprintln!("Deep link error: {message}");
            return 1;
        }
    };
    let exe = std::env::current_exe().map(|exe| crate::platform::canonicalize(&exe).unwrap_or(exe)).unwrap_or_default();
    let launch = match link {
        Link::Open { query, cwd, repo } => {
            let (cwd, repo) = resolve_open(cwd, repo);
            let last_fetch_ms = repo.as_ref().and_then(|_| last_fetch_ms(Path::new(&cwd)));
            Launch { query, cwd, repo, last_fetch_ms }
        }
        Link::InstallPlugin { plugin, marketplace } => Launch {
            query: Some(format!("/plugin install {plugin} --marketplace {marketplace}")),
            cwd: home(),
            repo: None,
            last_fetch_ms: None,
        },
    };
    let terminal = detect();
    match launch_in(terminal, &exe.to_string_lossy(), &launch) {
        Ok(true) => 0,
        Ok(false) => {
            eprintln!("Failed to open a terminal. Make sure a supported terminal emulator is installed.");
            1
        }
        Err(message) => {
            eprintln!("Deep link error: {message}");
            1
        }
    }
}

fn home() -> String {
    crate::platform::home_dir().unwrap_or_default().to_string_lossy().into_owned()
}

fn resolve_open(cwd: Option<String>, repo: Option<String>) -> (String, Option<String>) {
    if let Some(cwd) = cwd {
        return (cwd, None);
    }
    if let Some(repo) = repo {
        let paths = crate::config::read_global_root()
            .get("githubRepoPaths")
            .and_then(|paths| paths.get(repo.to_lowercase()))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(clone) = paths.iter().filter_map(serde_json::Value::as_str).find(|path| Path::new(path).exists()) {
            return (clone.to_string(), Some(repo));
        }
    }
    (home(), None)
}

fn last_fetch_ms(cwd: &Path) -> Option<i64> {
    let git_dir = super::git_dir(cwd)?;
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|text| git_dir.join(text.trim()));
    let mtime = |dir: &Path| {
        let modified = std::fs::metadata(dir.join("FETCH_HEAD")).ok()?.modified().ok()?;
        let ms = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_millis() as i64,
            Err(before) => -(before.duration().as_millis() as i64),
        };
        Some(ms)
    };
    match (mtime(&git_dir), common.as_deref().and_then(mtime)) {
        (Some(own), Some(common)) => Some(own.max(common)),
        (own, common) => own.or(common),
    }
}

fn run(program: &str, args: &[String], timeout: Option<Duration>) -> (i32, String) {
    let Ok(mut child) = crate::platform::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return (1, String::new());
    };
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                let _ = child.kill();
                let _ = child.wait();
                return (1, String::new());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return (1, String::new()),
        }
    }
    match child.wait_with_output() {
        Ok(output) => (output.status.code().unwrap_or(1), String::from_utf8_lossy(&output.stdout).into_owned()),
        Err(_) => (1, String::new()),
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn detect() -> &'static Terminal {
    let configured = crate::config::read_global_root()
        .get("deepLinkTerminal")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if let Some(found) = configured.and_then(|app| TERMINALS.iter().find(|terminal| terminal.app == app)) {
        return found;
    }
    if let Some(program) = crate::runtime_env::var("TERM_PROGRAM").ok().filter(|program| !program.is_empty()) {
        let lower = program.to_lowercase();
        let program = lower.strip_suffix(".app").unwrap_or(&lower);
        if let Some(found) = TERMINALS.iter().find(|terminal| {
            terminal.app.to_lowercase() == program
                || terminal.name.to_lowercase() == program
                || terminal.aliases.contains(&program)
        }) {
            return found;
        }
    }
    for terminal in &TERMINALS {
        let query = format!("kMDItemCFBundleIdentifier == \"{}\"", terminal.bundle_id);
        let (code, stdout) = run("mdfind", &[query], Some(Duration::from_secs(5)));
        if code == 0 && !stdout.trim().is_empty() {
            return terminal;
        }
    }
    for terminal in &TERMINALS {
        let (code, _) = run("ls", &[format!("/Applications/{}.app", terminal.app)], Some(Duration::from_secs(1)));
        if code == 0 {
            return terminal;
        }
    }
    TERMINAL_APP
}

fn plain_args(launch: &Launch) -> Vec<String> {
    let mut args = vec!["--deep-link-origin".to_string()];
    if let Some(repo) = &launch.repo {
        args.push(format!("--deep-link-repo={repo}"));
        if let Some(ms) = launch.last_fetch_ms {
            args.push(format!("--deep-link-last-fetch={ms}"));
        }
    }
    if let Some(query) = &launch.query {
        args.push(format!("--prefill={query}"));
    }
    args
}

fn shell_safe_args(launch: &Launch) -> Vec<String> {
    let encode = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes());
    let mut args = vec!["--deep-link-origin".to_string()];
    if let Some(repo) = &launch.repo {
        args.push(format!("--deep-link-repo={repo}"));
    }
    if let Some(ms) = launch.last_fetch_ms {
        args.push(format!("--deep-link-last-fetch={ms}"));
    }
    args.push(format!("--deep-link-cwd-b64={}", encode(&launch.cwd)));
    if let Some(query) = &launch.query {
        args.push(format!("--prefill-b64={}", encode(query)));
    }
    args
}

fn shell_command(exe: &str, launch: &Launch) -> Result<String, String> {
    let args = shell_safe_args(launch).join(" ");
    if !args.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '/' | '.' | '_' | '=' | '-')) {
        return Err(format!("Internal error: shell-safe args contain metacharacters: {args}"));
    }
    if !exe.is_empty() && exe.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-')) {
        return Ok(format!("{exe} {args}"));
    }
    if exe.contains(['\'', '\\', '!', '$', '\n']) {
        return Err(format!("Deep-link launch unsupported: the mikmik binary path \"{exe}\" contains a single quote, backslash, exclamation mark, dollar sign, or newline, which cannot be portably quoted for every login shell. Reinstall mikmik to a path without these characters to use deep links with iTerm2 or Terminal.app."));
    }
    Ok(format!("'{exe}' {args}"))
}

fn applescript_string(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    format!("\"{escaped}\"")
}

fn launch_in(terminal: &Terminal, exe: &str, launch: &Launch) -> Result<bool, String> {
    let cwd = launch.cwd.as_str();
    let opened = match terminal.app {
        "iTerm" => {
            let script = format!(
                "tell application \"iTerm\"\n  if running then\n    create window with default profile\n  else\n    activate\n  end if\n  tell current session of current window\n    write text {}\n  end tell\nend tell",
                applescript_string(&shell_command(exe, launch)?),
            );
            run("osascript", &strings(&["-e", script.as_str()]), None).0 == 0
        }
        "Terminal" => {
            let script = format!(
                "tell application \"Terminal\"\n  do script {}\n  activate\nend tell",
                applescript_string(&shell_command(exe, launch)?),
            );
            return Ok(run("osascript", &strings(&["-e", script.as_str()]), None).0 == 0);
        }
        "Ghostty" => {
            let mut args = strings(&["-na", terminal.app, "--args", "--window-save-state=never"]);
            args.push(format!("--working-directory={cwd}"));
            args.extend(strings(&["-e", exe]));
            args.extend(shell_safe_args(launch));
            run("open", &args, None).0 == 0
        }
        "Alacritty" => {
            let mut args = strings(&["-na", terminal.app, "--args", "--working-directory", cwd, "-e", exe]);
            args.extend(plain_args(launch));
            run("open", &args, None).0 == 0
        }
        "kitty" => {
            let mut args = strings(&["-na", terminal.app, "--args", "--directory", cwd, exe]);
            args.extend(plain_args(launch));
            run("open", &args, None).0 == 0
        }
        "WezTerm" => {
            let mut args = strings(&["-na", terminal.app, "--args", "start", "--cwd", cwd, "--", exe]);
            args.extend(plain_args(launch));
            run("open", &args, None).0 == 0
        }
        _ => false,
    };
    if opened {
        return Ok(true);
    }
    launch_in(TERMINAL_APP, exe, launch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch { query: Some("fix it".into()), cwd: "/tmp/w".into(), repo: Some("acme/app".into()), last_fetch_ms: Some(7) }
    }

    #[test]
    fn plain_and_shell_safe_args_differ_in_encoding() {
        assert_eq!(plain_args(&launch()), ["--deep-link-origin", "--deep-link-repo=acme/app", "--deep-link-last-fetch=7", "--prefill=fix it"]);
        assert_eq!(
            shell_safe_args(&launch()),
            ["--deep-link-origin", "--deep-link-repo=acme/app", "--deep-link-last-fetch=7", "--deep-link-cwd-b64=L3RtcC93", "--prefill-b64=Zml4IGl0"],
        );
    }

    #[test]
    fn shell_commands_quote_odd_binary_paths() {
        assert!(shell_command("/usr/local/bin/claude", &launch()).unwrap().starts_with("/usr/local/bin/claude --deep-link-origin "));
        assert!(shell_command("/Apps/My Claude/claude", &launch()).unwrap().starts_with("'/Apps/My Claude/claude' "));
        assert!(shell_command("/a$b/claude", &launch()).is_err());
        assert_eq!(applescript_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }
}
