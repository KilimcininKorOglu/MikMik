use crate::config::{config_dir, VERSION};
use crate::daemon_client;
use serde_json::{json, Map, Value};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

const HELP_HEAD: &str = "Usage: mikmik daemon [subcommand] [options]

Service lifecycle:
  run [json-path]   Run the supervisor in the foreground (default when piped)
  status            Show daemon pid, version, uptime
  logs              Tail the daemon log (Ctrl-C to stop)
  uninstall         Remove the background service (launchctl/systemd)
  stop              Shut down the supervisor and terminate background sessions
                      --any           also stop a transient (non-service) daemon
                      --keep-workers  leave detached sessions running
";
const HELP_INSTALL_DISABLED: &str = "
  Service install is disabled in this version \u{2014} the daemon runs on demand and
  exits once no client is connected and no background session is running.

  Idle background sessions usually stop after about an hour. A session you
  moved to the background with \u{2190} before typing anything usually stops after
  about 5 minutes, or right away if you exit agent view.
";
const HELP_OPTIONS: &str = "
Options:
  --json-path <p>   Config file (default: ~/.claude/daemon.json)
  --log-file <p>    Log file (default: ~/.claude/daemon.log)
  --help, -h        Show this help
";
const KNOWN: [&str; 13] = [
    "run", "install", "uninstall", "start", "stop", "restart", "status", "logs", "log", "list", "scheduled",
    "remote-control", "hub",
];
const NEXT_START: &str = "note: the next `mikmik agents` or `mikmik --bg` will start a new one";

fn help() -> String {
    format!("{HELP_HEAD}{HELP_INSTALL_DISABLED}{HELP_OPTIONS}")
}

pub fn fast_path(args: &[String]) -> Option<&[String]> {
    let skip = args
        .iter()
        .take_while(|arg| matches!(arg.as_str(), "--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions"))
        .count();
    (args.get(skip).map(String::as_str) == Some("daemon")).then(|| &args[skip + 1..])
}

fn disabled(label: &str) -> Option<String> {
    crate::agentview::disabled_by(label, None, None)
}

pub fn hint(sub: &str) -> String {
    if disabled("daemon").is_some() {
        String::new()
    } else {
        format!(" \u{2014} run 'mikmik daemon {sub}'")
    }
}

pub fn spawned_by() -> Value {
    let args: Vec<String> = crate::argv::args().skip(1).collect();
    let label = if args.first().map(String::as_str) == Some("agents") {
        "claude agents"
    } else if args.iter().any(|arg| arg == "--bg") {
        "claude --bg"
    } else {
        "claude"
    };
    let cwd = std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default();
    json!({"label": label, "cwd": cwd, "pid": std::process::id()})
}

#[derive(Debug, PartialEq)]
struct Parsed {
    sub: String,
    json_path: PathBuf,
    log_path: PathBuf,
    origin: Option<&'static str>,
    spawned_by: Option<Value>,
    rest: Vec<String>,
}

fn origin_value(text: &str) -> Option<&'static str> {
    match text {
        "service" => Some("service"),
        "transient" | "auto" => Some("transient"),
        "foreground" => Some("foreground"),
        _ => None,
    }
}

fn spawned_by_value(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text).ok()?;
    let label = value.get("label")?.as_str()?;
    let cwd = value.get("cwd")?.as_str()?;
    let pid = value.get("pid").filter(|pid| pid.is_number())?;
    Some(json!({"label": label, "cwd": cwd, "pid": pid}))
}

fn parse(args: &[String], stdin_tty: bool) -> Parsed {
    let mut json_path = config_dir().join("daemon.json");
    let mut json_given = false;
    let mut log_path = config_dir().join("daemon.log");
    let mut origin = None;
    let mut spawned = None;
    let mut used = vec![false; args.len()];
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        // The value of a spaced option, when one follows.
        let value = args.get(index + 1).map(String::as_str).filter(|value| !value.is_empty());
        let mut pair = false;
        if let (true, Some(value)) = (arg == "--json-path", value) {
            json_path = PathBuf::from(value);
            json_given = true;
            pair = true;
        } else if let Some(value) = arg.strip_prefix("--json-path=") {
            json_path = PathBuf::from(value);
            json_given = true;
        } else if let (true, Some(value)) = (arg == "--log-file", value) {
            log_path = PathBuf::from(value);
            pair = true;
        } else if let Some(value) = arg.strip_prefix("--log-file=") {
            log_path = PathBuf::from(value);
        } else if let (true, Some(value)) = (arg == "--origin", value) {
            origin = origin_value(value);
            pair = true;
        } else if let Some(value) = arg.strip_prefix("--origin=") {
            origin = origin_value(value);
        } else if let (true, Some(value)) = (arg == "--spawned-by", value) {
            spawned = spawned_by_value(value);
            pair = true;
        } else {
            index += 1;
            continue;
        }
        used[index] = true;
        if pair {
            index += 1;
            used[index] = true;
        }
        index += 1;
    }
    let left: Vec<String> = args.iter().zip(&used).filter(|(_, used)| !**used).map(|(arg, _)| arg.clone()).collect();
    let parsed = |sub: &str, json_path: PathBuf, rest: Vec<String>| Parsed {
        sub: sub.to_string(),
        json_path,
        log_path: log_path.clone(),
        origin,
        spawned_by: spawned.clone(),
        rest,
    };
    let Some(at) = left.iter().position(|arg| !arg.starts_with('-')) else {
        return parsed(if stdin_tty { "hub" } else { "run" }, json_path, left);
    };
    let word = left[at].as_str();
    if !KNOWN.contains(&word) {
        if !word.contains(['.', '/', '\\', '~']) {
            return parsed(word, json_path, Vec::new());
        }
        let path = if json_given { json_path } else { PathBuf::from(word) };
        return parsed("run", path, Vec::new());
    }
    let rest: Vec<String> = left[..at].iter().chain(&left[at + 1..]).cloned().collect();
    if word == "run" && !json_given {
        if let Some(path) = rest.iter().find(|arg| !arg.starts_with('-')) {
            json_path = PathBuf::from(path);
        }
    }
    parsed(word, json_path, rest)
}

