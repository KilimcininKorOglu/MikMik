use super::{app_policy::*, *};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::json;

mod native;
mod schema;
pub(super) use schema::tools as catalog;
use native::{Desktop, Mac, NO_GRANTS, TCC};
pub(crate) use native::{permission_states, turn_ended};

/// The native bridge for the `--computer-use-helper` process.
pub(super) fn native_call(method: &str, args: Value) -> Result<Value> {
    Mac.invoke(method, args)
}

/// Key names the helper accepts for `dispatchRaw` key presses. "delete" is
/// the key before the caret, as in app_key.
pub(super) fn raw_key_code(name: &str) -> Option<u16> {
    native::key_code(match name {
        "delete" | "del" => "backspace",
        "forward_delete" => "delete",
        other => other,
    }).ok()
}

const FLAGS: [&str; 3] = ["clipboardRead", "clipboardWrite", "systemKeyCombos"];
const HOUR: i64 = 3_600_000;

#[derive(Default, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct App {
    bundle_id: String,
    display_name: String,
    is_running: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_running_from_dev_path: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<i32>,
    #[serde(default, skip_serializing)]
    path: String,
}

impl App {
    fn tier(&self, lists: &AppLists) -> Option<&'static str> {
        let id = &self.bundle_id;
        let name = self.display_name.to_lowercase();
        let matches = |ids: &[String]| ids.iter().any(|entry| entry.trim().eq_ignore_ascii_case(id));
        let listed = |ids: &[&str]| ids.iter().any(|s| id.eq_ignore_ascii_case(s));
        let compact = name.replace(char::is_whitespace, "");
        let contains = |names: &[&str]| names.iter().any(|s| name.contains(s) || (s.contains(' ') && compact.contains(&s.replace(' ', ""))));
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || name.is_empty() || name.encode_utf16().count() > 40
            || !name.chars().all(|c| c.is_alphanumeric() || "_ .&'\"()+–—-→⌘⌥⌃⇧".contains(c))
            || matches(&lists.denied) || lists.allowed.as_ref().is_some_and(|ids| !matches(ids))
            || listed(DENIED_IDS) || contains(DENIED_NAMES) || contains(&["assistive control", "onscreenkeyboard", "keyboardviewer", "accessibilitykeyboard"])
            || id.to_ascii_lowercase().starts_with("com.anthropic.claude") || id.to_ascii_lowercase().contains("claudeduet")
            || crate::runtime_env::var("__CFBundleIdentifier").is_ok_and(|host| host.eq_ignore_ascii_case(id))
        {
            return None;
        }
        if listed(READ_IDS) || contains(READ_NAMES) || READ_PREFIXES.iter().any(|prefix| id.starts_with(prefix))
            || READ_IDS.iter().any(|prefix| id.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('.')))
        {
            Some("read")
        } else if listed(CLICK_IDS) || contains(CLICK_NAMES) {
            Some("click")
        } else {
            Some("full")
        }
    }
}

struct Grant {
    app: App,
    granted_at: i64,
    tier: &'static str,
}

impl Grant {
    fn value(&self) -> Value {
        json!({"bundleId":self.app.bundle_id,"displayName":self.app.display_name,"grantedAt":self.granted_at,"tier":self.tier})
    }
}

// Owned by one local MCP connection. Neither the project toggle nor an
// account's preferred mode is an approval, and no grants go to disk.
#[derive(Default)]
pub(super) struct Approvals {
    session: String,
    apps: Vec<Grant>,
    flags: [Option<i64>; 3],
    last_used: Option<i64>,
    /// The organization limits the session to a list of apps.
    limited: bool,
    desktop: native::Control,
}

impl Approvals {
    fn refresh(&mut self, session: &str, lists: &AppLists, now: i64, expire: bool) {
        if self.session != session {
            *self = Self { session: session.into(), ..Default::default() };
            return;
        }
        let valid = |at: i64, idle| {
            at <= now && (!expire || (now - at < 24 * HOUR && (now - at < idle || self.last_used.is_some_and(|t| now - t < idle))))
        };
        self.limited = lists.allowed.is_some();
        self.apps.retain(|grant| valid(grant.granted_at, 2 * HOUR) && grant.app.tier(lists) == Some(grant.tier));
        self.desktop.refresh(&self.apps, |at| valid(at, HOUR / 2));
        for (i, at) in self.flags.iter_mut().enumerate() {
            if (lists.allowed.is_some() && i != 1) || at.is_some_and(|t| !valid(t, HOUR / 2)) {
                *at = None;
            }
        }
    }

