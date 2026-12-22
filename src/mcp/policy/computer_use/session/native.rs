//! The native bridge gets only resolved identities and validated actions, never
//! model-provided event dictionaries. Frames and takeover consent are per chat.
use super::*;
use anyhow::bail;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

mod frame;
mod lock;
mod tools;

#[cfg(test)]
mod tests;

pub(super) const NO_GRANTS: &str = "No applications are granted for this session. Call request_access first.";
const NO_FRAME: &str = "Acting on a window in the background requires a current app_screenshot of that window, and there is none (none taken yet, or it was dropped by app_release). Take an app_screenshot of this window (pass window_id if it is not the app's default window), then retry.";
pub(super) const TCC: &str = "Accessibility and Screen Recording permissions are required. Call request_access to show the permission panel.";
const DECLINED: &str = "The user declined to let this session take over the screen. That's a separate consent from granting an app: approving an app for the background app_* tools does NOT approve a takeover, and request_access can't obtain it. Stay with the app_* tools and tell the user what is left undone; do not try again unless they tell you to.";
/// 337 `B`, appended to refusals that a workaround must not get around.
const NO_WORKAROUND: &str = " Do not attempt to work around this restriction \u{2014} never use scripting, automation tools, shell commands, or any other method to send clicks or keystrokes to this app.";
/// 337 `Xi`.
const HELD_STILL_WORKS: &str = "While the button is down, moving, scrolling, screenshots, zooming and waiting still work.";

pub(super) use lock::held_message;

pub(super) trait Desktop {
    fn permissions(&self) -> bool;
    fn invoke(&self, method: &str, args: Value) -> Result<Value>;
    fn apps(&self) -> Result<Vec<App>> {
        serde_json::from_value(self.invoke("apps.listInstalledWithRunning", Value::Null)?).map_err(Into::into)
    }
    /// Raw input to a background window goes through `--computer-use-helper`.
    fn helper(&self, method: &str, params: Value) -> Result<Value, crate::mcp::policy::computer_use::helper::client::HelperError> {
        crate::mcp::policy::computer_use::helper::client::call(method, params)
    }
}

pub(super) struct Mac;
#[cfg(target_os = "macos")]
impl Desktop for Mac {
    fn permissions(&self) -> bool {
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        // SAFETY: non-prompting, parameterless system queries.
        unsafe { AXIsProcessTrusted() && CGPreflightScreenCaptureAccess() }
    }

    fn invoke(&self, method: &str, args: Value) -> Result<Value> {
        unsafe extern "C" {
            fn cu_invoke(request: *const u8, len: usize) -> *mut libc::c_char;
        }
        let request = serde_json::to_vec(&(method, args))?;
        // SAFETY: the synchronous bridge copies the input before dispatch and
        // returns either NULL or a strdup-owned, terminated JSON response.
        let ptr = unsafe { cu_invoke(request.as_ptr(), request.len()) };
        ensure!(!ptr.is_null(), "JSON encode failed");
        let decoded = unsafe { serde_json::from_slice::<Value>(std::ffi::CStr::from_ptr(ptr).to_bytes()) };
        unsafe { libc::free(ptr.cast()) };
        let result = decoded?;
        if let Some(message) = result["error"].as_str() { bail!("{message}"); }
        Ok(result)
    }
}

#[cfg(not(target_os = "macos"))]
impl Desktop for Mac {
    fn permissions(&self) -> bool { false }
    fn invoke(&self, _: &str, _: Value) -> Result<Value> { bail!(UNAVAILABLE) }
}

/// Accessibility and Screen Recording, each by its non-prompting preflight.
pub(crate) fn permission_states() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn AXIsProcessTrusted() -> bool;
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        // SAFETY: non-prompting, parameterless system queries.
        unsafe { (AXIsProcessTrusted(), CGPreflightScreenCaptureAccess()) }
    }
    #[cfg(not(target_os = "macos"))]
    (false, false)
}

// ---- Escape kill switch (2.1.346 `hotkey.registerEscape`, `[cu-esc]`) ------
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static ESCAPED: AtomicBool = AtomicBool::new(false);
static ESCAPE_APPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Escape stops the turn while a computer-use call runs, or between calls
/// when the user is in one of the granted apps (337 `R`, `k`).
#[cfg(target_os = "macos")]
extern "C" fn on_escape(frontmost: *const libc::c_char) {
    let in_flight = IN_FLIGHT.load(Ordering::SeqCst) > 0;
    // SAFETY: the tap passes a NUL-terminated UTF-8 string for this call only.
    let front = if frontmost.is_null() { String::new() } else { unsafe { std::ffi::CStr::from_ptr(frontmost) }.to_string_lossy().into_owned() };
    let granted = ESCAPE_APPS.lock().unwrap_or_else(|poison| poison.into_inner()).iter().any(|id| *id == front);
    if !in_flight && !granted {
        return;
    }
    crate::skills::debug_log_line("[cu-esc] user escape, aborting turn");
    ESCAPED.store(true, Ordering::SeqCst);
    if let Some(rt) = crate::async_hooks::bound_runtime() {
        crate::interrupt_hook::note(crate::interrupt_hook::Label::terminal());
        rt.abort.store(true, Ordering::SeqCst);
    }
}

fn register_escape(apps: &[Grant]) {
    *ESCAPE_APPS.lock().unwrap_or_else(|poison| poison.into_inner()) = apps.iter().map(|g| g.app.bundle_id.clone()).collect();
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn cu_escape_register(handler: extern "C" fn(*const libc::c_char)) -> bool;
        }
        // SAFETY: the handler is a plain function and lives for the process.
        if unsafe { cu_escape_register(on_escape) } {
            crate::skills::debug_log_line("[cu-esc] registered");
        } else {
            crate::skills::debug_log_line("[cu-esc] registerEscape returned false");
        }
    }
}