fn extra_arguments(rest: &[String], allowed: &[&str]) -> Option<String> {
    let mut extra = Vec::new();
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        if allowed.contains(&arg)
            || matches!(arg, "--debug" | "-d" | "--debug-to-stderr" | "-d2e")
            || arg.starts_with("--debug=")
            || arg.starts_with("--debug-file=")
        {
            index += 1;
            continue;
        }
        if arg == "--debug-file" && index + 1 < rest.len() {
            index += 2;
            continue;
        }
        extra.push(arg);
        index += 1;
    }
    (!extra.is_empty()).then(|| format!("warning: extra arguments ignored: {}", extra.join(" ")))
}

fn warn_extra(rest: &[String], allowed: &[&str]) {
    if let Some(warning) = extra_arguments(rest, allowed) {
        eprintln!("{warning}");
    }
}

fn plural(count: u64, word: &str) -> String {
    if count == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

pub fn main(args: &[String]) -> i32 {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        if let Some(message) = disabled("daemon") {
            eprintln!("{message}");
            return 1;
        }
        println!("{}", help());
        return 0;
    }
    let parsed = parse(args, std::io::stdin().is_terminal());
    let sub = if parsed.sub == "hub" { "status" } else { parsed.sub.as_str() };
    if !matches!(sub, "run" | "status" | "stop" | "uninstall") {
        if let Some(message) = disabled("daemon") {
            eprintln!("{message}");
            return 1;
        }
    }
    let rest = &parsed.rest;
    match sub {
        // `scheduled list|remove` stay available to clean up what an earlier
        // build configured (`isScheduledCleanup`).
        "scheduled" if scheduled_cleanup(rest) => scheduled(rest, &parsed.json_path),
        "list" | "scheduled" | "remote-control" => {
            eprintln!("'daemon {sub}' is not available in this environment.");
            1
        }
        "run" => {
            if disabled("daemon").is_some() {
                eprintln!("mikmik daemon: background agents disabled (3P/opt-out)");
                return 0;
            }
            crate::bg_service::run(parsed.origin.unwrap_or("foreground"), parsed.spawned_by.clone())
        }
        "install" | "start" | "restart" => {
            warn_extra(rest, &[]);
            eprintln!(
                "`mikmik daemon {sub}` is disabled in this version \u{2014} the daemon runs on demand and exits once no client is connected and no background session is running."
            );
            1
        }
        "uninstall" => {
            warn_extra(rest, &[]);
            let home = crate::platform::home_dir().unwrap_or_default();
            let uid = crate::platform::getuid().unwrap_or(0);
            let config_home = crate::runtime_env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()).map(PathBuf::from);
            let mut run = |argv: &[String]| {
                let mut command = crate::platform::command(&argv[0]);
                crate::sandbox::helper_env::launch_desktop(&mut command);
                command.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|_| ())
            };
            match uninstall_service(&home, uid, config_home.as_deref(), &mut run) {
                Ok(()) => {
                    println!("uninstalled");
                    0
                }
                Err(error) => {
                    eprintln!("uninstall failed: {error}");
                    1
                }
            }
        }
        "stop" => stop(rest),
        "status" => {
            warn_extra(rest, &[]);
            status()
        }
        "logs" | "log" => {
            warn_extra(rest, &[]);
            logs(&parsed.log_path)
        }
        _ => {
            eprintln!("unknown subcommand: {sub}");
            eprintln!();
            eprintln!("{}", help());
            1
        }
    }
}

