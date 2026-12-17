use serde_json::Value;

use super::App;
use crate::mcp::UiServer;

const STATUS_WORDS: [&str; 13] = [
    "list", "show", "display", "current", "view", "get", "check", "describe", "print", "version", "about", "status", "?",
];
const HELP_WORDS: [&str; 3] = ["help", "-h", "--help"];

const FOCUS_FULLSCREEN: &str = "Focus view needs the fullscreen renderer. Run /tui fullscreen to switch (this restarts and resumes your session), or set CLAUDE_CODE_NO_FLICKER=1 and restart.";

static FLAG_VIEW_MODE: parking_lot::Mutex<Option<&'static str>> = parking_lot::Mutex::new(None);

fn view_mode(cwd: &std::path::Path) -> Option<String> {
    let managed = crate::managed_settings::resolve().and_then(|doc| doc.get("viewMode").and_then(Value::as_str).map(str::to_string));
    managed
        .or_else(|| FLAG_VIEW_MODE.lock().map(str::to_string))
        .or_else(|| crate::config::skills_settings(cwd).get("viewMode").and_then(Value::as_str).map(str::to_string))
}

fn brief_transcript() -> bool {
    crate::config::read_global_root().get("briefTranscript").and_then(Value::as_bool) == Some(true)
}

pub(super) fn focus_on(cwd: &std::path::Path) -> bool {
    match view_mode(cwd) {
        Some(mode) => mode == "focus",
        None => brief_transcript(),
    }
}

pub(super) fn quoted(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| match ch {
            '\'' | '`' | '<' | '>' | '"' | ';' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201C}' | '\u{201D}' | '\u{201E}'
            | '\u{AB}' | '\u{BB}' | '\u{2039}' | '\u{203A}' | '\u{2329}' | '\u{232A}' | '\u{27E8}' | '\u{27E9}' | '\u{27EA}'
            | '\u{27EB}' | '\u{3008}' | '\u{3009}' | '\u{300A}' | '\u{300B}' => ' ',
            other => other,
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 64 {
        format!("{}\u{2026}", collapsed.chars().take(64).collect::<String>())
    } else {
        collapsed
    }
}

pub(super) fn typable(name: &str) -> bool {
    name.chars().next().is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
        && name.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '@' | '-'))
}

fn with_hint(lead: String, hint: String, name: &str) -> String {
    let full = format!("{lead}{hint}");
    if typable(name) && full.chars().count() <= 1024 { full } else { lead }
}

pub(super) fn unconfigured(server: &UiServer) -> bool {
    server.status == "failed" && crate::mcp::unconfigured(&server.name)
}

pub(super) fn failing(server: &UiServer) -> bool {
    (server.status == "failed" && !unconfigured(server)) || server.status == "needs-auth"
}

pub(super) fn available(server: &UiServer) -> bool {
    matches!(server.status.as_str(), "connected" | "cached")
}

pub(super) fn persisted_off(name: &str) -> bool {
    crate::mcp::disabled_for_project(name)
}

fn state_label(status: &str) -> &'static str {
    match status {
        "connected" => "connected",
        "cached" => "cached (connects on first use)",
        "pending" => "connecting",
        "disabled" => "disabled",
        "needs-auth" => "needs authentication",
        "needs-approval" => "pending approval",
        _ => "not connected",
    }
}

fn retry_hint(count: usize) -> String {
    format!("{count} {} connected \u{2014} reply `/mcp reconnect all` here to retry.", if count == 1 { "isn't" } else { "aren't" })
}

pub(super) fn out_of_band(chosen: &[&UiServer], enable: bool) -> Option<String> {
    out_of_band_by(chosen, enable, persisted_off)
}