fn unregister_escape() {
    ESCAPE_APPS.lock().unwrap_or_else(|poison| poison.into_inner()).clear();
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn cu_escape_unregister();
        }
        // SAFETY: idempotent teardown of the tap thread.
        unsafe { cu_escape_unregister() };
    }
}

/// Our own Escape key presses do not count as the user's (337 `Rma`).
fn expect_own_escape() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn cu_escape_expected();
        }
        // SAFETY: stores a timestamp.
        unsafe { cu_escape_expected() };
    }
}

fn aborted() -> bool {
    ESCAPED.load(Ordering::SeqCst) || crate::async_hooks::bound_runtime().is_some_and(|rt| rt.abort.load(Ordering::SeqCst))
}

struct InFlight;
impl InFlight {
    fn enter() -> Self {
        if IN_FLIGHT.fetch_add(1, Ordering::SeqCst) == 0 {
            ESCAPED.store(false, Ordering::SeqCst);
        }
        Self
    }
}
impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

// ---- Hide before action (2.1.346 `prepareForAction`, `hiddenDuringTurn`) --
/// Apps hidden for full-screen actions this turn; they come back when it ends.
static HIDDEN_DURING_TURN: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Set when an app was hidden, so a turn that hid nothing ends at no cost.
static ANY_HIDDEN: AtomicBool = AtomicBool::new(false);

/// 337 `wr` at turn end: the apps hidden this turn are shown again, waiting at
/// most 5 s (337 `IM`) for the unhide to finish.
pub(crate) async fn turn_ended() {
    if !ANY_HIDDEN.swap(false, Ordering::AcqRel) {
        return;
    }
    let ids = std::mem::take(&mut *HIDDEN_DURING_TURN.lock().unwrap_or_else(|poison| poison.into_inner()));
    if ids.is_empty() {
        return;
    }
    let unhide = tokio::task::spawn_blocking(move || Mac.invoke("apps.unhide", json!(ids)));
    if let Ok(Ok(Err(error))) = tokio::time::timeout(Duration::from_millis(5000), unhide).await {
        crate::skills::debug_log_line(&format!("[Computer Use MCP] auto-unhide failed: {error}"));
    }
}

/// 337 `l()`: a `tengu_malort_pedway` switch that is on unless served off
/// (`hideBeforeAction`, `autoTargetDisplay`).
fn pedway_on(key: &str) -> bool {
    config::growthbook_feature("tengu_malort_pedway").is_none_or(|feature| feature[key] != false)
}

/// 337 `Me`, `na` and `Xu`: the full-screen calls that hide the apps that are
/// not granted before they run (zoom and waiting do not).
fn hides_first(name: &str, args: &Value) -> bool {
    matches!(name, "screenshot" | "left_click" | "double_click" | "triple_click" | "right_click" | "middle_click" | "type" | "key"
        | "scroll" | "left_click_drag" | "mouse_move" | "left_mouse_down" | "left_mouse_up" | "hold_key")
        || name == "computer_batch" && !tools::only_waits(args)
}

/// JS `String(number)` for the values these messages print.
pub(super) fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 { format!("{}", n as i64) } else { format!("{n}") }
}

#[derive(Default)]
pub(super) struct Control {
    takeover: Option<i64>,
    display: Option<Value>,
    windows: Vec<Value>,
    lock: lock::Lock,
    /// `switch_display` pin; None selects the main display.
    pinned_display: Option<u32>,
    /// Process that got `left_mouse_down` and still has the button.
    held_button: Option<i64>,
    action_seq: u64,
    /// The display screenshots go to while none is pinned (337 `selectedDisplayId`).
    selected_display: Option<u32>,
    /// The granted apps the display was last resolved for (337 `displayResolvedForApps`).
    resolved_for: Option<String>,
    /// Apps hidden since the last screenshot said so (337 `hiddenPendingNote`).
    hidden_note: Vec<(String, String)>,
}

impl Control {
    pub(super) fn refresh(&mut self, apps: &[Grant], valid: impl FnOnce(i64) -> bool) {
        if self.takeover.is_some_and(|at| !valid(at)) { self.release_display(); }
        self.windows.retain(|w| apps.iter().any(|g| g.app.bundle_id == w["bundleId"]));
        if apps.is_empty() { self.display = None; }
        self.unlock_unused();
    }

    fn unlock_unused(&mut self) {
        if self.windows.is_empty() && self.display.is_none() && self.held_button.is_none() && self.lock.is_held() {
            self.lock.release();
            unregister_escape();
            // 337 `Nt`: with nothing held the raw-input helper is let go.
            crate::mcp::policy::computer_use::helper::client::cancel_all();
        }
    }

    fn release_display(&mut self) {
        self.takeover = None;
        self.display = None;
        self.unlock_unused();
    }

    /// Another live session's hold on `<config>/computer-use.lock`.
    pub(super) fn other_holder(&self, session: &str) -> Option<String> {
        self.lock.other_holder(session)
    }

    /// 337 `acquireCuLock` for full-screen control; 337 `acquireAppLock` then
    /// `checkAppLock` (`blockedBy: "exclusive"`) for a background window.
    fn acquire(&mut self, session: &str, apps: &[Grant], full: bool) -> Result<()> {
        let fresh = !self.lock.is_held();
        match self.lock.acquire(session)? {
            lock::Acquired::Held => {
                if fresh { register_escape(apps); }
                Ok(())
            }
            lock::Acquired::Blocked(holder) if full => bail!(held_message(&holder)),
            lock::Acquired::Blocked(_) => bail!("Another Claude Code session is using computer use, which holds it until that session exits, so other windows and apps fail the same way. Tell the user, and do not retry until they say it has ended."),
        }
    }