const SERVICE_LABEL: &str = "com.anthropic.claude-daemon";

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(unused_variables))]
fn uninstall_service(home: &Path, uid: u32, config_home: Option<&Path>, run: &mut dyn FnMut(&[String]) -> std::io::Result<()>) -> Result<(), String> {
    let remove = |path: &Path| match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    };
    #[cfg(target_os = "macos")]
    {
        let _ = (config_home, &remove);
        let _ = run(&["launchctl".to_string(), "bootout".to_string(), format!("gui/{uid}/{SERVICE_LABEL}")]);
        remove(&home.join("Library").join("LaunchAgents").join(format!("{SERVICE_LABEL}.plist")))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = uid;
        let unit = format!("{SERVICE_LABEL}.service");
        let _ = run(&["systemctl".into(), "--user".into(), "disable".into(), "--now".into(), unit.clone()]);
        let config = config_home.map(Path::to_path_buf).unwrap_or_else(|| home.join(".config"));
        remove(&config.join("systemd").join("user").join(&unit))?;
        let _ = run(&["systemctl".into(), "--user".into(), "daemon-reload".into()]);
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = &remove;
        Err(format!("service uninstall not available on {}", if cfg!(windows) { "win32" } else { std::env::consts::OS }))
    }
}

fn action_index(rest: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < rest.len() {
        let arg = rest[index].as_str();
        if !arg.starts_with('-') {
            return Some(index);
        }
        if arg != "--json" && arg.starts_with("--") && !arg.contains('=') {
            index += 1;
        }
        index += 1;
    }
    None
}

fn scheduled_cleanup(rest: &[String]) -> bool {
    action_index(rest).is_none_or(|index| matches!(rest[index].as_str(), "list" | "remove"))
}

fn scheduled_args(rest: &[String]) -> Result<(bool, Option<String>, bool), String> {
    let expected = "expected: mikmik daemon scheduled <add|remove|list>";
    let at = action_index(rest);
    let remove = match at.map(|index| rest[index].as_str()) {
        None | Some("list") => false,
        Some("remove") => true,
        Some(other) => return Err(format!("unknown action '{other}' \u{2014} {expected}")),
    };
    let others: Vec<&String> = rest.iter().enumerate().filter(|(index, _)| Some(*index) != at).map(|(_, arg)| arg).collect();
    let mut target = None;
    let mut json = false;
    let mut index = 0;
    while index < others.len() {
        let arg = others[index].as_str();
        if arg == "--json" {
            json = true;
        } else if let Some(flag) = arg.strip_prefix("--") {
            let name = flag.split_once('=').map_or(flag, |(name, _)| name);
            if matches!(name, "add" | "remove") {
                return Err(format!("'{arg}' is no longer supported \u{2014} use: mikmik daemon scheduled <add|remove|list>"));
            }
            if !flag.contains('=') {
                index += 1;
            }
        } else if remove && target.is_none() {
            target = Some(arg.to_string());
        } else {
            return Err(format!("unknown option '{arg}' \u{2014} {expected}"));
        }
        index += 1;
    }
    Ok((remove, target, json))
}

fn print_entries(rows: &[[String; 4]]) {
    if rows.is_empty() {
        println!("(no entries)");
        return;
    }
    let header = ["kind", "name/id", "dir", "extra"].map(str::to_string);
    let width = |text: &str| bun_width::StringWidth::width(text);
    let widths: Vec<usize> =
        (0..4).map(|column| rows.iter().map(|row| width(&row[column])).chain([header[column].len()]).max().unwrap_or(0)).collect();
    let line = |row: &[String; 4]| {
        row.iter()
            .enumerate()
            .map(|(column, cell)| format!("{cell}{}", " ".repeat(widths[column].saturating_sub(width(cell)))))
            .collect::<Vec<_>>()
            .join("  ")
    };
    println!("{}", line(&header));
    println!("{}", widths.iter().map(|width| "-".repeat(*width)).collect::<Vec<_>>().join("  "));
    for row in rows {
        println!("{}", line(row));
    }
}

fn scheduled(rest: &[String], json_path: &Path) -> i32 {
    let fail = |message: String| {
        eprintln!("{message}");
        1
    };
    let (remove, target, json) = match scheduled_args(rest) {
        Ok(parsed) => parsed,
        Err(message) => return fail(message),
    };
    match remove {
        true => {
            let Some(id) = target else { return fail("usage: mikmik daemon scheduled remove <task-id>".into()) };
            match crate::daemon::config::remove_scheduled(json_path, &id) {
                Ok(true) => {
                    println!("removed {id}");
                    eprintln!("{}", crate::daemon::config::REMOVE_NOTE);
                    0
                }
                Ok(false) => fail(format!("No scheduled task with id \"{id}\"")),
                Err(message) => fail(message),
            }
        }
        false => {
            let tasks = match crate::daemon::config::scheduled_tasks(json_path) {
                Ok(tasks) => tasks,
                Err(message) => return fail(message),
            };
            if json {
                let tasks = Value::Array(tasks.into_iter().map(Value::Object).collect());
                println!("{}", serde_json::to_string_pretty(&tasks).unwrap_or_default());
                return 0;
            }
            let text = |task: &Map<String, Value>, key: &str| task.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
            let rows: Vec<[String; 4]> = tasks
                .iter()
                .map(|task| {
                    let disabled = task.get("enabled") == Some(&Value::Bool(false));
                    let extra = format!("{}{}", text(task, "cron"), if disabled { " (disabled)" } else { "" });
                    ["scheduled".to_string(), text(task, "id"), text(task, "directory"), extra]
                })
                .collect();
            print_entries(&rows);
            0
        }
    }
}