pub(super) fn out_of_band_by(chosen: &[&UiServer], enable: bool, off: impl Fn(&str) -> bool) -> Option<String> {
    let one = |count: usize, singular: &'static str, plural: &'static str| if count == 1 { singular } else { plural };
    if !enable {
        let reenabled = chosen.iter().filter(|server| server.status == "disabled" && !off(&server.name)).count();
        if reenabled == 0 {
            return None;
        }
        let still = chosen.iter().filter(|server| server.status == "disabled" && off(&server.name)).count();
        let mut text = format!(
            "{reenabled} MCP {} re-enabled in another session, so this disable didn't last \u{2014} enable then disable {} in /mcp to make it stick. Left alone, {} on the next launch.",
            one(reenabled, "server was", "servers were"),
            one(reenabled, "it", "each"),
            one(reenabled, "it connects", "they connect"),
        );
        if still > 0 {
            text.push_str(&format!(" The other {still} {} disabled.", one(still, "remains", "remain")));
        }
        return Some(text);
    }
    let elsewhere: Vec<&UiServer> =
        chosen.iter().copied().filter(|server| server.status != "disabled" && off(&server.name)).collect();
    if elsewhere.is_empty() {
        return None;
    }
    let usable = elsewhere.iter().filter(|server| available(server)).count();
    let unreachable = elsewhere.iter().filter(|server| !available(server) && unconfigured(server)).count();
    let rest = elsewhere.len() - usable - unreachable;
    let mut parts = Vec::new();
    if rest > 0 {
        parts.push(format!(
            "{rest} MCP {} disabled in another session \u{2014} disable and re-enable {} in /mcp, or restart, to reconnect.",
            one(rest, "server was", "servers were"),
            one(rest, "it", "them"),
        ));
    }
    if unreachable > 0 {
        parts.push(format!(
            "{unreachable} MCP {} disabled in another session but {} configured yet, so there's nothing to reconnect.",
            one(unreachable, "server was", "servers were"),
            one(unreachable, "isn't", "aren't"),
        ));
    }
    if usable > 0 {
        parts.push(format!(
            "{usable} MCP {} still available in this session but {} disabled in another \u{2014} {} working here and won't reconnect after the next launch. Disable and re-enable {} in /mcp to keep {} on.",
            one(usable, "server is", "servers are"),
            one(usable, "was", "were"),
            one(usable, "it keeps", "they keep"),
            one(usable, "it", "them"),
            one(usable, "it", "them"),
        ));
    }
    Some(parts.join(" "))
}

async fn credits_text() -> String {
    use crate::usage_credits::{check, Check, INTERACTIVE_ONLY};
    match check(true, false).await {
        Check::Message(text) => text,
        Check::ConfirmAdminRequest(_) => INTERACTIVE_ONLY.to_string(),
        Check::Browser { url, opened: true } => format!("Browser opened to manage usage credits. If it didn't open, visit: {url}"),
        Check::Browser { url, opened: false } => format!("Visit {url} to manage usage credits."),
    }
}

fn parse_window(text: &str) -> Option<Option<u64>> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    let last = text.chars().last()?.to_ascii_lowercase();
    let multiplier = match last {
        'm' => Some(1e6),
        'k' => Some(1e3),
        _ => None,
    };
    let value = match multiplier {
        Some(multiplier) => leading_float(&text[..text.len() - 1]) * multiplier,
        None => text.parse::<f64>().unwrap_or(f64::NAN),
    };
    let value = if multiplier.is_none() && (100.0..=1000.0).contains(&value) { value * 1000.0 } else { value };
    if value.is_nan() || value < 100_000.0 || value > 1_000_000.0 {
        return None;
    }
    Some(Some(value.round() as u64))
}

fn leading_float(text: &str) -> f64 {
    let text = text.trim_start();
    let mut end = 0;
    let mut dot = false;
    for (index, ch) in text.char_indices() {
        match ch {
            '0'..='9' => end = index + 1,
            '.' if !dot => dot = true,
            '+' | '-' if index == 0 => {}
            _ => break,
        }
    }
    text[..end].parse().unwrap_or(f64::NAN)
}

impl App {
    pub(super) async fn twin_text(&mut self, name: &str, args: &str) -> Option<String> {
        Some(match name {
            "focus" => self.focus_twin(args),
            "advisor" => self.advisor_twin(args),
            "mcp" => self.mcp_twin(args).await,
            "autocompact" if !args.trim().is_empty() => self.autocompact_set(args),
            "fast" => self.fast_twin(args).await,
            "usage-credits" => credits_text().await,
            "extra-usage" => format!("{}\n\n{}", crate::usage_credits::RENAMED, credits_text().await),
            _ => return None,
        })
    }