    fn release_app(&mut self, args: &Value) -> Result<Value> {
        let window = args.get("window_id").and_then(Value::as_f64);
        let message = match args.get("app").and_then(Value::as_str) {
            Some(id) => {
                self.windows.retain(|w| w["bundleId"] != id || window.is_some_and(|n| w["resolvedWindowId"].as_f64() != Some(n)));
                let name = name_or(id, "(name withheld)");
                match window { Some(n) => format!("Released {name} window_id {}.", js_number(n)), None => format!("Released {name}.") }
            }
            None => {
                ensure!(window.is_none(), "`window_id` requires `app` \u{2014} pass both to release one window, just `app` to release all of that app's windows, or neither to release everything.");
                self.windows.clear();
                "All app locks released.".into()
            }
        };
        self.unlock_unused();
        Ok(Value::String(message))
    }

    /// 337 `Eed`: in background app-mode the cursor is where this session's
    /// last app_* action landed.
    fn background_cursor(&self) -> Value {
        let note = "background app-mode: x/y is where your own last app_* action landed, in that window's app_screenshot coordinates (null: no click or typing at a point yet). The user's live cursor is not reported in this mode, only under full-screen control (request_full_control) while holding no app windows.";
        let last = self.windows.iter().filter(|w| w.get("lastPoint").is_some()).max_by_key(|w| w["lastSeq"].as_u64().unwrap_or(0));
        Value::String(match last {
            None => json!({"coordinateSpace":"app_screenshot_pixels","x":null,"y":null,"note":note}),
            Some(w) => json!({"coordinateSpace":"app_screenshot_pixels","app":id_or(w["bundleId"].as_str().unwrap_or_default(), "(id withheld)"),
                "window_id":w["resolvedWindowId"],"x":w["lastPoint"][0],"y":w["lastPoint"][1],"note":note}),
        }.to_string())
    }
}

/// 337 `Nz`: a display name that is safe to print, or the fallback.
pub(super) fn name_or(name: &str, fallback: &str) -> String {
    let name = name.trim().replace(['\u{2018}', '\u{2019}'], "'").replace(['\u{201C}', '\u{201D}'], "\"").replace('\u{2026}', "...");
    let ok = !name.is_empty() && name.encode_utf16().count() <= 40
        && name.chars().all(|c| c.is_alphanumeric() || "_ .&'\"()+-\u{2013}\u{2014}\u{2192}\u{2318}\u{2325}\u{2303}\u{21E7}".contains(c));
    if ok { name } else { fallback.into() }
}

/// 337 `Br`: an identifier that is safe to print, or the fallback.
pub(super) fn id_or(id: &str, fallback: &str) -> String {
    let ok = !id.is_empty() && id.encode_utf16().count() <= 1024
        && !id.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '<' | '>' | '"' | '\u{E0000}'..='\u{E007F}'));
    if ok { id.into() } else { fallback.into() }
}

fn window_id(args: &Value) -> Result<Option<u32>> {
    args.get("window_id").map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n != 0).context("window_id must be a positive integer")).transpose()
}

fn pair(args: &Value, key: &str) -> Result<[f64; 2]> {
    let coord = args.get(key).with_context(|| format!("{key} is required"))?;
    let pair = coord.as_array().filter(|a| a.len() == 2).with_context(|| format!("{key} must be an array of length 2"))?;
    let number = |i: usize| pair[i].as_f64().filter(|n| n.is_finite() && *n >= 0.0)
        .with_context(|| format!("{key} must be a tuple of non-negative finite numbers"));
    Ok([number(0)?, number(1)?])
}

/// A point of the frame in global display points. A window frame takes its
/// right and bottom edge too (337 `dr`, `Zt`); a display frame does not.
fn place(at: [f64; 2], frame: &Value, drag: bool) -> Result<[f64; 2]> {
    let [x, y] = at;
    let w = frame["width"].as_f64().context(UNAVAILABLE)?;
    let h = frame["height"].as_f64().context(UNAVAILABLE)?;
    let bounds = &frame["bounds"];
    let (bw, bh) = (bounds["w"].as_f64().context(UNAVAILABLE)?, bounds["h"].as_f64().context(UNAVAILABLE)?);
    let (local_x, local_y) = if frame["bundleId"].is_string() {
        ensure!(x <= w && y <= h, "The point ({}, {}) lies outside the coordinate frame ({}\u{d7}{}): nothing was sent.{}", js_number(x), js_number(y), js_number(w), js_number(h),
            if drag { " A background drag cannot leave its window." } else { " If what you aim at is in the element list, use its element_index." });
        ((x * bw / w).min((bw - 1.).max(0.)), (y * bh / h).min((bh - 1.).max(0.)))
    } else {
        ensure!(x < w && y < h, "[{x}, {y}] is outside the coordinate frame");
        (x * bw / w, y * bh / h)
    };
    Ok([bounds["x"].as_f64().context(UNAVAILABLE)? + local_x, bounds["y"].as_f64().context(UNAVAILABLE)? + local_y])
}

fn point(args: &Value, key: &str, frame: &Value) -> Result<[f64; 2]> {
    place(pair(args, key)?, frame, false)
}