fn lock_path() -> PathBuf {
    config_dir().join("daemon.lock")
}

fn read_lock() -> Option<Map<String, Value>> {
    let path = lock_path();
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    match serde_json::from_str::<Value>(&std::fs::read_to_string(&path).ok()?).ok()? {
        Value::Object(lock) if lock.get("pid").is_some_and(Value::is_number) && lock.get("version").is_some_and(Value::is_string) => {
            Some(lock)
        }
        _ => None,
    }
}

fn lock_pid(lock: &Map<String, Value>) -> i64 {
    lock.get("pid").and_then(Value::as_f64).unwrap_or(0.0) as i64
}

fn probe(pid: i64) -> i32 {
    let Ok(pid) = i32::try_from(pid) else { return libc::ESRCH };
    if pid <= 0 {
        return libc::ESRCH;
    }
    match crate::platform::kill(pid, 0) {
        Ok(()) => 0,
        Err(error) => crate::platform::errno(&error).unwrap_or(libc::ESRCH),
    }
}

fn live_lock() -> Option<Map<String, Value>> {
    read_lock().filter(|lock| probe(lock_pid(lock)) == 0)
}

fn text<'a>(lock: &'a Map<String, Value>, key: &str) -> &'a str {
    lock.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn shown(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn client(value: &Value) -> Option<(String, String, u64, Option<String>)> {
    let printable = |text: &str| !text.chars().any(|c| matches!(c as u32, 0..=0x1f | 0x7f..=0x9f));
    let label = value.get("label")?.as_str().filter(|label| label.encode_utf16().count() <= 64 && printable(label))?;
    let cwd = value
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| cwd.encode_utf16().count() <= 4096 && printable(cwd))
        .unwrap_or("(not shown)");
    let pid = value.get("pid").and_then(Value::as_u64).filter(|pid| *pid > 0).unwrap_or(0);
    static CLOUD_ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:cse|session)_[A-Za-z0-9_-]{1,128}$").expect("valid pattern")
    });
    let cloud = value.get("cloudSessionId").and_then(Value::as_str).filter(|id| CLOUD_ID.is_match(id)).map(str::to_string);
    Some((label.to_string(), cwd.to_string(), pid, cloud))
}

fn origin_line(lock: &Map<String, Value>) -> String {
    let origin = lock.get("origin").and_then(Value::as_str).unwrap_or("unknown");
    if origin != "transient" && origin != "auto" {
        return origin.to_string();
    }
    match lock.get("spawnedBy").and_then(client) {
        Some((label, cwd, pid, _)) => format!("transient \u{2014} started on-demand by `{label}` (pid {pid}) in {cwd}"),
        None => "transient \u{2014} started on-demand by a client".into(),
    }
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64)
}

fn tenths(bytes: u64, unit: u64) -> String {
    let tenths = (u128::from(bytes) * 20 + u128::from(unit)) / (u128::from(unit) * 2);
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1_048_576 {
        format!("{}KB", tenths(bytes, 1024))
    } else {
        format!("{}MB", tenths(bytes, 1_048_576))
    }
}

fn roster_path() -> PathBuf {
    config_dir().join("daemon").join("roster.json")
}

fn read_roster() -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(&std::fs::read_to_string(roster_path()).ok()?).ok()? {
        Value::Object(roster) => Some(roster),
        _ => None,
    }
}

fn roster_workers(roster: Option<&Map<String, Value>>) -> Map<String, Value> {
    roster.and_then(|roster| roster.get("workers")).and_then(Value::as_object).cloned().unwrap_or_default()
}

struct ServiceStatus {
    supervisor: bool,
    sock_dir: String,
    control_error: Option<String>,
    bg_disabled: bool,
    workers_live: Option<u64>,
    workers_skewed: u64,
    workers_roster: usize,
    roster_age: Option<u64>,
    log_path: String,
    log_size: Option<u64>,
    lease_clients: Vec<(String, String, u64, Option<String>)>,
}

fn reply_ok(reply: &Value, op: &str) -> bool {
    reply.get("ok") == Some(&Value::Bool(true)) && reply.get("op").and_then(Value::as_str) == Some(op)
}