    pub(super) fn focus_command(&mut self) {
        *FLAG_VIEW_MODE.lock() = None;
        let text = if !self.fullscreen {
            if view_mode(&self.cwd).as_deref() == Some("focus") {
                format!("Focus view is set by \"viewMode\": \"focus\" in settings.json \u{2014} remove it there and restart Claude Code to turn it off. {FOCUS_FULLSCREEN}")
            } else if self.brief_transcript || brief_transcript() {
                self.brief_transcript = false;
                if brief_transcript() {
                    crate::config::set_global_path(&["briefTranscript"], Some(Value::Bool(false)));
                }
                format!("Focus view disabled. {FOCUS_FULLSCREEN}")
            } else {
                FOCUS_FULLSCREEN.to_string()
            }
        } else {
            let on = !self.brief_transcript;
            self.brief_transcript = on;
            if brief_transcript() != on {
                crate::config::set_global_path(&["briefTranscript"], Some(Value::Bool(on)));
            }
            (if on { "Focus view enabled" } else { "Focus view disabled" }).to_string()
        };
        self.push_system(text);
    }

    fn focus_twin(&mut self, args: &str) -> String {
        let arg = args.trim().to_lowercase();
        let on = match arg.as_str() {
            "on" => true,
            "off" => false,
            "" => !focus_on(&self.cwd),
            other => return format!("Unknown argument \"{other}\". Use: /focus [on|off]"),
        };
        *FLAG_VIEW_MODE.lock() = Some(if on { "focus" } else { "default" });
        self.brief_transcript = on;
        let now = focus_on(&self.cwd);
        if now != on {
            return format!("Focus view is set by a managed \"viewMode\" setting \u{2014} it stays {}", if now { "on" } else { "off" });
        }
        (if on { "Focus view enabled" } else { "Focus view disabled" }).to_string()
    }

    fn advisor_twin(&mut self, args: &str) -> String {
        if !crate::config::advisor_tool_enabled() {
            return "The advisor is not available".to_string();
        }
        let usage = format!("Usage: /advisor <{}>", crate::advisor::offered().into_iter().chain(["off"]).collect::<Vec<_>>().join("|"));
        let arg = args.trim().to_lowercase();
        if arg.is_empty() || STATUS_WORDS.contains(&arg.as_str()) || HELP_WORDS.contains(&arg.as_str()) {
            let current = match crate::config::advisor_model() {
                Some(model) => format!("Advisor: {}", crate::advisor::label(&model)),
                None => "Advisor: off".to_string(),
            };
            return format!("{current}\n{usage}");
        }
        let choice = if arg == "unset" { "off" } else { arg.as_str() };
        let session = self.rt.api.request_scope().ok().map(|scope| scope.session_id().to_string());
        crate::advisor::set(choice, &self.model, None, true, session.as_deref())
    }