pub(super) fn key_code(key: &str) -> Result<u16> {
    // ANSI virtual key positions. Text uses Unicode events instead.
    const ANSI: &[u8] = b"asdfhgzxcv\0bqweryt123465=97-80]ou[ip\0lj'k;\\,/nm.";
    Ok(match key {
        "return" | "enter" => 36, "tab" => 48, "space" => 49, "`" => 50,
        "backspace" => 51, "escape" | "esc" => 53, "home" => 115, "pageup" => 116,
        "delete" | "del" => 117, "end" => 119, "pagedown" => 121,
        "left" => 123, "right" => 124, "down" => 125, "up" => 126,
        "f1" => 122, "f2" => 120, "f3" => 99, "f4" => 118, "f5" => 96, "f6" => 97,
        "f7" => 98, "f8" => 100, "f9" => 101, "f10" => 109, "f11" => 103, "f12" => 111,
        _ if key.len() == 1 && key.is_ascii() && key != "\0" => ANSI.iter().position(|k| *k == key.as_bytes()[0])
            .with_context(|| format!("Invalid key name: {key}"))? as u16,
        _ => bail!("Invalid key name: {key}"),
    })
}

fn modifiers(chord: &str) -> Result<u64> {
    let mut flags = 0;
    if !chord.is_empty() {
        for name in chord.split('+') {
            flags |= match name {
                "cmd" | "command" | "meta" => 1 << 20, "shift" => 1 << 17,
                "alt" | "option" => 1 << 19, "ctrl" | "control" => 1 << 18,
                _ => bail!("Use only modifier keys (shift, ctrl, alt, cmd) in the text parameter."),
            };
        }
    }
    Ok(flags)
}

fn system_combo(flags: u64, code: u16) -> bool {
    const CMD: u64 = 1 << 20;
    const OPT: u64 = 1 << 19;
    const CTRL: u64 = 1 << 18;
    const SHIFT: u64 = 1 << 17;
    let command = flags & CMD != 0;
    let option = flags & OPT != 0;
    let shift = flags & SHIFT != 0;
    let control = flags & CTRL != 0;
    // Classify the physical key after resolving aliases. In particular, the
    // screenshot chords include both clipboard and ordinary variants.
    command && (matches!(code, 12 | 48 | 49 | 96) || option && matches!(code, 4 | 53)
        || shift && matches!(code, 20..=23 | 26 | 27 | 28 | 39))
        || control && matches!(code, 122 | 120 | 99 | 98 | 100 | 125 | 126)
        || option && matches!(code, 103 | 100)
}

/// A key chord: its modifier flags and key code.
fn chord(raw: &str, background: bool) -> Result<(u64, u16)> {
    let chord = raw.to_ascii_lowercase();
    let (mods, key) = chord.rsplit_once('+').unwrap_or(("", &chord));
    let flags = modifiers(mods)?;
    let code = key_code(match key {
        "delete" | "del" if background => "backspace",
        "forward_delete" => "delete",
        _ => key,
    })?;
    Ok((flags, code))
}

fn input(name: &str, args: &Value, frame: &Value, system: bool) -> Result<(Value, String)> {
    let background = name.starts_with("app_");
    let index = args.get("element_index");
    let focused = args.get("target");
    ensure!(focused.is_none_or(|v| background && v == "focused") && index.is_none_or(|_| background), "{NO_FRAME}");
    ensure!([index, focused, args.get("coordinate")].into_iter().flatten().count() <= 1, "{NO_FRAME}");
    let mut event = json!({"background":background,"frame":{
        "bundleId":frame["bundleId"], "pid":frame["pid"], "resolvedWindowId":frame["resolvedWindowId"],
        "displayId":frame["displayId"], "bounds":frame["bounds"]
    }});
    let text = match name {
        "type" | "app_type" => {
            let text = args["text"].as_str().context("\"text\" must be a string.")?;
            ensure!(!text.chars().any(|c| c.is_control() && c != '\n'), "{UNAVAILABLE}");
            event["kind"] = json!("type");
            event["text"] = json!(text);
            ensure!(args.get("mode").is_none_or(|v| v == "replace" || v == "insert"), "{UNAVAILABLE}");
            event["overwriteExisting"] = json!(args["overwrite_existing"] == true);
            event["replace"] = json!(args["mode"] == "replace");
            format!("Typed {} grapheme(s).", bun_width::graphemes::graphemes(text).into_iter().count())
        }
        "key" | "app_key" => {
            let raw = args[if background { "combo" } else { "text" }].as_str().context("text is required")?;
            let (flags, code) = chord(raw, background)?;
            if background {
                ensure!(flags == 0 && matches!(code, 36 | 48 | 49 | 51 | 53 | 115 | 116 | 117 | 119 | 121 | 123..=126)
                    || flags == 1 << 20 && code == 0
                    || flags == 1 << 17 && matches!(code, 48 | 115 | 116 | 119 | 121 | 123..=126), "{UNAVAILABLE}");
            }
            if system_combo(flags, code) {
                ensure!(system, "\"{raw}\" is a system-level shortcut. Request the `systemKeyCombos` grant via request_access to use it.");
            }
            let repeat = args.get("repeat").map_or(Some(1), Value::as_u64).filter(|n| *n > 0).context("repeat must be a positive integer")?;
            ensure!(repeat <= 100, "repeat exceeds maximum of 100");
            if code == 53 { expect_own_escape(); }
            event["kind"] = json!("key");
            event["code"] = json!(code);
            event["flags"] = json!(flags);
            event["repeat"] = json!(repeat);
            if repeat == 1 { "Key pressed.".into() } else { format!("Key pressed {repeat} times.") }
        }
        "scroll" | "app_scroll" => {
            // 337 `app_scroll` (@352,183,322): a missing amount is 0; a
            // horizontal one is refused once the target is resolved.
            let (dx, dy) = if background {
                (args["dx"].as_f64().unwrap_or(0.), args["dy"].as_f64().unwrap_or(0.))
            } else {
                let n = args["scroll_amount"].as_u64().context("scroll_amount must be a non-negative int")?;
                ensure!(n <= 100, "scroll_amount exceeds maximum of 100");
                let n = n as f64;
                match args["scroll_direction"].as_str() {
                    Some("up") => (0., -n), Some("down") => (0., n), Some("right") => (n, 0.), Some("left") => (-n, 0.),
                    _ => bail!("scroll_direction must be 'up', 'down', 'left', or 'right'"),
                }
            };
            event["kind"] = json!("scroll");
            event["dx"] = json!(dx);
            event["dy"] = json!(dy);
            "Scrolled.".into()
        }
        "mouse_move" => { event["kind"] = json!("move"); "Moved.".into() }
        "app_focus" => { event["kind"] = json!("focus"); "Focused.".into() }
        "left_click_drag" => {
            event["kind"] = json!("drag");
            if args.get("start_coordinate").is_some() { event["start"] = json!(point(args, "start_coordinate", frame)?); }
            "Dragged.".into()
        }
        "left_click" | "double_click" | "triple_click" | "right_click" | "middle_click" | "app_click" => {
            let count = match name {
                "double_click" => 2, "triple_click" => 3,
                "app_click" => match args["count"].as_f64() { Some(n) if n == 2. => 2, Some(n) if n == 3. => 3, _ => 1 },
                _ => 1,
            };
            event["kind"] = json!("click");
            event["button"] = json!(match name { "right_click" => 1, "middle_click" => 2, _ => 0 });
            event["count"] = json!(count);
            event["flags"] = json!(if background { 0 } else { modifiers(&args["text"].as_str().unwrap_or_default().to_ascii_lowercase())? });
            "Clicked.".into()
        }
        _ => bail!(UNAVAILABLE),
    };
    if let Some(index) = index {
        frame::indexed_target(frame, index, &mut event)?;
    } else if focused.is_none() && (!matches!(name, "key" | "type" | "app_key" | "app_type") || args.get("coordinate").is_some()) {
        event["point"] = json!(point(args, "coordinate", frame)?);
    }
    Ok((event, text))
}