fn service_status(lock: Option<&Map<String, Value>>) -> ServiceStatus {
    let log_path = lock
        .and_then(|lock| lock.get("logPath"))
        .and_then(Value::as_str)
        .map_or_else(|| config_dir().join("daemon.log"), PathBuf::from);
    let ping = daemon_client::request(&json!({"op": "ping", "proto": 1}));
    let reachable = reply_ok(&ping, "ping") || ping.get("ok") == Some(&Value::Bool(true));
    let mut workers_live = None;
    let mut workers_skewed = 0;
    let mut lease_clients = Vec::new();
    if reachable {
        let list = daemon_client::request(&json!({"op": "list", "proto": 1}));
        if let Some(jobs) = list.get("jobs").and_then(Value::as_array).filter(|_| list.get("ok") == Some(&Value::Bool(true))) {
            let ours = lock.map_or(VERSION, |lock| text(lock, "version"));
            let live = jobs.iter().filter(|job| job.get("outcome").is_none_or(Value::is_null));
            workers_live = Some(live.clone().count() as u64);
            workers_skewed = live
                .filter(|job| job.get("cliVersion").and_then(Value::as_str).is_some_and(|version| version != ours))
                .count() as u64;
        }
        let leases = daemon_client::request(&json!({"op": "leases", "proto": 1}));
        if leases.get("ok") == Some(&Value::Bool(true)) {
            if let Some(clients) = leases.get("clients").and_then(Value::as_array) {
                lease_clients = clients.iter().filter_map(client).collect();
            }
        }
    }
    let roster_meta = std::fs::metadata(roster_path()).ok();
    let roster_age = roster_meta.and_then(|meta| meta.modified().ok()).map(|modified| {
        std::time::SystemTime::now().duration_since(modified).map_or(0, |age| age.as_secs())
    });
    let socket = daemon_client::control_socket();
    ServiceStatus {
        supervisor: lock.is_some(),
        sock_dir: if cfg!(windows) { r"\\.\pipe\cc-daemon-*".to_string() } else { socket.parent().map(|dir| dir.display().to_string()).unwrap_or_default() },
        control_error: (!reachable).then(|| shown(ping.get("error"))),
        bg_disabled: lock.and_then(|lock| lock.get("bgDisabled")) == Some(&Value::Bool(true)),
        workers_live,
        workers_skewed,
        workers_roster: roster_workers(read_roster().as_ref()).len(),
        roster_age,
        log_size: std::fs::metadata(&log_path).ok().map(|meta| meta.len()),
        log_path: log_path.display().to_string(),
        lease_clients,
    }
}

fn status_block(status: &ServiceStatus) -> String {
    let mut lines = vec![String::new(), "bg sessions:".to_string()];
    lines.push(format!("  sock dir:     {}", status.sock_dir));
    lines.push(match &status.control_error {
        None => "  control.sock: reachable".to_string(),
        Some(error) => format!("  control.sock: unreachable ({error})"),
    });
    if status.bg_disabled {
        lines.push("  bg sessions:  disabled (start failure \u{2014} see daemon.log; restart the service after fixing)".into());
    }
    match status.workers_live {
        Some(live) => {
            lines.push(format!("  bg workers:   {live} running (control.sock), {} in roster.json", status.workers_roster));
            if status.workers_skewed > 0 {
                lines.push(format!(
                    "                {} from a different CLI version (most stay attachable and upgrade automatically once idle \u{2014} exec runs never respawn)",
                    status.workers_skewed
                ));
            }
        }
        None => lines.push(format!(
            "  bg workers:   {} in roster.json ({})",
            status.workers_roster,
            if status.control_error.is_none() { "live count unavailable" } else { "control unreachable" }
        )),
    }
    lines.push(match status.roster_age {
        None => "  roster.json:  absent".into(),
        Some(age) => format!("  roster.json:  updated {age}s ago"),
    });
    lines.push(match status.log_size {
        None => "  daemon.log:   absent".into(),
        Some(size) => format!("  daemon.log:   {} at {}", size_text(size), status.log_path),
    });
    if !status.supervisor && status.control_error.is_some() && status.workers_roster > 0 {
        let count = status.workers_roster;
        lines.push(format!(
            "  warning:      supervisor not running but {count} {} in roster \u{2014} running `mikmik agents` restarts the daemon and re-adopts still-running sessions; run `mikmik daemon stop --any` to reap them instead",
            plural(count as u64, "worker")
        ));
    }
    lines.join("\n")
}

fn launcher_shown(record: &str) -> String {
    let line: String = record.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if line.chars().count() > 200 {
        format!("{}\u{2026}", line.chars().take(199).collect::<String>())
    } else {
        line
    }
}