    fn list(&self) -> Value {
        let [read, write, combos] = self.flags.map(|at| at.is_some());
        json!({"allowedApps":self.apps.iter().map(Grant::value).collect::<Vec<_>>(),
            "grantFlags":{"clipboardRead":read,"clipboardWrite":write,"systemKeyCombos":combos}})
    }

    fn granted(&self, id: &str) -> Option<&Grant> {
        self.apps.iter().find(|grant| grant.app.bundle_id == id)
    }

    fn update_policy(&mut self, account: &str, session: &str) -> Result<AppLists> {
        let (current, mut lists) = local_account().context(UNAVAILABLE)?;
        ensure!(current == account && !mcp::disabled_for_project(SERVER), "{UNAVAILABLE}");
        lists.denied.extend(read_denials()?);
        self.refresh(session, &lists, now(), crate::flags::on("tengu_rosy_pudding"));
        Ok(lists)
    }

    /// 337 `ye` then `Vu`: no grants, then another session's lock, then the
    /// macOS permissions, then the tool.
    pub(super) async fn call(&mut self, account: &str, params: &Value) -> Result<Value> {
        let session = crate::elicitation::terminal_session().context(UNAVAILABLE)?;
        let lists = self.update_policy(account, &session)?;
        let args = &params["arguments"];
        let name = params["name"].as_str().context(UNAVAILABLE)?;
        let ungranted = matches!(name, "request_access" | "list_granted_applications" | "list_apps" | "app_release" | "request_full_control" | "release_full_control");
        ensure!(ungranted || !self.apps.is_empty(), "{NO_GRANTS}");
        if name != "app_release" {
            if let Some(holder) = self.desktop.other_holder(&session) {
                anyhow::bail!(native::held_message(&holder));
            }
        }
        match name {
            "list_granted_applications" => {
                ensure!(Mac.permissions(), "{TCC}");
                return Ok(self.list());
            }
            "list_apps" if background_offered() => {
                ensure!(Mac.permissions(), "{TCC}");
                return Ok(page(installed_apps().await?, args, &lists));
            }
            "request_access" => (),
            name => return self.control(account, &session, name, args).await,
        }
        let reason = args["reason"].as_str().context("\"reason\" must be a string.")?;
        if !Mac.permissions() {
            let (accessibility, recording) = native::permission_states();
            crate::elicitation::computer_use_permissions(&session, accessibility, recording, host_terminal()).await;
            if Mac.permissions() {
                anyhow::bail!("macOS Accessibility and Screen Recording are now both granted. Call request_access again immediately \u{2014} the next call will show the app selection list.");
            }
            let (accessibility, recording) = native::permission_states();
            let missing: Vec<&str> = [(!accessibility, "Accessibility"), (!recording, "Screen Recording")].into_iter().filter(|(m, _)| *m).map(|(_, n)| n).collect();
            anyhow::bail!("The user saw the permission prompt but macOS {} permission(s) are still not granted. Do not retry in this turn. Let the user know these permissions need to be granted in the Claude desktop app on the computer where it's running. If the user grants them and sends a new request, you may call request_access again.", missing.join(" and "));
        }
        let names = args["apps"].as_array().filter(|apps| apps.iter().all(Value::is_string)).context("\"apps\" must be an array of strings.")?;
        let mut apps = installed_apps().await?;
        let lists = self.update_policy(account, &session)?;
        let mut requested = Vec::new();
        let mut pending = Vec::new();
        let mut message = String::from("Claude wants these permissions\n");
        let mut indices = Vec::new();
        for name in names.iter().filter_map(Value::as_str) {
            let index = apps.iter().position(|app| app.bundle_id == name)
                .or_else(|| apps.iter().position(|app| app.display_name.eq_ignore_ascii_case(name))).context(UNAVAILABLE)?;
            if !indices.contains(&index) { indices.push(index); }
        }
        for index in indices {
            let app = std::mem::take(&mut apps[index]);
            check_targets(&json!({"app":app.bundle_id}), &lists.denied)?;
            let tier = app.tier(&lists).context(UNAVAILABLE)?;
            requested.push(app.bundle_id.clone());
            if self.granted(&app.bundle_id).is_none() {
                message.push_str(&format!("{} ({}) · {tier}\n", app.display_name, app.bundle_id));
                pending.push((app, tier));
            }
        }
        let flags = std::array::from_fn::<_, 3, _>(|i| args[FLAGS[i]] == true && self.flags[i].is_none() && (i == 1 || lists.allowed.is_none()));
        let mut denied = Vec::new();
        if !pending.is_empty() || flags.contains(&true) {
            if pending.iter().any(|(_, tier)| *tier == "full") {
                message.push_str("With full access, Claude can change or delete files on your computer without asking first.\n");
            }
            if pending.iter().any(|(_, tier)| *tier == "click") {
                message.push_str("With click only, Claude can click buttons that run code.\n");
            }
            if crate::flags::on("tengu_rosy_pudding") {
                message.push_str("This approval lasts up to 24 hours.\n");
            }
            message.push_str(&crate::flags::display_text(reason, 240));
            if let Some(flags) = crate::elicitation::confirm_computer_use(&session, message, flags).await {
                let current = self.update_policy(account, &session)?;
                ensure!(Mac.permissions() && pending.iter().all(|(app, tier)| app.tier(&current) == Some(*tier)), "{UNAVAILABLE}");
                let at = now();
                let mut changed = !pending.is_empty();
                self.apps.extend(pending.into_iter().map(|(app, tier)| Grant { app, tier, granted_at: at }));
                for (i, flag) in flags.iter().enumerate() {
                    if *flag && (i == 1 || current.allowed.is_none()) {
                        self.flags[i] = Some(at);
                        changed = true;
                    }
                }
                if changed { self.last_used = Some(at); }
            } else {
                denied.extend(pending.into_iter().map(|(app, _)| json!({"bundleId":app.bundle_id,"reason":"user_denied"})));
            }
        }
        let granted: Vec<_> = requested.iter().filter_map(|id| self.granted(id).map(Grant::value)).collect();
        let mut answer = json!({"granted":granted,"denied":denied,"screenshotFiltering":"native","hostPlatform":"darwin"});
        if background_offered() {
            answer["preferredModeGuidance"] = Value::String(if preferred_mode(&config::read_global_root()) == Some("Full control") {
                "The user prefers FULL-SCREEN control. Use screenshot, left_click, type, etc. (which take over the screen). The app_* background tools are still available if you only need to read or make small edits without interrupting the user."
            } else {
                "The user prefers BACKGROUND control. Use the app_* tools (app_screenshot, app_click, app_type, etc.) so the user can keep working in other apps while you act on the granted ones. An app_* answer says what to do where the background cannot do a step."
            }.into());
        }
        Ok(answer)
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 337 `DHt`: the app the permission panel asks the user to turn on.
fn host_terminal() -> String {
    let name = crate::runtime_env::var("__CFBundleIdentifier").ok().filter(|id| !id.is_empty())
        .and_then(|id| Mac.invoke("apps.runningName", json!([id])).ok())
        .map(|app| native::name_or(app["displayName"].as_str().unwrap_or_default(), ""))
        .unwrap_or_default();
    if name.is_empty() { "your terminal app".into() } else { format!("{name}, the app Claude Code runs in") }
}

/// 337 `_ma`: the user's and the organization's app lists.
fn excluded(lists: &AppLists, id: &str) -> bool {
    let matches = |ids: &[String]| ids.iter().any(|entry| entry.trim().eq_ignore_ascii_case(id));
    matches(&lists.denied) || lists.allowed.as_ref().is_some_and(|ids| !matches(ids))
}

/// 337 `ir`: Claude Duet, by bundle id or by where it is installed.
fn claude_duet(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.match_indices("claude").any(|(at, _)| {
        let rest = &lower[at + 6..];
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        let Some(tail) = rest.strip_prefix("duet") else { return false };
        let versioned = tail.strip_prefix('_').and_then(|t| t.split_once('_')).is_some_and(|(v, _)| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'));
        versioned || !tail.contains(['/', '\\'])
    })
}

impl App {
    /// 337 `w4e`: apps no grant may cover (media, readers, input and system
    /// agents, Claude Duet). They are never listed.
    fn blocked(&self) -> bool {
        let id = &self.bundle_id;
        let name = self.display_name.to_lowercase();
        let compact = name.split_whitespace().collect::<String>();
        let named = |names: &[&str]| names.iter().any(|s| name.contains(s) || (s.contains(' ') && *s != "play books" && compact.contains(&s.replace(' ', ""))));
        let dashless = name.replace(|c: char| c.is_whitespace() || c == '-', "");
        id.starts_with('<') || DENIED_IDS.iter().any(|d| id.eq_ignore_ascii_case(d)) || named(DENIED_NAMES)
            || matches!(name.as_str(), "assistive control" | "assistivecontrol")
            || ["onscreenkeyboard", "accessibilitykeyboard", "keyboardviewer"].iter().any(|k| dashless.contains(k))
            || claude_duet(id) || claude_duet(&self.path)
    }
}

/// 337 `ra`: running apps first, then by bundle id in locale order.
fn page(mut apps: Vec<App>, args: &Value, lists: &AppLists) -> Value {
    let host = crate::runtime_env::var("__CFBundleIdentifier").ok();
    let query = args["query"].as_str().map(str::to_lowercase);
    apps.retain(|app| !excluded(lists, &app.bundle_id) && !app.blocked() && host.as_deref() != Some(app.bundle_id.as_str())
        && query.as_ref().is_none_or(|q| app.display_name.to_lowercase().contains(q) || app.bundle_id.to_lowercase().contains(q)));
    let running = args["running_first"] != false;
    apps.sort_by(|a, b| (running && b.is_running).cmp(&(running && a.is_running)).then_with(|| crate::agent_import::locale_compare(&a.bundle_id, &b.bundle_id)));
    let start = args["cursor"].as_str().filter(|s| !s.is_empty()).and_then(|s| STANDARD.decode(s).ok())
        .and_then(|v| String::from_utf8(v).ok()).and_then(|s| {
            let digits: String = s.trim_start().chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().ok()
        }).unwrap_or(0);
    let limit = args["limit"].as_f64().filter(|n| *n >= 1.).map_or(25, |n| n.trunc().min(200.) as usize);
    let shown = apps.iter().skip(start).take(limit).map(|app| {
        let mut item = json!({"bundleId":native::id_or(&app.bundle_id, "(id withheld)"),"displayName":native::name_or(&app.display_name, "(name withheld)"),"isRunning":app.is_running});
        if app.is_running && app.is_running_from_dev_path { item["isRunningFromDevPath"] = json!(true); }
        if let Some(pid) = app.pid { item["pid"] = json!(pid); }
        item
    }).collect::<Vec<_>>();
    let mut result = json!({"apps":shown});
    if start + limit < apps.len() { result["nextCursor"] = Value::String(STANDARD.encode((start + limit).to_string())); }
    result
}

/// 337 `u`: apps always named in request_access, whatever the folder.
const ALWAYS_KEPT: &[&str] = &[
    "com.apple.Safari", "com.google.Chrome", "com.microsoft.edgemac", "org.mozilla.firefox", "company.thebrowser.Browser",
    "com.tinyspeck.slackmacgap", "us.zoom.xos", "com.microsoft.teams2", "com.microsoft.teams", "com.apple.MobileSMS", "com.apple.mail",
    "com.microsoft.Word", "com.microsoft.Excel", "com.microsoft.Powerpoint", "com.microsoft.Outlook", "com.apple.iWork.Pages",
    "com.apple.iWork.Numbers", "com.apple.iWork.Keynote", "com.google.GoogleDocs", "notion.id", "com.apple.Notes", "md.obsidian",
    "com.linear", "com.figma.Desktop", "com.microsoft.VSCode", "com.apple.Terminal", "com.googlecode.iterm2", "com.github.GitHubDesktop",
    "com.apple.finder", "com.apple.iCal", "com.apple.systempreferences",
];

/// 337 `c`: trimmed, at most 40 UTF-16 units, unique, in locale order; the
/// strict form keeps only letters, marks, digits and `_ .&'()+-`.
fn tidy_names(names: Vec<String>, strict: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim();
        let plain = |c: char| c.is_alphanumeric() || unicode_mark(c) || "_ .&'()+-".contains(c);
        if name.is_empty() || name.encode_utf16().count() > 40 || strict && !name.chars().all(plain) || out.iter().any(|n| n == name) {
            continue;
        }
        out.push(name.to_owned());
    }
    out.sort_by(|a, b| crate::agent_import::locale_compare(a, b));
    out
}

fn unicode_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// 337 `M`/`m`: the installed apps named in request_access. Apps in the
/// application folders whose names do not look like helpers, at most 50 of
/// them, after the always-kept ones; Finder is always there.
fn installed_names(apps: &[App], lists: &AppLists, home: &str) -> Vec<String> {
    let folders = ["/Applications/".to_owned(), "/System/Applications/".to_owned(), format!("{}/Applications/", home.trim_end_matches('/'))];
    let helper = |name: &str| name.starts_with('.') || ["Helper", "Agent", "Service", "Uninstaller", "Updater"].iter().any(|word| {
        name.ends_with(word) || name.match_indices(word).any(|(at, _)| name[at + word.len()..].starts_with(" ("))
    });
    let (mut kept, mut rest) = (Vec::new(), Vec::new());
    for app in apps.iter().filter(|app| !excluded(lists, &app.bundle_id)) {
        if ALWAYS_KEPT.contains(&app.bundle_id.as_str()) {
            kept.push(app.display_name.clone());
        } else if folders.iter().any(|f| app.path.starts_with(f.as_str())) && !helper(&app.display_name) {
            rest.push(app.display_name.clone());
        }
    }
    let kept = tidy_names(kept, false);
    let mut rest = tidy_names(rest, true);
    if rest.len() > 50 {
        let more = rest.len() - 50;
        rest.truncate(50);
        rest.push(format!("\u{2026} and {more} more"));
    }
    let mut names = kept.clone();
    names.extend(rest.into_iter().filter(|name| !kept.contains(name)));
    if !names.iter().any(|n| n == "Finder") && !excluded(lists, "com.apple.finder") {
        names.insert(0, "Finder".into());
    }
    names
}

/// The installed-apps block of the tool list, built once per process within
/// 1 s like 2.1.346 (`l=1000`); when that fails the description omits it.
static INSTALLED: std::sync::LazyLock<Option<Vec<String>>> = std::sync::LazyLock::new(|| {
    let subscription = crate::oauth::load().and_then(|o| o.subscription_type);
    let lists = eligibility(&config::read_global_root(), subscription.as_deref()).unwrap_or_default();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = send.send(Mac.apps()); });
    let apps = receive.recv_timeout(std::time::Duration::from_millis(1_000)).ok()?.ok()?;
    let home = crate::platform::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    Some(installed_names(&apps, &lists, &home))
});

