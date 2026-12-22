mod prompt;

use base64::Engine;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const SETUP_HELP: &str = include_str!("../../assets/subhelp/self_hosted_runner_setup.txt");
const DOCTOR_HELP: &str = include_str!("../../assets/subhelp/self_hosted_runner_doctor.txt");
const SETUP_PROMPT: &str = "Start the self-hosted runner setup wizard. Greet me and begin Phase 1 (an environment and its key). Walk me through one step at a time.";
const SETUP_PROMPT_KEY_SAVED: &str = "Start the self-hosted runner setup. My environment exists and its key is saved, so begin at Phase 1, step 2, and walk me through one step at a time.";
const DOCTOR_PROMPT: &str = "Start the self-hosted runner doctor wizard. Greet me, then ask me to describe the symptom or pick from the diagnostic categories. Work through it one step at a time.";
const GO_ON_WITHOUT: &str = "or type help and press Enter to go on without it.";
const SETUP_TOOLS: &str = "Bash,Read,Write,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,self_hosted_runner_get_pool,self_hosted_runner_list_runners,self_hosted_runner_list_secrets,self_hosted_runner_read_health,self_hosted_runner_read_metrics,self_hosted_runner_spawn_local,self_hosted_runner_tail_log";

const DOCTOR_TOOLS: &str = "Bash,Read,Write,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,self_hosted_runner_get_pool,self_hosted_runner_list_runners,self_hosted_runner_list_sessions,self_hosted_runner_list_secrets,self_hosted_runner_read_health,self_hosted_runner_read_metrics,self_hosted_runner_tail_log,self_hosted_runner_requeue_session";

pub(super) fn wizard_tools(which: &str) -> Option<&'static str> {
    match which {
        "setup" => Some(SETUP_TOOLS),
        "doctor" => Some(DOCTOR_TOOLS),
        _ => None,
    }
}

fn key_rules(root: &str) -> [String; 2] {
    ["Read", "Edit"].map(|tool| format!("{tool}({root}claude-runner-*.key)"))
}

fn setup_args(system: String) -> Vec<String> {
    let mut argv = vec!["--append-system-prompt".to_string(), system, "--permission-mode".into(), "default".into()];
    argv.extend(key_rules("~/").into_iter().chain(key_rules("//**/")).map(|rule| format!("--disallowedTools={rule}")));
    argv.extend(["--settings".to_string(), serde_json::json!({"permissions": {"deny": key_rules("~/")}}).to_string()]);
    argv
}

#[derive(Debug, PartialEq)]
struct Saved {
    environment_id: String,
    file: String,
}

#[derive(Debug, PartialEq)]
enum Step {
    Skip,
    Help,
    Saved(Saved),
    Again(String),
}

enum Asked {
    Saved(Saved),
    Without,
    Quit,
}

fn token_payload(token: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 || parts[1].is_empty() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts[1].trim_end_matches('=')).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()?.as_object().cloned()
}

fn environment_id(key: &str) -> Option<String> {
    let word = |segment: &str| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let rest = key.strip_prefix("sk-ant-")?;
    let role_end = rest.find(|c: char| !c.is_ascii_lowercase())?;
    let token = rest[role_end..].strip_prefix('-').filter(|_| role_end > 0)?;
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 || !segments.iter().all(|segment| word(segment)) {
        return None;
    }
    let payload = token_payload(token)?;
    if payload.get("ccr:role").and_then(serde_json::Value::as_str) != Some("pool_member") {
        return None;
    }
    let pool = payload.get("ccr:pool_id")?.as_str()?;
    let id = pool.strip_prefix("ccpool_")?;
    (6..=64).contains(&id.len()).then_some(())?;
    id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_').then(|| pool.to_string())
}

fn private(file: &std::fs::File) -> bool {
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    file.metadata().is_ok_and(|meta| meta.permissions().mode() & 0o77 == 0)
}