fn status() -> i32 {
    let service = daemon_client::service_name();
    let wrapper_error = crate::bg_env::process_wrapper().err();
    let resolves = crate::bg_env::process_wrapper_record();
    let Some(lock) = live_lock() else {
        println!("not running");
        if let Some(error) = &wrapper_error {
            println!("warning: {error} \u{2014} background sessions will refuse to start rather than run unwrapped");
        } else if !resolves.is_empty() {
            println!("launcher: (none running) \u{2014} this mikmik resolves `{resolves}` and will start the next {service} through it");
        }
        println!("{}", status_block(&service_status(None)));
        return 1;
    };
    let started = lock.get("startedAt").and_then(Value::as_f64).unwrap_or(f64::NAN);
    let uptime = ((now_ms() - started) / 1000.0).floor();
    println!("pid:     {}", shown(lock.get("pid")));
    println!("version: {}", shown(lock.get("version")));
    println!("uptime:  {}s", if uptime.is_finite() { format!("{uptime}") } else { "NaN".into() });
    println!("origin:  {}", origin_line(&lock));
    println!("config:  {}", shown(lock.get("jsonPath")));
    println!("log:     {}", shown(lock.get("logPath")));
    let recorded = text(&lock, "processWrapper").to_string();
    let mut running = String::new();
    if wrapper_error.is_some() || !resolves.is_empty() || !recorded.is_empty() {
        let nudge = daemon_client::request(&json!({"proto": 1, "op": "nudge"}));
        running = if reply_ok(&nudge, "nudge") {
            nudge.get("processWrapper").and_then(Value::as_str).unwrap_or_default().to_string()
        } else {
            recorded
        };
    }
    let shown_launcher = launcher_shown(&running);
    if wrapper_error.is_some() || !running.is_empty() || !resolves.is_empty() {
        println!("launcher: {}", if shown_launcher.is_empty() { "(none)" } else { &shown_launcher });
        if text(&lock, "origin") == "service" && (!resolves.is_empty() || !running.is_empty()) {
            println!("  note: the installed service process itself runs outside the launcher; the sessions it spawns are covered \u{2014} a launcher-aware `mikmik daemon install` closes this");
        }
        if let Some(error) = &wrapper_error {
            println!();
            println!("warning: {error} \u{2014} background sessions will refuse to start rather than run unwrapped");
            if !running.is_empty() {
                println!("  the running {service} still launches sessions via `{shown_launcher}`; do NOT restart it until this is fixed, or no daemon will start at all");
            }
        } else if running != resolves {
            let or_none = |text: &str| if text.is_empty() { "(no launcher)".to_string() } else { text.to_string() };
            println!();
            println!(
                "warning: the running {service} launches sessions via `{}`, but this mikmik resolves `{}`",
                or_none(&shown_launcher),
                or_none(&resolves)
            );
            println!("  restart it \u{2014} and your running mikmik sessions \u{2014} to apply the current CLAUDE_CODE_PROCESS_WRAPPER");
        }
    }
    let status = service_status(Some(&lock));
    println!("{}", status_block(&status));
    if matches!(text(&lock, "origin"), "transient" | "auto") {
        println!();
        let live = status.workers_live.unwrap_or(0);
        if live > 0 || !status.lease_clients.is_empty() {
            println!("holding this daemon open:");
            if live > 0 {
                println!("  {live} {} running (daemon waits for them to settle)", plural(live, "bg worker"));
            }
            for (label, cwd, pid, cloud) in &status.lease_clients {
                let cloud = cloud.as_ref().map(|id| format!(" {id}")).unwrap_or_default();
                println!("  `{label}`{cloud} (pid {pid}) in {cwd}");
            }
            println!();
            let cloud = status.lease_clients.iter().any(|(label, ..)| label == "cloud session");
            println!(
                "to let it idle-exit: wait for (or cancel) bg workers and close any `mikmik agents`{}",
                if cloud { " and the `cloud session` clients listed above" } else { "" }
            );
        } else if status.workers_live == Some(0) {
            println!("nothing holding this daemon open \u{2014} will idle-exit shortly");
        }
    }
    if text(&lock, "version") != VERSION {
        println!();
        println!("warning: running daemon is {}, but this mikmik is {VERSION}", shown(lock.get("version")));
        println!("  run `mikmik daemon stop --any` to pick up the new version");
    }
    0
}

fn reap_workers(rewrite_roster: bool) -> u64 {
    let roster = read_roster();
    let workers = roster_workers(roster.as_ref());
    let reaped = reap_each(&workers, |socket, auth| crate::bg_host::end_host(Path::new(socket), auth), crate::bg::mark_stopped);
    if rewrite_roster && !workers.is_empty() {
        if let Some(mut roster) = roster {
            roster.insert("workers".into(), Value::Object(Map::new()));
            let _ = write_private(&roster_path(), Value::Object(roster).to_string().as_bytes());
        }
    }
    reaped
}

fn reap_each(workers: &Map<String, Value>, kill: impl Fn(&str, &str) -> bool + Sync, mark: impl Fn(&str) + Sync) -> u64 {
    let (kill, mark) = (&kill, &mark);
    std::thread::scope(|scope| {
        let reaps: Vec<_> = workers
            .iter()
            .map(|(short, worker)| {
                scope.spawn(move || {
                    let socket = worker.get("ptySock").and_then(Value::as_str).unwrap_or_default();
                    let auth = worker.get("ptyAuth").and_then(Value::as_str).unwrap_or_default();
                    let reaped = !socket.is_empty() && kill(socket, auth);
                    mark(short);
                    reaped
                })
            })
            .collect();
        reaps.into_iter().map(|reap| u64::from(reap.join().unwrap_or(false))).sum()
    })
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(crate::platform::O_NOFOLLOW)
        .open(&temp)?;
    file.write_all(bytes)?;
    std::fs::rename(&temp, path)
}

fn stopped_line(keep: bool, count: u64) -> String {
    if keep || count == 0 {
        "stopped".into()
    } else {
        format!("stopped (ended {count} {})", plural(count, "background session"))
    }
}