pub(super) fn installed_block() -> Option<&'static [String]> {
    INSTALLED.as_deref()
}

async fn installed_apps() -> Result<Vec<App>> {
    tokio::task::spawn_blocking(|| Mac.apps()).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> App {
        App { bundle_id: "com.apple.TextEdit".into(), display_name: "TextEdit".into(), is_running: true, pid: Some(123), ..Default::default() }
    }

    fn approved(at: i64) -> Approvals {
        Approvals {
            session: "a".into(),
            apps: vec![Grant { app: editor(), granted_at: at, tier: "full" }],
            flags: [Some(at); 3], last_used: Some(at),
            ..Default::default()
        }
    }

    fn app(id: &str, name: &str, path: &str, running: bool) -> App {
        App { bundle_id: id.into(), display_name: name.into(), is_running: running, path: path.into(), pid: running.then_some(7), ..Default::default() }
    }

    #[test]
    fn computer_use_list_apps_matches_reference_order_and_filtering() {
        let mut safari = app("com.apple.Safari", "Safari", "/Applications/Safari.app", true);
        safari.is_running_from_dev_path = true;
        let apps = vec![
            app("com.apple.ActivityMonitor", "Activity Monitor", "/System/Applications/Utilities/Activity Monitor.app", false),
            app("ai.capy.app", "Capy", "/Applications/Capy.app", false),
            app("com.apple.airport.airportutility", "AirPort Utility", "/System/Applications/Utilities/AirPort Utility.app", false),
            app("com.apple.AddressBook", "Contacts", "/System/Applications/Contacts.app", false),
            app("com.apple.Music", "Music", "/System/Applications/Music.app", false),
            app("com.anthropic.aibo.macOS", "Claude Duet", "/Applications/Claude Duet.app", false),
            app("com.anthropic.claudefordesktop", "Claude", "/Applications/Claude.app", false),
            app("com.apple.finder", "Finder", "/System/Library/CoreServices/Finder.app", true),
            safari,
        ];
        let page = page(apps, &json!({"limit":3.9}), &AppLists::default());
        assert_eq!(page.to_string(), concat!(r#"{"apps":[{"bundleId":"com.apple.finder","displayName":"Finder","isRunning":true,"pid":7},"#,
            r#"{"bundleId":"com.apple.Safari","displayName":"Safari","isRunning":true,"isRunningFromDevPath":true,"pid":7},"#,
            r#"{"bundleId":"ai.capy.app","displayName":"Capy","isRunning":false}],"nextCursor":"Mw=="}"#));
        let rest: Vec<App> = vec![
            app("com.apple.ActivityMonitor", "Activity Monitor", "", false), app("com.anthropic.claudefordesktop", "Claude", "", false),
            app("com.apple.airport.airportutility", "AirPort Utility", "", false), app("com.apple.AddressBook", "Contacts", "", false),
        ];
        let ids: Vec<_> = super::page(rest, &json!({"cursor":"MA=="}), &AppLists::default())["apps"].as_array().unwrap().iter().map(|a| a["bundleId"].as_str().unwrap().to_owned()).collect();
        assert_eq!(ids, ["com.anthropic.claudefordesktop", "com.apple.ActivityMonitor", "com.apple.AddressBook", "com.apple.airport.airportutility"]);
    }

    #[test]
    fn computer_use_installed_apps_block_keeps_reference_shape() {
        let mut apps = vec![
            app("com.apple.iCal", "Calendar", "/System/Applications/Calendar.app", false),
            app("com.apple.Safari", "Safari", "/Applications/Safari.app", false),
            app("com.example.helper", "Thing Helper", "/Applications/Thing Helper.app", false),
            app("com.example.elsewhere", "Elsewhere", "/opt/Elsewhere.app", false),
            app("com.example.home", "1Password", "/Users/u/Applications/1Password.app", false),
            app("com.example.arken", "arkenOS", "/Applications/arkenOS.app", false),
            app("com.example.aside", "Aside", "/Applications/Aside.app", false),
            app("com.example.odd", "Odd<Name>", "/Applications/Odd.app", false),
        ];
        assert_eq!(installed_names(&apps, &AppLists::default(), "/Users/u"), ["Finder", "Calendar", "Safari", "1Password", "arkenOS", "Aside"]);
        apps.extend((0..60).map(|i| app(&format!("com.example.n{i:02}"), &format!("Zz {i:02}"), "/Applications/x.app", false)));
        let names = installed_names(&apps, &AppLists { denied: vec!["com.apple.finder".into()], allowed: None }, "/Users/u");
        assert_eq!(names.len(), 2 + 50 + 1);
        assert_eq!(names.last().unwrap(), "\u{2026} and 13 more");
        assert_eq!(names[..3], ["Calendar", "Safari", "1Password"]);
    }

    #[test]
    fn computer_use_new_prompt_reuses_only_unexpired_session_grants() {
        let mut grants = approved(10);
        let lists = AppLists::default();
        grants.last_used = Some(23 * HOUR + 10);
        grants.refresh("a", &lists, 24 * HOUR + 9, true);
        assert_eq!(grants.list(), json!({
            "allowedApps":[{"bundleId":"com.apple.TextEdit","displayName":"TextEdit","grantedAt":10,"tier":"full"}],
            "grantFlags":{"clipboardRead":false,"clipboardWrite":false,"systemKeyCombos":false}
        }));
        grants.refresh("a", &lists, 24 * HOUR + 10, true);
        assert!(grants.apps.is_empty());
        let mut grants = approved(10);
        grants.refresh("b", &lists, 11, true);
        assert_eq!(grants.list(), Approvals::default().list());
    }

    #[test]
    fn computer_use_listing_does_not_renew_idle_grants() {
        let mut grants = approved(0);
        let lists = AppLists::default();
        grants.refresh("a", &lists, HOUR / 2 - 1, true);
        assert_eq!(grants.list()["grantFlags"]["clipboardRead"], true);
        grants.refresh("a", &lists, HOUR / 2, true);
        assert_eq!(grants.flags, [None; 3]);
        assert!(grants.granted("com.apple.TextEdit").is_some());
        grants.refresh("a", &lists, HOUR * 2, true);
        assert!(grants.apps.is_empty());
    }

    #[test]
    fn computer_use_revocation_applies_to_existing_grants_and_app_search() {
        let mut grants = approved(10);
        let lists = AppLists { denied: vec!["com.apple.textedit".into()], allowed: None };
        grants.refresh("a", &lists, 11, true);
        assert!(grants.apps.is_empty());
        assert_eq!(page(vec![editor()], &json!({"query":"text"}), &lists), json!({"apps":[]}));
        let lists = AppLists { denied: vec![], allowed: Some(vec![]) };
        assert_eq!(editor().tier(&lists), None);
        assert_eq!(page(vec![editor()], &json!({"query":"text"}), &AppLists::default())["apps"][0]["pid"], 123);
    }
}