fn save_key(home: &Path, key: &str) -> Result<Saved, String> {
    let Some(environment_id) = environment_id(key) else {
        return Err("That doesn\u{2019}t look like a complete environment key. Paste it again,".into());
    };
    let tail: String = environment_id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    let name = format!("claude-runner-{tail}.key");
    let path = home.join(&name);
    let shown = format!("~/{name}");
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(mut file) => {
            if !private(&file) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(format!("Couldn\u{2019}t make {shown} private, so the key wasn\u{2019}t saved. Check that your home folder\u{2019}s disk keeps file permissions, then paste the key again,"));
            }
            if file.write_all(format!("{key}\n").as_bytes()).is_err() {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(format!("Couldn\u{2019}t save the key in {shown}. Check that you can write to your home folder, then paste the key again,"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let holds = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
                .open(&path)
                .ok()
                .and_then(|mut file| {
                    let mut text = String::new();
                    file.read_to_string(&mut text).ok()?;
                    (text.trim() == key && private(&file)).then_some(())
                });
            if holds.is_none() {
                return Err(format!("{shown} already exists and can\u{2019}t be used for this key. Move or delete it, then paste the key again,"));
            }
        }
        Err(_) => return Err(format!("Couldn\u{2019}t save the key in {shown}. Check that you can write to your home folder, then paste the key again,")),
    }
    Ok(Saved { environment_id, file: shown })
}

fn step(home: &Path, line: &str) -> Step {
    let typed = line.trim();
    if typed.is_empty() {
        return Step::Skip;
    }
    if typed.to_lowercase() == "help" {
        return Step::Help;
    }
    match save_key(home, typed) {
        Ok(saved) => Step::Saved(saved),
        Err(why) => Step::Again(format!("{why} {GO_ON_WITHOUT}")),
    }
}

struct HiddenLines<R: Read> {
    input: R,
    last_cr: bool,
}

enum Typed {
    Line(String),
    End,
    Interrupt,
}

impl<R: Read> HiddenLines<R> {
    fn byte(&mut self) -> Option<u8> {
        let mut one = [0u8; 1];
        loop {
            match self.input.read(&mut one) {
                Ok(0) => return None,
                Ok(_) => return Some(one[0]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    fn next_line(&mut self) -> Typed {
        let mut line: Vec<u8> = Vec::new();
        loop {
            let Some(byte) = self.byte() else { return Typed::End };
            let after_cr = std::mem::replace(&mut self.last_cr, false);
            match byte {
                b'\n' if after_cr => {}
                b'\r' | b'\n' => {
                    self.last_cr = byte == b'\r';
                    return Typed::Line(String::from_utf8_lossy(&line).into_owned());
                }
                0x03 => return Typed::Interrupt,
                0x04 if line.is_empty() => return Typed::End,
                0x7f | 0x08 => {
                    while line.pop().is_some_and(|last| last & 0xc0 == 0x80) {}
                }
                0x15 => line.clear(),
                0x1b => self.skip_escape(),
                byte if byte < 0x20 => {}
                byte => line.push(byte),
            }
        }
    }

    fn skip_escape(&mut self) {
        match self.byte() {
            Some(b'[') => while self.byte().is_some_and(|byte| !(0x40..=0x7e).contains(&byte)) {},
            Some(b'O') => {
                self.byte();
            }
            _ => {}
        }
    }
}

fn ask_for_key(origin: &str) -> Asked {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && std::io::stderr().is_terminal()) {
        return Asked::Without;
    }
    let raw = crate::daemon_client::enable_raw_mode();
    eprintln!(
        "A self-hosted runner needs an environment and its key.\nIf you already have an environment key, paste it here and press Enter. Otherwise:\n\n1. In a browser, open {origin}/admin-settings/cloud-environments and\n   make sure the Allow self-hosted environments setting is on.\n2. In the Self-hosted environments section, click New, enter a name, and click Create.\n3. Click Copy environment key, paste the key here, and press Enter.\n\nNothing shows as you paste, and the key isn\u{2019}t sent to MikMik.\n\nIf the key is in a file, you\u{2019}ve lost it, or you\u{2019}d like help from MikMik,\ntype help and press Enter."
    );
    let home = crate::platform::home_dir().unwrap_or_default();
    let mut lines = HiddenLines { input: std::io::stdin().lock(), last_cr: false };
    let asked = loop {
        match lines.next_line() {
            Typed::Interrupt => break Asked::Quit,
            Typed::End => break Asked::Without,
            Typed::Line(line) => match step(&home, &line) {
                Step::Skip => {}
                Step::Help => break Asked::Without,
                Step::Again(text) => eprintln!("{text}"),
                Step::Saved(saved) => {
                    eprintln!(
                        "Saved the key in {}. If the browser still shows the key, check the box\nthat says it\u{2019}s saved, and click Finish or Done. From here on, what you type goes to MikMik,\nso don\u{2019}t paste the key again.",
                        saved.file
                    );
                    break Asked::Saved(saved);
                }
            },
        }
    };
    if raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    if matches!(asked, Asked::Without) {
        eprintln!("Going on without a key. From here on, what you type goes to MikMik, so don\u{2019}t paste the key.");
    }
    asked
}

pub async fn run(which: &str, args: &[String]) -> i32 {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{}", if which == "setup" { SETUP_HELP } else { DOCTOR_HELP });
        return 0;
    }
    // `s = e.length > 0 ? null : await f(...)`: only a bare `setup` asks.
    let origin = crate::mcp_login::connectors::claude_ai_origin();
    let saved = if which == "setup" && args.is_empty() {
        match ask_for_key(&origin) {
            Asked::Quit => return 130,
            Asked::Saved(saved) => Some(saved),
            Asked::Without => None,
        }
    } else {
        None
    };
    if let Some(refusal) = crate::startup_guards::tool_list_swallowed_prompt(args) {
        eprintln!("{refusal}");
        return 1;
    }
    let prompt = match (which, &saved) {
        ("setup", Some(_)) => SETUP_PROMPT_KEY_SAVED,
        ("setup", None) => SETUP_PROMPT,
        _ => DOCTOR_PROMPT,
    };
    let mut argv = vec![format!("--self-hosted-runner-wizard={which}")];
    if !crate::startup_guards::has_prompt(args) {
        argv.push(prompt.to_string());
    }
    let system = (which == "setup").then(|| prompt::system_prompt(&origin, saved.as_ref()));
    match &system {
        Some(system) => argv.extend(setup_args(system.clone())),
        None => argv.extend(["--permission-mode".to_string(), "default".to_string()]),
    }
    argv.extend(args.iter().cloned());
    if let (Some(system), true) = (&system, crate::runtime_env::var("DEBUG").is_ok_and(|v| !v.is_empty())) {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let shown: Vec<String> = std::iter::once(exe).chain(argv.iter().map(|arg| if arg == system { format!("<{} chars>", system.encode_utf16().count()) } else { arg.clone() })).collect();
        eprintln!("[self-hosted-runner:setup] spawning: {}", serde_json::json!({"argv": shown}));
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("[self-hosted-runner:{which}] failed to spawn child: cannot find this program");
        return 1;
    };
    let status = match crate::platform::command(exe).args(&argv).status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("[self-hosted-runner:{which}] failed to spawn child: {error}");
            return 1;
        }
    };
    use std::os::unix::process::ExitStatusExt;
    if !status.success() {
        let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "(null)".into());
        let signal = status.signal().map(|s| format!(", signal {}", signal_name(s))).unwrap_or_default();
        eprintln!("[self-hosted-runner:{which}] child exited with status {code}{signal}");
    }
    if which == "setup" {
        eprintln!("[self-hosted-runner:setup] To continue setup, re-run `mikmik self-hosted-runner setup` \u{2014} resuming the session with `mikmik --resume`/`-c` will not re-enable the setup tools.");
    } else {
        eprintln!("[self-hosted-runner:doctor] To continue diagnosis, re-run `mikmik self-hosted-runner doctor` \u{2014} resuming the session with `mikmik --resume`/`-c` will not re-enable the doctor tools.");
    }
    status.code().unwrap_or(1)
}

fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        9 => "SIGKILL",
        15 => "SIGTERM",
        _ => return signal.to_string(),
    }
    .to_string()
}

pub fn work_look(args: &[String]) -> i32 {
    let list: Option<Vec<serde_json::Value>> = args.first().and_then(|text| serde_json::from_str(text).ok());
    let valid = list.as_ref().is_some_and(|entries| {
        entries.iter().all(|entry| {
            entry.get("path").is_some_and(|v| v.is_string())
                && entry.get("commit").is_none_or(|v| v.is_string())
                && entry.get("branch").is_none_or(|v| v.is_string())
                && entry.get("tipsOnStdin").is_none_or(|v| *v == serde_json::Value::Bool(true))
        })
    });
    if !valid {
        return 2;
    }
    eprintln!("work-look: the checkout check is not available in this build");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(payload: serde_json::Value) -> String {
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
        format!("sk-ant-pool-eyJhbGciOiJFUzI1NiJ9.{body}.c2lnbmF0dXJl")
    }

    #[test]
    fn a_pasted_key_is_saved_privately_under_its_environment() {
        let home = std::env::temp_dir().join(format!("claude-setup-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let member = key(serde_json::json!({"ccr:role": "pool_member", "ccr:pool_id": "ccpool_01abcDEF123456"}));
        assert_eq!(step(&home, "  "), Step::Skip);
        assert_eq!(step(&home, " HELP "), Step::Help);
        let saved = Step::Saved(Saved { environment_id: "ccpool_01abcDEF123456".into(), file: "~/claude-runner-123456.key".into() });
        assert_eq!(step(&home, &format!(" {member} ")), saved);
        let path = home.join("claude-runner-123456.key");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{member}\n"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(step(&home, &member), saved);
        let other = key(serde_json::json!({"ccr:role": "pool_member", "ccr:pool_id": "ccpool_99zzz123456"}));
        assert_eq!(
            step(&home, &other),
            Step::Again(format!("~/claude-runner-123456.key already exists and can\u{2019}t be used for this key. Move or delete it, then paste the key again, {GO_ON_WITHOUT}"))
        );
        let incomplete = format!("That doesn\u{2019}t look like a complete environment key. Paste it again, {GO_ON_WITHOUT}");
        assert_eq!(step(&home, &key(serde_json::json!({"ccr:role": "runner", "ccr:pool_id": "ccpool_01abcDEF123456"}))), Step::Again(incomplete.clone()));
        assert_eq!(step(&home, &key(serde_json::json!({"ccr:role": "pool_member", "ccr:pool_id": "ccpool_abc"}))), Step::Again(incomplete.clone()));
        assert_eq!(step(&home, member.rsplit_once('.').unwrap().0), Step::Again(incomplete));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_setup_can_spawn_and_only_doctor_can_requeue() {
        let has = |wizard, tool| wizard_tools(wizard).unwrap().split(',').any(|name| name == tool);
        assert!(has("setup", "self_hosted_runner_spawn_local"));
        assert!(!has("doctor", "self_hosted_runner_spawn_local"));
        assert!(has("doctor", "self_hosted_runner_requeue_session"));
        assert!(!has("setup", "self_hosted_runner_requeue_session"));
        assert_eq!(wizard_tools("other"), None);
    }

    #[test]
    fn the_setup_wizard_gets_its_system_prompt_tools_and_key_deny_rules() {
        use sha2::Digest;
        let digest = |text: &str| sha2::Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let fresh = prompt::system_prompt("https://claude.ai", None);
        assert_eq!(fresh.encode_utf16().count(), 10877);
        assert_eq!(digest(&fresh), "09b1c5da66256f35613d5b554be49cd5d3f55dd103d5f3d5988401a1097f1afe");
        let saved = Saved { environment_id: "ccpool_01abcDEF123456".into(), file: "~/claude-runner-123456.key".into() };
        let resumed = prompt::system_prompt("https://claude.ai", Some(&saved));
        assert_eq!(digest(&resumed), "a1c470ebed6555bbf6d9f052e28011f1c9cde59007314a5f9b5af5511f319b68");
        assert!(resumed.contains("which saved the key in `~/claude-runner-123456.key`, which you cannot read and do not need to. Its **Environment ID** is `ccpool_01abcDEF123456`."));
        assert_eq!(
            setup_args("SYSTEM".into()),
            [
                "--append-system-prompt",
                "SYSTEM",
                "--permission-mode",
                "default",
                "--disallowedTools=Read(~/claude-runner-*.key)",
                "--disallowedTools=Edit(~/claude-runner-*.key)",
                "--disallowedTools=Read(//**/claude-runner-*.key)",
                "--disallowedTools=Edit(//**/claude-runner-*.key)",
                "--settings",
                r#"{"permissions":{"deny":["Read(~/claude-runner-*.key)","Edit(~/claude-runner-*.key)"]}}"#,
            ]
        );
    }

    #[test]
    fn hidden_lines_edit_and_end_as_readline_does() {
        let mut lines = HiddenLines { input: &b"ab\x7fc\r\n\x1b[200~xy\x1b[201~\rq\x15z\n\x03"[..], last_cr: false };
        assert!(matches!(lines.next_line(), Typed::Line(line) if line == "ac"));
        assert!(matches!(lines.next_line(), Typed::Line(line) if line == "xy"));
        assert!(matches!(lines.next_line(), Typed::Line(line) if line == "z"));
        assert!(matches!(lines.next_line(), Typed::Interrupt));
        let mut ended = HiddenLines { input: &b"\x04"[..], last_cr: false };
        assert!(matches!(ended.next_line(), Typed::End));
    }

    #[test]
    fn arguments_that_carry_a_prompt_keep_it_and_others_get_the_wizards() {
        let has = |args: &[&str]| crate::startup_guards::has_prompt(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert!(!has(&[]));
        assert!(has(&["fix the runner"]));
        assert!(has(&["go"]));
        assert!(!has(&["--model", "haiku"]));
        assert!(has(&["--model", "haiku", "check the runner"]));
        assert!(!has(&["--model", "haiku", "go"]));
        assert!(!has(&["-p"]), "--print alone carries no prompt");
    }
}