fn stop(rest: &[String]) -> i32 {
    let keep = rest.iter().any(|arg| arg == "--keep-workers");
    warn_extra(rest, &["--keep-workers", "--any"]);
    // A lock whose pid this user cannot signal still counts as held.
    let holder = live_lock().or_else(|| read_lock().filter(|lock| probe(lock_pid(lock)) == libc::EPERM));
    if let Some(holder) = &holder {
        if !rest.iter().any(|arg| arg == "--any") {
            eprintln!(
                "no background service is installed, but pid={} is holding the daemon lock. Run `mikmik daemon stop --any` to stop any background sessions and report on the holder.",
                lock_pid(holder)
            );
            return 1;
        }
    }
    let reply = daemon_client::shutdown(!keep);
    if reply_ok(&reply, "shutdown") {
        let reaped = if keep { 0 } else { reap_workers(false) };
        let count = reply.get("reaped").and_then(Value::as_u64).unwrap_or(0).max(reaped);
        println!("{}", stopped_line(keep, count));
        println!("{NEXT_START}");
        return 0;
    }
    let reaped = if keep { 0 } else { reap_workers(true) };
    if let Some(holder) = &holder {
        let pid = lock_pid(holder);
        let ended = if reaped > 0 { format!("ended {reaped} background {}; ", plural(reaped, "session")) } else { String::new() };
        let tail = if pid == 1 {
            "and this command never signals pid 1. If that is a container's entrypoint, stop the container; if not, delete that file.".to_string()
        } else {
            format!("but could not be verified as the daemon, so it was not signalled. If no daemon is running, delete that file; if pid {pid} is a live process you own, stop it yourself.")
        };
        eprintln!("{ended}the daemon was not stopped: pid={pid} is holding {} {tail}", lock_path().display());
        return 1;
    }
    if reaped == 0 {
        println!("no daemon running");
    } else {
        println!("{}", stopped_line(keep, reaped));
    }
    0
}