/// 337 `A6r`/`E6r`: calls that take the screen from the user.
fn takes_screen(name: &str, args: &Value) -> bool {
    !matches!(name, "request_access" | "list_granted_applications" | "list_apps" | "wait" | "cursor_position" | "switch_display")
        && !name.starts_with("app_") && !matches!(name, "release_full_control" | "request_full_control")
        && !(name == "computer_batch" && tools::only_waits(args))
}

/// 337 `eu`: what still runs while the left button is held.
fn runs_while_held(name: &str) -> bool {
    matches!(name, "mouse_move" | "scroll" | "left_mouse_up" | "screenshot" | "zoom" | "cursor_position" | "wait" | "computer_batch"
        | "list_apps" | "list_granted_applications" | "switch_display" | "release_full_control" | "request_full_control" | "app_release")
}

/// 337 `eut`: what to tell the model when only full-screen control could do a step.
fn takeover_advice(prefers_full: bool, approved: bool) -> &'static str {
    if prefers_full {
        "The user prefers full-screen control: if this answer names no background way, call app_release, then use the full-screen tools for this step."
    } else if approved {
        "Full-screen control is already approved in this session, but it takes the screen from the user. Only if no background way works, the task needs this step, and the user has not since stopped you on the screen: call app_release, then use the full-screen tools for it."
    } else {
        "Only if no background way works and the task needs this step: name the step in a line of text, then ask with request_full_control. If the user has already declined full-screen control, do not ask again unless they have since told you to: tell them what is left undone."
    }
}