    async fn mcp_twin(&mut self, args: &str) -> String {
        const USAGE: &str = "Usage: /mcp [reconnect|enable|disable [<server>|all]]. With no server name, applies to all.";
        const CHECK: &str = " Run `/mcp` in the terminal to check.";
        const STATUS: &str = " Run `/mcp` in the terminal to see status.";
        let servers: Vec<UiServer> =
            crate::mcp::ui_servers().into_iter().filter(|server| server.name != crate::mcp::IDE_SERVER).collect();
        let text = args.trim();
        let lower = text.to_lowercase();
        if text.is_empty() || STATUS_WORDS.contains(&lower.as_str()) {
            if servers.is_empty() {
                return format!("No MCP servers are configured. Add one with `claude mcp add`.\n{USAGE}");
            }
            let count = |test: fn(&UiServer) -> bool| servers.iter().filter(|server| test(server)).count();
            let connected = count(|server| server.status == "connected");
            let cached = count(|server| server.status == "cached");
            let connecting = count(|server| server.status == "pending");
            let not_configured = count(unconfigured);
            let retry = count(failing);
            let disabled = count(|server| server.status == "disabled");
            let not_connected = servers.len() - connected - cached - connecting - disabled - not_configured;
            let mut out = format!("{} MCP {}: {connected} connected, ", servers.len(), if servers.len() == 1 { "server" } else { "servers" });
            if cached > 0 {
                out.push_str(&format!("{cached} cached, "));
            }
            if connecting > 0 {
                out.push_str(&format!("{connecting} connecting, "));
            }
            out.push_str(&format!("{not_connected} not connected, "));
            if not_configured > 0 {
                out.push_str(&format!("{not_configured} not configured, "));
            }
            out.push_str(&format!("{disabled} disabled."));
            if retry > 0 {
                out.push_str(" Reply `/mcp reconnect all` here to retry.");
            }
            out.push_str(&format!(" Use `/mcp` in the terminal for details.\n{USAGE}"));
            return out;
        }
        if HELP_WORDS.contains(&lower.as_str()) {
            return USAGE.to_string();
        }
        let (action, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let action = action.to_lowercase();
        let target = match rest.trim() {
            "" => "all",
            rest => rest,
        };
        if !matches!(action.as_str(), "reconnect" | "enable" | "disable") {
            return format!("\"{}\" isn't a recognized /mcp action. Try reconnect, enable, or disable.", quoted(&action));
        }
        let all = target == "all";
        let chosen: Vec<&UiServer> = servers.iter().filter(|server| all || server.name == target).collect();
        if chosen.is_empty() {
            return if all {
                "No MCP servers are configured. Add one with `claude mcp add`.".to_string()
            } else {
                format!("There's no MCP server named \"{}\". Run `/mcp` in the terminal to see configured servers.", quoted(target))
            };
        }
        // A connection attempt that ran (its outcome is the server's new
        // state) or one refused before it started.
        let attempt = |name: String, enable: bool| async move {
            let outcome = if enable { crate::mcp::enable_server(&name).await } else { crate::mcp::reconnect_server(&name).await };
            let status = crate::mcp::status_of(&name).unwrap_or_default();
            match outcome {
                Ok(()) => Ok(status),
                Err(_) if matches!(status.as_str(), "failed" | "needs-auth") => Ok(status),
                Err(error) => Err(error),
            }
        };
        let after = |status: &str| {
            if status == "needs-auth" {
                " Authenticate with `/mcp` in the terminal."
            } else {
                " Check its config with `/mcp` in the terminal."
            }
        };
        let pending_approval = || format!("\"{}\" is pending approval. Approve it with `/mcp` in the terminal first.", quoted(target));
        if action == "reconnect" {
            if !all {
                let server = chosen[0];
                match server.status.as_str() {
                    "disabled" => {
                        return with_hint(
                            format!("\"{}\" is disabled.", quoted(target)),
                            format!(" Run `/mcp enable {target}` to bring it back."),
                            target,
                        );
                    }
                    "pending" => {
                        return format!(
                            "\"{}\" is already reconnecting \u{2014} retries can take a few minutes when a server keeps failing.",
                            quoted(target)
                        );
                    }
                    "needs-approval" => return pending_approval(),
                    _ => {}
                }
                return match attempt(server.name.clone(), false).await {
                    Ok(status) if status == "connected" => format!("Reconnected \"{}\".", quoted(target)),
                    Ok(status) => format!("Couldn't reconnect \"{}\" ({}).{}", quoted(target), state_label(&status), after(&status)),
                    Err(error) => format!("Couldn't reconnect \"{}\" \u{2014} {error}.{CHECK}", quoted(target)),
                };
            }
            let note = out_of_band(&chosen, true);
            let targets: Vec<String> = chosen.iter().filter(|server| failing(server) && !persisted_off(&server.name)).map(|server| server.name.clone()).collect();
            if targets.is_empty() {
                let disabled = chosen.iter().filter(|server| server.status == "disabled").count();
                let unreachable = chosen.iter().filter(|server| unconfigured(server) && !persisted_off(&server.name)).count();
                if disabled == 0 && note.is_none() && unreachable > 0 {
                    return format!("{unreachable} MCP {} configured yet, so there's nothing to reconnect. The rest are already connected or connecting.", if unreachable == 1 { "server isn't" } else { "servers aren't" });
                }
                let mut parts = Vec::new();
                if disabled > 0 {
                    parts.push(format!("{disabled} MCP {} disabled. Run `/mcp enable all` to bring {} back.", if disabled == 1 { "server is" } else { "servers are" }, if disabled == 1 { "it" } else { "them" }));
                }
                parts.extend(note);
                if unreachable > 0 {
                    parts.push(format!("{unreachable} MCP {} configured yet, so there's nothing to reconnect.", if unreachable == 1 { "server isn't" } else { "servers aren't" }));
                }
                if !parts.is_empty() {
                    return parts.join(" ");
                }
                return "All enabled MCP servers are already connected or connecting.".to_string();
            }
            let mut connected = 0;
            for name in &targets {
                if matches!(attempt(name.clone(), false).await.as_deref(), Ok("connected")) {
                    connected += 1;
                }
            }
            let mut out = format!("Reconnected {connected} of {} MCP {}.", targets.len(), if targets.len() == 1 { "server" } else { "servers" });
            if let Some(note) = note {
                out.push(' ');
                out.push_str(&note);
            }
            out.push_str(STATUS);
            return out;
        }
        let enable = action == "enable";
        if !all && chosen.iter().any(|server| server.status == "needs-approval") {
            return pending_approval();
        }
        let changing: Vec<String> = chosen
            .iter()
            .filter(|server| if enable { server.status == "disabled" } else { !matches!(server.status.as_str(), "disabled" | "needs-approval") })
            .map(|server| server.name.clone())
            .collect();
        let state = if enable { "enabled" } else { "disabled" };
        if changing.is_empty() {
            if enable && !all && persisted_off(target) {
                return if chosen.iter().any(|server| available(server)) {
                    format!("\"{}\" is still available in this session, but another session disabled it \u{2014} it keeps working here and won't reconnect after the next launch. Disable and re-enable it in /mcp to persist the re-enable.", quoted(target))
                } else {
                    format!("\"{}\" was disabled in another session \u{2014} disable and re-enable it in /mcp, or restart, to reconnect", quoted(target))
                };
            }
            if !enable && !all && !persisted_off(target) {
                let long = format!("\"{target}\" was re-enabled in another session, so this disable didn't persist \u{2014} /mcp enable {target} then /mcp disable {target} makes it stick. Left alone, it connects on the next launch.");
                return if typable(target) && long.chars().count() <= 1024 {
                    long
                } else {
                    format!("\"{}\" was re-enabled in another session, so this disable didn't persist. Left alone, it connects on the next launch.", quoted(target))
                };
            }
            if all {
                if let Some(note) = out_of_band(&chosen, enable) {
                    let retry = if enable { chosen.iter().filter(|server| failing(server) && !persisted_off(&server.name)).count() } else { 0 };
                    return if retry > 0 { format!("{note} {}", retry_hint(retry)) } else { note };
                }
            }
            if enable {
                let unreached = chosen.iter().filter(|server| failing(server)).count();
                if unreached > 0 {
                    return if all {
                        format!("All MCP servers are already enabled, but {}", retry_hint(unreached))
                    } else {
                        with_hint(
                            format!("\"{}\" is already enabled but not connected.", quoted(target)),
                            format!(" Run `/mcp reconnect {target}` to retry."),
                            target,
                        )
                    };
                }
            }
            return if all {
                format!("All MCP servers are already {state}.")
            } else {
                format!("\"{}\" is already {state}.", quoted(target))
            };
        }
        let note = if all { out_of_band(&chosen, enable) } else { None };
        let mut outcomes = Vec::new();
        for name in &changing {
            outcomes.push(if enable {
                attempt(name.clone(), true).await
            } else {
                crate::mcp::disable_server(name).await;
                Ok("disabled".to_string())
            });
        }
        let done = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        if !all {
            if !enable {
                return format!("Disabled \"{}\".", quoted(target));
            }
            return match &outcomes[0] {
                Ok(status) if status == "connected" => format!("Enabled \"{}\".", quoted(target)),
                Ok(status) => format!(
                    "Enabled \"{}\", but it isn't connected yet{}.{}",
                    quoted(target),
                    if status == "failed" { String::new() } else { format!(" ({})", state_label(status)) },
                    after(status)
                ),
                Err(error) => format!("Couldn't enable \"{}\" \u{2014} {error}.{CHECK}", quoted(target)),
            };
        }
        let reached = if enable { outcomes.iter().filter(|outcome| outcome.as_deref() == Ok("connected")).count() } else { done };
        let pending = if enable && reached < done { format!(" ({} enabled but not yet connected)", done - reached) } else { String::new() };
        let unchanged = changing.len() - done;
        let mut out = format!("{} {done} MCP {}{pending}", if enable { "Enabled" } else { "Disabled" }, if done == 1 { "server" } else { "servers" });
        if unchanged > 0 {
            out.push_str(&format!(" ({unchanged} couldn't be changed)"));
        }
        out.push('.');
        if let Some(note) = note {
            out.push(' ');
            out.push_str(&note);
        }
        out.push_str(STATUS);
        out
    }

    fn autocompact_set(&mut self, args: &str) -> String {
        let usable_env = crate::runtime_env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .ok()
            .is_some_and(|raw| crate::localcmd::compact_window(raw.trim()).is_some());
        if usable_env {
            return "CLAUDE_CODE_AUTO_COMPACT_WINDOW is set and takes precedence. Unset it to change this setting.".to_string();
        }
        let arg = args.trim();
        let lower = arg.to_lowercase();
        let parsed = if matches!(lower.as_str(), "reset" | "unset" | "default") { Some(None) } else { parse_window(&lower) };
        let Some(window) = parsed else {
            return format!("Couldn't parse '{arg}'. Expected 'auto' or 100k\u{2013}1M tokens (e.g. 500k, 200000, or 200 as shorthand)");
        };
        let key = crate::model::canonical(&self.model);
        let value = window.map_or_else(|| Value::String("auto".into()), Value::from);
        let saved = crate::config::transact_user_settings(|object| {
            crate::config::set_path_in(object, &["modelSettings", key.as_str(), "autoCompactWindow"], Some(value));
            Ok(())
        });
        if let Err(error) = saved {
            return format!("Couldn't save setting: {error}");
        }
        let row = crate::model::info(&self.model);
        let (label, max) = match row {
            Some(row) => (row.display.to_string(), row.context_window),
            None => (self.model.clone(), crate::config::catalog_or_assumed_window(&self.model)),
        };
        let resolved = crate::compact::settings_window(&self.model);
        let overridden = resolved != window;
        let applied = resolved.map_or(max, |saved| saved.min(max));
        let size = crate::localcmd::window_size;
        let lead = format!("Auto-compact window for {label}");
        match window {
            None if overridden => format!("{lead} set to auto in settings, but a higher-priority override is active ({} tokens)", size(applied)),
            None => format!("{lead} set to auto"),
            Some(asked) => {
                let tail = if overridden {
                    format!(", but a higher-priority override is active ({} tokens)", size(applied))
                } else if applied < asked {
                    format!(" (capped to model limit of {})", size(applied))
                } else {
                    String::new()
                };
                format!("{lead} set to {} tokens{tail}", size(asked))
            }
        }
    }

    async fn fast_twin(&mut self, args: &str) -> String {
        use crate::fast_mode;
        if !fast_mode::available() {
            return fast_mode::unavailable_text(fast_mode::Ask::default()).unwrap_or_else(|| "Fast mode is not available".to_string());
        }
        let arg = args.trim().to_lowercase();
        let enable = match arg.as_str() {
            "on" => true,
            "off" => false,
            "" => !fast_mode::session_on() || fast_mode::rejected(&self.model),
            other => return format!("Unknown argument \"{other}\". Use: /fast [on|off]"),
        };
        let session = crate::startup_fetch::Session {
            print: false,
            claude_ai: self.rt.api.claude_ai_login(),
            api_key: self.rt.api.api_key(),
        };
        fast_mode::prefetch_bounded(&session).await;
        match fast_mode::toggle(enable, true, &self.model) {
            Ok(applied) => {
                if let Some(target) = &applied.promote {
                    super::fast_mode_ui::promote(self, target);
                }
                if let Some(text) = applied.deprecation() {
                    self.notifications.add(super::notifications::opus48_fast_mode_deprecation(text), std::time::Instant::now());
                }
                applied.text(fast_mode::GLYPH)
            }
            Err(refusal) => refusal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_parse_like_the_reference() {
        assert_eq!(parse_window("auto"), Some(None));
        assert_eq!(parse_window("500k"), Some(Some(500_000)));
        assert_eq!(parse_window("1m"), Some(Some(1_000_000)));
        assert_eq!(parse_window("200"), Some(Some(200_000)));
        assert_eq!(parse_window("200000"), Some(Some(200_000)));
        assert_eq!(parse_window("50k"), None);
        assert_eq!(parse_window("2m"), None);
        assert_eq!(parse_window("lots"), None);
    }

    #[test]
    fn names_are_quoted_safely() {
        assert_eq!(quoted("my `server`"), "my server");
        assert_eq!(with_hint("a".into(), "b".into(), "srv"), "ab");
        assert_eq!(with_hint("a".into(), "b".into(), "bad name"), "a");
    }
}