fn logs(path: &Path) -> i32 {
    match crate::platform::command("tail").arg("-f").arg(path).status() {
        Ok(status) => status.code().filter(|code| *code != 0).unwrap_or(0),
        Err(error) => {
            eprintln!("tail failed: {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn fast_path_skips_only_the_bypass_flags() {
        let args = strings(&["--dangerously-skip-permissions", "daemon", "status"]);
        assert_eq!(fast_path(&args), Some(&args[2..]));
        assert_eq!(fast_path(&strings(&["daemon"])), Some(&[][..]));
        assert_eq!(fast_path(&strings(&["--model", "haiku", "daemon", "status"])), None);
        assert_eq!(fast_path(&strings(&["status", "daemon"])), None);
    }

    #[test]
    fn bare_daemon_is_status_on_a_terminal_and_run_on_a_pipe() {
        assert_eq!(parse(&[], true).sub, "hub");
        assert_eq!(parse(&[], false).sub, "run");
        assert_eq!(parse(&strings(&["--keep-workers"]), false).rest, strings(&["--keep-workers"]));
    }

    #[test]
    fn subcommand_and_rest() {
        let parsed = parse(&strings(&["--any", "stop", "--keep-workers", "x"]), false);
        assert_eq!(parsed.sub, "stop");
        assert_eq!(parsed.rest, strings(&["--any", "--keep-workers", "x"]));
        let parsed = parse(&strings(&["bogus", "status"]), false);
        assert_eq!((parsed.sub.as_str(), parsed.rest.len()), ("bogus", 0));
    }

    #[test]
    fn a_path_like_word_runs_with_it_as_config() {
        let parsed = parse(&strings(&["./x.json", "status"]), true);
        assert_eq!(parsed.sub, "run");
        assert_eq!(parsed.json_path, PathBuf::from("./x.json"));
        let parsed = parse(&strings(&["run", "/tmp/d.json"]), true);
        assert_eq!(parsed.json_path, PathBuf::from("/tmp/d.json"));
        let parsed = parse(&strings(&["--json-path", "/a.json", "run", "/b.json"]), true);
        assert_eq!(parsed.json_path, PathBuf::from("/a.json"));
    }

    #[test]
    fn options_are_taken_out() {
        let parsed = parse(
            &strings(&[
                "run",
                "--origin",
                "auto",
                "--spawned-by",
                r#"{"label":"claude --bg","cwd":"/w","pid":7,"extra":1}"#,
                "--log-file=/l.log",
            ]),
            false,
        );
        assert_eq!(parsed.origin, Some("transient"));
        assert_eq!(parsed.spawned_by, Some(json!({"label": "claude --bg", "cwd": "/w", "pid": 7})));
        assert_eq!(parsed.log_path, PathBuf::from("/l.log"));
        assert!(parsed.rest.is_empty());
        assert_eq!(parse(&strings(&["run", "--origin", "bogus"]), false).origin, None);
        assert_eq!(parse(&strings(&["run", "--spawned-by", "{\"label\":1}"]), false).spawned_by, None);
        assert_eq!(parse(&strings(&["status", "--json-path"]), false).rest, strings(&["--json-path"]));
    }

    #[test]
    fn extra_arguments_skip_debug_flags() {
        assert_eq!(extra_arguments(&strings(&["--json"]), &[]).as_deref(), Some("warning: extra arguments ignored: --json"));
        assert_eq!(extra_arguments(&strings(&["--any", "-d", "--debug-file", "f", "--debug=api"]), &["--any"]), None);
        assert_eq!(
            extra_arguments(&strings(&["--force", "x", "--keep-workers"]), &["--keep-workers"]).as_deref(),
            Some("warning: extra arguments ignored: --force x")
        );
    }

    #[test]
    fn sizes_round_like_to_fixed() {
        assert_eq!(size_text(525), "525B");
        assert_eq!(size_text(1023), "1023B");
        assert_eq!(size_text(1024), "1.0KB");
        assert_eq!(size_text(1280), "1.3KB");
        assert_eq!(size_text(2048), "2.0KB");
        assert_eq!(size_text(1_048_576), "1.0MB");
    }

    #[test]
    fn origin_names_the_starting_client() {
        let lock = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            origin_line(&lock(json!({"origin": "transient", "spawnedBy": {"label": "claude --bg", "cwd": "/w", "pid": 9}}))),
            "transient \u{2014} started on-demand by `claude --bg` (pid 9) in /w"
        );
        assert_eq!(origin_line(&lock(json!({"origin": "auto"}))), "transient \u{2014} started on-demand by a client");
        assert_eq!(
            origin_line(&lock(json!({"origin": "transient", "spawnedBy": {"label": "a\u{7}b", "cwd": "/w", "pid": 9}}))),
            "transient \u{2014} started on-demand by a client"
        );
        assert_eq!(origin_line(&lock(json!({"origin": "foreground"}))), "foreground");
        assert_eq!(origin_line(&lock(json!({}))), "unknown");
    }

    #[test]
    fn help_matches_the_reference_layout() {
        let text = help();
        assert!(text.starts_with("Usage: mikmik daemon [subcommand] [options]\n\nService lifecycle:\n"));
        assert!(text.ends_with("  --help, -h        Show this help\n"));
        assert!(text.contains("leave detached sessions running\n\n  Service install is disabled"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uninstall_boots_out_the_service_and_removes_its_plist() {
        let home = std::env::temp_dir().join(format!("daemon-uninstall-{}", uuid::Uuid::new_v4()));
        let agents = home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        let plist = agents.join("com.anthropic.claude-daemon.plist");
        std::fs::write(&plist, "<plist/>").unwrap();
        let mut calls = Vec::new();
        let mut run = |args: &[String]| {
            calls.push(args.join(" "));
            Ok(())
        };
        assert_eq!(uninstall_service(&home, 501, None, &mut run), Ok(()));
        assert_eq!(calls, ["launchctl bootout gui/501/com.anthropic.claude-daemon"]);
        assert!(!plist.exists());
        assert_eq!(uninstall_service(&home, 501, None, &mut |_: &[String]| Ok(())), Ok(()));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uninstall_disables_the_user_unit_and_removes_it_from_the_config_home() {
        let home = std::env::temp_dir().join(format!("daemon-uninstall-{}", uuid::Uuid::new_v4()));
        let xdg = home.join("xdg");
        for config in [home.join(".config"), xdg.clone()] {
            std::fs::create_dir_all(config.join("systemd/user")).unwrap();
            std::fs::write(config.join("systemd/user/com.anthropic.claude-daemon.service"), "[Unit]\n").unwrap();
        }
        let mut calls = Vec::new();
        let mut run = |args: &[String]| {
            calls.push(args.join(" "));
            Ok(())
        };
        assert_eq!(uninstall_service(&home, 1000, Some(&xdg), &mut run), Ok(()));
        assert_eq!(calls, ["systemctl --user disable --now com.anthropic.claude-daemon.service", "systemctl --user daemon-reload"]);
        assert!(!xdg.join("systemd/user/com.anthropic.claude-daemon.service").exists());
        assert!(home.join(".config/systemd/user/com.anthropic.claude-daemon.service").exists());
        assert_eq!(uninstall_service(&home, 1000, None, &mut |_: &[String]| Ok(())), Ok(()));
        assert!(!home.join(".config/systemd/user/com.anthropic.claude-daemon.service").exists());
        assert_eq!(uninstall_service(&home, 1000, None, &mut |_: &[String]| Ok(())), Ok(()));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn many_workers_are_reaped_at_once() {
        let mut workers: Map<String, Value> =
            (0..25).map(|n| (format!("w{n:02}"), json!({"ptySock": format!("/s/{n}"), "ptyAuth": "token"}))).collect();
        workers.insert("unhosted".into(), json!({}));
        let marked = std::sync::Mutex::new(Vec::new());
        let started = std::time::Instant::now();
        let reaped = reap_each(
            &workers,
            |socket, auth| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                auth == "token" && socket != "/s/3"
            },
            |short| marked.lock().unwrap().push(short.to_string()),
        );
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_millis(1500), "{took:?}");
        assert_eq!(reaped, 24);
        let mut marked = marked.into_inner().unwrap();
        marked.sort();
        let mut expected: Vec<String> = workers.keys().cloned().collect();
        expected.sort();
        assert_eq!(marked, expected);
    }
}