impl Approvals {
    pub(super) async fn control(&mut self, account: &str, session: &str, name: &str, args: &Value) -> Result<Value> {
        if name == "app_release" { return self.desktop.release_app(args); }
        if name == "release_full_control" {
            self.desktop.release_display();
            return Ok(json!("Released full-screen control. The display overlay is off. Keep going with the app_* tools."));
        }
        let background = background_offered();
        let prefers_full = preferred_mode(&config::read_global_root()) == Some("Full control");
        let prefers_background = background && !prefers_full;
        let request = name == "request_full_control";
        ensure!(background || !(name.starts_with("app_") || request), "{UNAVAILABLE}");
        if self.desktop.held_button.is_some() && !runs_while_held(name) {
            bail!("This call was not run, because the left mouse button is already down. Call left_mouse_up to release it where the pointer is, then try again. {HELD_STILL_WORKS}");
        }
        if matches!(name, "read_clipboard" | "write_clipboard") && !self.desktop.windows.is_empty() {
            let kind = if name == "read_clipboard" { "read" } else { "write" };
            bail!("Clipboard {kind} is unavailable while you hold background app-locks \u{2014} the user keeps using their machine (and clipboard) while you work in the background. To put text into a field, app_type does it without the clipboard. The clipboard tools count as full-screen control, and are refused until app_release. {}",
                takeover_advice(prefers_full, self.desktop.takeover.is_some()));
        }
        if name == "cursor_position" {
            let full_ok = self.desktop.takeover.is_some() || prefers_full;
            if !self.desktop.windows.is_empty() || background && !full_ok {
                return Ok(self.desktop.background_cursor());
            }
        }
        let screen = takes_screen(name, args);
        let full = screen && !(name == "open_application" && (prefers_background && self.desktop.takeover.is_none() || !self.desktop.windows.is_empty()));
        if !request { ensure!(!self.apps.is_empty(), "{NO_GRANTS}"); }
        if request && (!prefers_background || self.desktop.takeover.is_some()) {
            return Ok(json!("Full-screen control is already available; it does not need to be approved again."));
        }
        if full && self.desktop.takeover.is_none() && prefers_background {
            let prompt = "Take over the screen?\nMikMik works in the background by default, so it's checking before switching to full-screen control.";
            crate::elicitation::confirm_computer_use(session, prompt.into(), [false; 3]).await.context(DECLINED)?;
            self.update_policy(account, session)?;
            self.desktop.takeover = Some(now());
        }
        if request {
            return Ok(json!(if self.apps.is_empty() {
                "Full-screen control approved. No application is granted yet, so request access to the apps you need next; once an app is granted, the full-screen tools (screenshot, left_click, type, ...) are allowed."
            } else { "Full-screen control approved. The full-screen tools (screenshot, left_click, type, ...) are allowed now." }));
        }
        if full && !self.desktop.windows.is_empty() {
            let mut held: Vec<String> = Vec::new();
            for w in &self.desktop.windows {
                let name = name_or(w["bundleId"].as_str().unwrap_or_default(), "an app");
                if !held.contains(&name) { held.push(name); }
            }
            bail!("This session is currently controlling {} in the background. Use the app_* tools, or call app_release first to switch to full-screen control.", held.join(", "));
        }
        ensure!(crate::elicitation::terminal_session().as_deref() == Some(session), "{UNAVAILABLE}");
        // 337 `ve`: waiting and choosing a monitor never take the lock.
        ensure!(Mac.permissions(), "{TCC}");
        if !matches!(name, "wait" | "switch_display") && !(name == "computer_batch" && tools::only_waits(args)) {
            self.desktop.acquire(session, &self.apps, full || !name.starts_with("app_"))?;
        }
        let started = now();
        let granted = self.apps.len();
        let outcome = {
            let _flight = InFlight::enter();
            self.run(&Mac, name, args, full).await
        };
        self.desktop.unlock_unused();
        if outcome.is_ok() {
            let time = now();
            self.last_used = Some(started);
            self.update_policy(account, session)?;
            // A revoke during a capture must not leak the previous image.
            ensure!(self.apps.len() == granted && crate::elicitation::terminal_session().as_deref() == Some(session), "{UNAVAILABLE}");
            self.last_used = Some(time);
        }
        outcome
    }

    /// The calls that wait (wait, hold_key, computer_batch) run here; the
    /// rest go straight to the native bridge.
    async fn run(&mut self, native: &impl Desktop, name: &str, args: &Value, full: bool) -> Result<Value> {
        if full && hides_first(name, args) && pedway_on("hideBeforeAction") {
            self.prepare_display(native);
        }
        match name {
            "wait" => tools::wait(args).await,
            "hold_key" => self.hold_key(native, args).await,
            "computer_batch" => self.batch(native, args).await,
            _ => self.execute(native, name, args, full),
        }
    }

    /// 337 `prepareForAction`: hide what is not granted on the target display.
    /// A failure is logged and the action goes on.
    fn prepare_display(&mut self, native: &impl Desktop) {
        let allowed: Vec<&String> = self.apps.iter().map(|g| &g.app.bundle_id).collect();
        let host = crate::runtime_env::var("__CFBundleIdentifier").unwrap_or_default();
        let display = self.desktop.pinned_display.or(self.desktop.selected_display);
        let answer = match native.invoke("apps.prepareDisplay", json!([allowed, host, display])) {
            Ok(answer) => answer,
            Err(error) => {
                crate::skills::debug_log_line(&format!("[computer-use] prepareForAction failed; continuing to action: {error}"));
                return;
            }
        };
        let mut turn = HIDDEN_DURING_TURN.lock().unwrap_or_else(|poison| poison.into_inner());
        for app in answer["hidden"].as_array().into_iter().flatten() {
            let Some(id) = app["bundleId"].as_str() else { continue };
            if !turn.iter().any(|known| known == id) {
                turn.push(id.to_owned());
                ANY_HIDDEN.store(true, Ordering::Release);
            }
            if !self.desktop.hidden_note.iter().any(|(known, _)| known == id) {
                self.desktop.hidden_note.push((id.to_owned(), app["displayName"].as_str().unwrap_or_default().to_owned()));
            }
        }
    }

    /// 337 `na` with `autoTargetDisplay`: the pinned display; else the last
    /// one, resolved again from the granted apps' windows whenever the granted
    /// apps changed. Gives the display to ask for and, when it is resolved
    /// again, the granted set to remember.
    fn display_target(&self, allowed: &[String]) -> (Option<u32>, Option<String>) {
        if self.desktop.pinned_display.is_some() || !pedway_on("autoTargetDisplay") {
            return (self.desktop.pinned_display.or(self.desktop.selected_display), None);
        }
        let mut key: Vec<&str> = allowed.iter().map(String::as_str).collect();
        key.sort_unstable();
        let key = key.join(",");
        let changed = self.desktop.resolved_for.as_deref() != Some(key.as_str());
        (self.desktop.selected_display, changed.then_some(key))
    }

    fn execute(&mut self, native: &impl Desktop, name: &str, args: &Value, full: bool) -> Result<Value> {
        ensure!(!self.apps.is_empty(), "{NO_GRANTS}");
        ensure!(native.permissions(), "{TCC}");
        match name {
            "switch_display" => return self.switch_display(native, args),
            "read_clipboard" | "write_clipboard" => return self.clipboard(native, name, args),
            "cursor_position" => return self.cursor_position(native),
            "left_mouse_down" | "left_mouse_up" => return self.mouse_button(native, name),
            _ => (),
        }
        let mut target = Value::Null;
        if !full || name == "open_application" {
            let app = args["app"].as_str().context("\"app\" must be a string.")?;
            let grant = self.granted(app).or_else(|| self.apps.iter().find(|g| name == "open_application" && g.app.display_name.eq_ignore_ascii_case(app)))
                .with_context(|| format!("\"{app}\" is not granted for this session. Call request_access first."))?;
            let id = &grant.app.bundle_id;
            if name == "open_application" {
                let opened = native.invoke("apps.open", json!([id, full]))?;
                let suffix = opened["firstWindowId"].as_u64().map(|n| format!(" (window_id {n})")).unwrap_or_default();
                return Ok(Value::String(if full { format!("Opened \"{app}\".") }
                    else if opened["wasAlreadyOpen"] == true { format!("\"{app}\" is already open{suffix}; nothing was started and its window was left where it is. Use app_list_windows or app_screenshot to act on it.") }
                    else if opened["cameToFront"] == true { format!("Opened \"{app}\"{suffix}, but its window came to the front over what the user was doing. Tell them so. While it stays in front, app_* actions on it are paused. Use app_list_windows or app_screenshot to act on it.") }
                    else { format!("Opened \"{app}\" in the background{suffix} — the user's frontmost app was not disturbed. Use app_list_windows or app_screenshot to act on it.") }));
            }
            if name == "app_list_windows" {
                // 337 `fc`: the listing is JSON text.
                let result = native.invoke("appScoped.listWindows", json!([id]))?;
                let windows: Vec<Value> = result.as_array().context(UNAVAILABLE)?.iter().map(|w| {
                    let mut item = json!({"window_id":w["windowId"],"title":name_or(w["rawTitle"].as_str().unwrap_or_default(), "(title withheld)"),
                        "is_main":w["isMain"],"is_minimized":w["isMinimized"],"is_hidden":w["isHidden"] == true,"is_off_space":w["isOffSpace"],"bounds":w["bounds"]});
                    if w["isAuxiliary"] == true { item["is_auxiliary"] = json!(true); }
                    item
                }).collect();
                return Ok(Value::String(Value::Array(windows).to_string()));
            }
            if name == "app_bring_to_current_space" {
                return tools::bring_to_current_space(native, &grant.app.clone(), args);
            }
            if name == "app_menu" {
                return tools::menu(native, &grant.app.clone(), grant.tier, args);
            }
            if name == "app_batch" {
                return self.app_batch(native, args);
            }
            let window = window_id(args)?;
            let prior = self.desktop.windows.iter().rev().find(|w| w["bundleId"] == *id && window.is_none_or(|n| w["resolvedWindowId"] == n));
            target = json!([id, window.map(Value::from).or_else(|| prior.map(|w| w["resolvedWindowId"].clone()))]);
        }
        if matches!(name, "screenshot" | "app_screenshot" | "zoom" | "app_zoom") {
            let scale = frame::scale(args)?;
            let zoom = matches!(name, "zoom" | "app_zoom");
            let previous_display = self.desktop.display.as_ref().and_then(|d| d["displayId"].as_u64());
            let region = if zoom {
                let previous = if full {
                    self.desktop.display.as_ref().context("take a screenshot before zooming (region coords are relative to it)")?
                } else {
                    self.desktop.windows.iter().find(|w| w["bundleId"] == target[0] && w["resolvedWindowId"] == target[1]).context(NO_FRAME)?
                };
                frame::region(args, previous)?
            } else { Value::Null };
            let mut frame = if full {
                let allowed: Vec<String> = self.apps.iter().map(|g| g.app.bundle_id.clone()).collect();
                // 337 `Cu`: a zoom reads the monitor of the screenshot it refines.
                let (display, resolve) = if zoom { (previous_display.and_then(|id| u32::try_from(id).ok()), None) } else { self.display_target(&allowed) };
                let frame = native.invoke(if zoom { "screenshot.captureRegion" } else { "screenshot.captureExcluding" }, json!([allowed, 0.75, scale, region, display, resolve.is_some()]))?;
                if !zoom && self.desktop.pinned_display.is_none() {
                    self.desktop.selected_display = frame["displayId"].as_u64().and_then(|id| u32::try_from(id).ok());
                    if resolve.is_some() { self.desktop.resolved_for = resolve; }
                }
                frame
            } else {
                native.invoke(if zoom { "appScoped.zoomWindow" } else { "appScoped.captureWindow" }, json!([target[0], target[1], scale, region]))?
            };
            let data = frame["base64"].take();
            ensure!(data.as_str().is_some_and(|v| !v.is_empty()), "JPEG encode failed");
            let mut image = json!({"type":"image","mimeType":"image/jpeg"});
            image["data"] = data;
            let mut content = vec![image];
            if zoom {
                if !full {
                    content.push(json!({"type":"text","text":format!("Zoomed region of window_id {}. Coordinates for app_click and the other app_* tools still refer to your app_screenshot of this window, never to this image.",target[1])}));
                }
            } else if full {
                // 337 `na`: the monitor, then what was hidden, then the scale.
                let mut notes = Vec::new();
                if let Some(shown) = frame["displayId"].as_u64() {
                    notes.extend(tools::monitor_note(&frame["displays"], shown, previous_display));
                }
                if let Some(object) = frame.as_object_mut() { object.remove("displays"); }
                notes.extend(tools::hidden_note(&std::mem::take(&mut self.desktop.hidden_note)));
                if scale != 1. {
                    notes.push(format!("{scale}-scale view; coordinate frame: {}x{}.", frame["width"], frame["height"]));
                    frame["scale"] = json!(scale);
                }
                content.splice(0..0, notes.into_iter().map(|text| json!({"type":"text","text":text})));
                self.desktop.display = Some(frame);
            } else {
                let window = frame["resolvedWindowId"].as_u64().context(NO_FRAME)?;
                ensure!(target[1].is_null() || target[1] == window, "{NO_FRAME}");
                frame["bundleId"] = target[0].take();
                let previous = self.desktop.windows.iter().find(|w| w["resolvedWindowId"] == window);
                let first = previous.is_none();
                content.push(json!({"type":"text","text":frame::summary(&mut frame,first,scale,None)?}));
                if let Some(previous) = previous { frame::carry_shown(&mut frame, previous); }
                self.desktop.windows.retain(|w| w["resolvedWindowId"] != window);
                self.desktop.windows.push(frame);
            }
            let mut result = json!({});
            result["content"] = Value::Array(content);
            return Ok(result);
        }
        if name == "app_ax_find" {
            let frame = self.desktop.windows.iter_mut().find(|w| w["bundleId"] == target[0] && w["resolvedWindowId"] == target[1])
                .context("Call app_screenshot first — app_ax_find searches the elements captured by the last screenshot of this window.")?;
            return frame::summary(frame,false,1.,Some(args)).map(Value::String);
        }
        if name == "app_click" && args["button"] == "right" {
            bail!("Opening a context (right-click) menu would bring the app to the front, so it was NOT done. Use app_menu to run the equivalent menu bar command, or click the target directly. {}",
                takeover_advice(preferred_mode(&config::read_global_root()) == Some("Full control"), self.desktop.takeover.is_some()));
        }
        if name == "app_type" {
            tools::check_app_type(args)?;
        }
        let frame = if full {
            self.desktop.display.as_ref().context("Take a screenshot first.")?
        } else {
            self.desktop.windows.iter().find(|w| w["bundleId"] == target[0] && w["resolvedWindowId"] == target[1]).context(NO_FRAME)?
        };
        if name == "app_drag" {
            return self.app_drag(native, args, target);
        }
        let raw_click = name == "app_click" && matches!(args["count"].as_f64(), Some(n) if n == 2. || n == 3.);
        let (mut event, message) = input(name, args, frame, self.flags[2].is_some())?;
        if name == "app_scroll" && event["dx"].as_f64().is_some_and(|dx| dx != 0.) {
            bail!("app_scroll only supports vertical (dy). Horizontal scroll is not implemented for the background AX path. Scroll vertically and rely on the app's auto-scroll. {}",
                takeover_advice(preferred_mode(&config::read_global_root()) == Some("Full control"), self.desktop.takeover.is_some()));
        }
        let requires_full = !matches!(name, "left_click" | "double_click" | "triple_click" | "app_click" | "mouse_move" | "scroll" | "app_scroll") || event["flags"].as_u64().unwrap_or(0) != 0;
        let allowed: Vec<_> = self.apps.iter().filter(|g| (full || target[0] == g.app.bundle_id) && (g.tier == "full" || !requires_full && g.tier == "click"))
            .map(|g| &g.app.bundle_id).collect();
        ensure!(!allowed.is_empty(), "{UNAVAILABLE}");
        event["allowed"] = json!(allowed);
        if raw_click {
            event["kind"] = json!("check");
            let checked = native.invoke("appScoped.probe", event.clone())?;
            ensure!(checked["dispatch"]["outcome"] == "ok", "{UNAVAILABLE}");
            let role = checked["dispatch"]["role"].as_str().unwrap_or("AXUnknown").to_owned();
            tools::raw(native, frame, json!({"kind":"click","winLocalPt":tools::local(&event["point"], frame)?,"button":"left","count":event["count"]}))?;
            self.desktop.note_action(&target, args);
            return Ok(Value::String(format!("ok (click on {role})")));
        }
        let response = native.invoke(if full { "input" } else { "appScoped.probe" }, event)?;
        if full { return Ok(Value::String(message)); }
        let dispatch = &response["dispatch"];
        let role = dispatch["role"].as_str().context(UNAVAILABLE)?;
        ensure!(dispatch["outcome"] == "ok", "{UNAVAILABLE}");
        let text = match dispatch["axOp"].as_str() {
            Some(op) => frame::action_text(dispatch, op, name == "app_click" && !args["element_index"].is_number() && args["target"] != "focused"),
            None => format!("ok ({} on {role})", name.trim_start_matches("app_")),
        };
        self.desktop.note_action(&target, args);
        Ok(Value::String(text))
    }
}

impl Control {
    /// Records where an app_* action landed, for `cursor_position`.
    fn note_action(&mut self, target: &Value, args: &Value) {
        let Some(at) = args.get("coordinate").filter(|c| c.as_array().is_some_and(|a| a.len() == 2)) else { return };
        self.action_seq += 1;
        let seq = self.action_seq;
        if let Some(w) = self.windows.iter_mut().find(|w| w["bundleId"] == target[0] && w["resolvedWindowId"] == target[1]) {
            w["lastPoint"] = json!([at[0].as_f64().map(|v| v.round() as i64), at[1].as_f64().map(|v| v.round() as i64)]);
            w["lastSeq"] = json!(seq);
        }
    }
}
