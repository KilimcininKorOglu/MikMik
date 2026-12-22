use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use regex::Regex;
use serde_json::Value;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug, Default)]
struct Keystroke {
    key: String,
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    sup: bool,
}

type Chord = Vec<Keystroke>;

#[derive(Clone, Debug)]
struct Binding {
    chord: Chord,
    action: Option<String>,
    context: String,
}

fn keystroke(text: &str) -> Keystroke {
    let mut stroke = Keystroke::default();
    for part in text.split('+') {
        let part = part.to_lowercase();
        match part.as_str() {
            "ctrl" | "control" => stroke.ctrl = true,
            "alt" | "opt" | "option" => stroke.alt = true,
            "shift" => stroke.shift = true,
            "meta" => stroke.meta = true,
            "cmd" | "command" | "super" | "win" => stroke.sup = true,
            "esc" => stroke.key = "escape".into(),
            "return" => stroke.key = "enter".into(),
            "del" => stroke.key = "delete".into(),
            "space" => stroke.key = " ".into(),
            "\u{2191}" => stroke.key = "up".into(),
            "\u{2193}" => stroke.key = "down".into(),
            "\u{2190}" => stroke.key = "left".into(),
            "\u{2192}" => stroke.key = "right".into(),
            _ => stroke.key = part,
        }
    }
    stroke
}

fn chord(text: &str) -> Chord {
    if text == " " {
        return vec![keystroke("space")];
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec![keystroke("")];
    }
    trimmed.split_whitespace().map(keystroke).collect()
}

fn same_keystroke(a: &Keystroke, b: &Keystroke) -> bool {
    a.key == b.key && a.ctrl == b.ctrl && a.shift == b.shift && (a.alt || a.meta) == (b.alt || b.meta) && a.sup == b.sup
}

fn same_chord(a: &Chord, b: &Chord) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_keystroke(a, b))
}

fn key_name(key: &str) -> &str {
    match key {
        "escape" => "Esc",
        " " => "space",
        "tab" => "tab",
        "enter" => "Enter",
        "backspace" => "Backspace",
        "delete" => "Delete",
        "up" => "\u{2191}",
        "down" => "\u{2193}",
        "left" => "\u{2190}",
        "right" => "\u{2192}",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "home" => "Home",
        "end" => "End",
        other => other,
    }
}

fn chord_text(chord: &Chord) -> String {
    let stroke = |stroke: &Keystroke| {
        let mut parts = Vec::new();
        for (on, name) in [(stroke.ctrl, "ctrl"), (stroke.alt, "alt"), (stroke.shift, "shift"), (stroke.meta, "meta"), (stroke.sup, "cmd")] {
            if on {
                parts.push(name);
            }
        }
        parts.push(key_name(&stroke.key));
        parts.join("+")
    };
    chord.iter().map(stroke).collect::<Vec<_>>().join(" ")
}

fn macos_keys() -> bool {
    let env = |name: &str| crate::runtime_env::var(name).ok();
    cfg!(target_os = "macos")
        || env("LC_TERMINAL").as_deref() == Some("iTerm2")
        || matches!(env("TERM_PROGRAM").as_deref(), Some("Apple_Terminal" | "iTerm.app"))
}

fn modifiers(stroke: &Keystroke) -> Vec<&'static str> {
    let mut mods = Vec::new();
    if stroke.ctrl {
        mods.push("ctrl");
    }
    if stroke.shift {
        mods.push("shift");
    }
    if stroke.alt || stroke.meta {
        mods.push("alt");
    }
    if stroke.sup {
        mods.push("super");
    }
    mods
}

fn modifier_name(modifier: &str, mac: bool) -> &'static str {
    match modifier {
        "ctrl" => "ctrl",
        "shift" => "shift",
        "alt" if mac => "opt",
        "alt" => "alt",
        _ if mac => "cmd",
        _ => "super",
    }
}

fn stroke_display(stroke: &Keystroke, mac: bool, lower: bool) -> String {
    let key = match (stroke.key.as_str(), lower) {
        ("enter", false) => "Enter",
        ("enter", true) => "enter",
        ("escape", false) => "Esc",
        ("escape", true) => "esc",
        ("tab", false) => "Tab",
        (" ", false) => "Space",
        (" ", true) => "space",
        ("backspace", false) => "Backspace",
        ("delete", false) => "Delete",
        ("up", _) => "\u{2191}",
        ("down", _) => "\u{2193}",
        ("left", _) => "\u{2190}",
        ("right", _) => "\u{2192}",
        ("pageup", false) => "PageUp",
        ("pageup", true) => "pgup",
        ("pagedown", false) => "PageDown",
        ("pagedown", true) => "pgdn",
        ("home", false) => "Home",
        ("end", false) => "End",
        (other, _) => other,
    };
    let mut parts: Vec<&str> = modifiers(stroke).into_iter().map(|m| modifier_name(m, mac)).collect();
    parts.push(key);
    parts.join("+")
}

fn chords_display(chords: &[Chord], mac: bool, lower: bool) -> String {
    let one = |chord: &Chord| chord.iter().map(|stroke| stroke_display(stroke, mac, lower)).collect::<Vec<_>>().join(" ");
    match chords {
        [] => String::new(),
        [only] => one(only),
        _ if chords.iter().any(|chord| chord.len() != 1) => chords.iter().map(one).collect::<Vec<_>>().join("/"),
        _ => {
            let strokes: Vec<&Keystroke> = chords.iter().map(|chord| &chord[0]).collect();
            let shared = modifiers(strokes[0]);
            if !shared.is_empty() && strokes[1..].iter().all(|stroke| modifiers(stroke) == shared) {
                let prefix: String = shared.iter().map(|m| format!("{}+", modifier_name(m, mac))).collect();
                let bare = strokes
                    .iter()
                    .map(|stroke| stroke_display(&Keystroke { key: stroke.key.clone(), ..Keystroke::default() }, mac, lower))
                    .collect::<Vec<_>>();
                return prefix + &bare.join("/");
            }
            strokes.iter().map(|stroke| stroke_display(stroke, mac, lower)).collect::<Vec<_>>().join("/")
        }
    }
}

fn format_hint(keys: &[&str], description: &str) -> String {
    format_hint_case(keys, description, true)
}

fn format_hint_case(keys: &[&str], description: &str, lower: bool) -> String {
    let chords: Vec<Chord> = keys.iter().filter(|key| !key.is_empty()).map(|key| chord(key)).collect();
    let shown = chords_display(&chords, macos_keys(), lower);
    if shown.is_empty() {
        return shown;
    }
    format!("{shown} to {description}")
}

pub fn key_hint(key: &str, description: &str) -> String {
    format_hint(&[key], description)
}

pub fn keys_hint(keys: &[&str], description: &str) -> String {
    format_hint(keys, description)
}

pub fn shortcut(action: &str, context: &str, fallback: &str) -> String {
    with_bindings(|bindings| match bound_chord(action, context, bindings) {
        None => fallback.to_string(),
        Some(None) => String::new(),
        Some(Some(chord)) => chord_text(chord),
    })
}

pub fn send_now_chord() -> Option<String> {
    with_bindings(send_now_chord_from)
}

fn send_now_chord_from(bindings: &[Binding]) -> Option<String> {
    let named: Vec<&Binding> = bindings
        .iter()
        .enumerate()
        .filter(|(index, binding)| {
            binding.context == "Chat"
                && binding.action.as_deref() == Some("chat:sendNow")
                && !overridden(bindings, *index)
        })
        .map(|(_, binding)| binding)
        .collect();
    let plain = |binding: &Binding| {
        !binding
            .chord
            .iter()
            .any(|stroke| stroke.sup || (stroke.key == "enter" && (stroke.ctrl || stroke.shift)))
    };
    let chosen = named.iter().rev().find(|binding| plain(binding)).or_else(|| named.last())?;
    Some(chord_text(&chosen.chord))
}

pub fn send_now_hint(fullscreen: bool) -> Option<String> {
    with_bindings(|bindings| send_now_hint_from(bindings, fullscreen))
}

fn send_now_hint_from(bindings: &[Binding], fullscreen: bool) -> Option<String> {
    if matches!(bound_chord("chat:sendNow", "Chat", bindings), Some(None)) {
        return None;
    }
    match send_now_chord_from(bindings) {
        Some(chord) if !chord.is_empty() => Some(format!("{chord} to send now")),
        _ => fullscreen.then(|| "click to send now".to_string()),
    }
}

const AGENTS_ACTIONS: [&str; 8] = [
    "agents:switchView", "agents:togglePin", "agents:find", "agents:nextGroup", "agents:previousGroup", "agents:rename",
    "agents:setGroup", "chat:externalEditor",
];

fn key_action<'a>(stroke: &Keystroke, contexts: &[&str], bindings: &'a [Binding]) -> Option<Option<&'a str>> {
    let mut found = None;
    for binding in bindings {
        if binding.chord.len() == 1 && contexts.contains(&binding.context.as_str()) && same_keystroke(&binding.chord[0], stroke) {
            found = Some(binding.action.as_deref());
        }
    }
    found
}

fn platform_chord(chord: &Chord) -> String {
    let mac = macos_keys();
    let stroke = |stroke: &Keystroke| {
        let mut parts = Vec::new();
        if stroke.ctrl {
            parts.push("ctrl");
        }
        if stroke.alt || stroke.meta {
            parts.push(if mac { "opt" } else { "alt" });
        }
        if stroke.shift {
            parts.push("shift");
        }
        if stroke.sup {
            parts.push(if mac { "cmd" } else { "super" });
        }
        parts.push(key_name(&stroke.key));
        parts.join("+")
    };
    chord.iter().map(stroke).collect::<Vec<_>>().join(" ")
}

fn agents_resolve(stroke: &Keystroke, bindings: &[Binding]) -> Option<&'static str> {
    let action = match key_action(stroke, &["Agents"], bindings) {
        Some(found) => found,
        None => key_action(stroke, &["Chat", "Global"], bindings).flatten(),
    }?;
    AGENTS_ACTIONS.iter().copied().find(|known| *known == action)
}

pub fn agents_action(event: &KeyEvent) -> Option<&'static str> {
    let stroke = pressed(event)?;
    with_bindings(|bindings| agents_resolve(&stroke, bindings))
}

pub fn agents_shortcut(action: &str) -> String {
    with_bindings(|bindings| {
        bindings
            .iter()
            .rev()
            .find(|binding| {
                binding.action.as_deref() == Some(action)
                    && binding.chord.len() == 1
                    && agents_resolve(&binding.chord[0], bindings) == Some(action)
            })
            .map(|binding| platform_chord(&binding.chord))
            .unwrap_or_default()
    })
}

pub fn hint(action: &str, context: &str, fallback: &str, description: &str) -> String {
    format_hint(&[&shortcut(action, context, fallback)], description)
}

pub fn label(action: &str, context: &str, fallback: &str) -> String {
    let chords: Vec<Chord> = vec![chord(&shortcut(action, context, fallback))];
    chords_display(&chords, macos_keys(), true)
}

pub fn effort_step_hint() -> String {
    with_bindings(|bindings| {
        let text = |action: &str| bound_chord(action, "Chat", bindings).flatten().map(chord_text).unwrap_or_default();
        let (up, mut down) = (text("chat:increaseEffort"), text("chat:decreaseEffort"));
        let tail = |text: &str| {
            let mut chars = text.chars().rev();
            matches!((chars.next(), chars.next()), (Some(last), Some(' ')) if !last.is_whitespace())
        };
        let split = |text: &str| {
            let last = text.chars().next_back().map_or(0, char::len_utf8);
            (text.len() - last, text.len())
        };
        if tail(&up) && tail(&down) {
            let (up_cut, _) = split(&up);
            let (down_cut, _) = split(&down);
            if up[..up_cut] == down[..down_cut] {
                down = down[down_cut..].to_string();
            }
        }
        format_hint_case(&[&up, &down], "change effort", true)
    })
}

pub fn shift_case_hint(keys: &[&str], description: &str) -> String {
    let chords: Vec<Chord> = keys
        .iter()
        .filter(|key| !key.is_empty())
        .map(|key| {
            chord(key)
                .into_iter()
                .map(|stroke| {
                    let lone_letter = stroke.shift && !stroke.ctrl && !stroke.alt && !stroke.meta && !stroke.sup
                        && stroke.key.len() == 1 && stroke.key.as_bytes()[0].is_ascii_lowercase();
                    if lone_letter { Keystroke { key: stroke.key.to_ascii_uppercase(), ..Keystroke::default() } } else { stroke }
                })
                .collect()
        })
        .collect();
    let shown = chords_display(&chords, macos_keys(), true);
    if shown.is_empty() {
        return shown;
    }
    format!("{shown} to {description}")
}

pub fn byline<S: AsRef<str>>(hints: &[S]) -> String {
    hints.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(" \u{b7} ")
}

pub fn confirm_guide() -> String {
    byline(&[key_hint("enter", "confirm"), hint("confirm:no", "Confirmation", "Esc", "cancel")])
}

pub struct ScopeEntry<'a> {
    pub scope: &'a str,
    pub action: &'a str,
    pub hint: Option<&'a str>,
    pub depth: usize,
    pub boundary: bool,
}

pub fn frame_entries(depth: usize) -> [ScopeEntry<'static>; 3] {
    let entry = |action, hint| ScopeEntry { scope: "Confirmation", action, hint, depth, boundary: true };
    [entry("confirm:no", Some("cancel")), entry("app:interrupt", None), entry("app:exit", None)]
}

pub fn dialog_guide(entries: &[ScopeEntry]) -> String {
    auto_hints(entries).unwrap_or_else(confirm_guide)
}

pub fn auto_hints(entries: &[ScopeEntry]) -> Option<String> {
    if !entries.iter().any(|entry| !entry.boundary) {
        return None;
    }
    struct Found<'a> {
        action: &'a str,
        description: &'a str,
        chord: String,
        depth: usize,
    }
    let found: Vec<Found> = with_bindings(|bindings| {
        let defaults = defaults();
        entries
            .iter()
            .filter_map(|entry| {
                let chord = best_chord(entry.action, entry.scope, bindings, &defaults)?;
                let description = entry.hint.or_else(|| describe(entry.action))?;
                Some(Found { action: entry.action, description, chord: chord_text(chord), depth: entry.depth })
            })
            .collect()
    });
    let mut seen = Vec::new();
    let mut texts: Vec<(usize, String)> = Vec::new();
    for entry in &found {
        if seen.contains(&entry.description) {
            continue;
        }
        seen.push(entry.description);
        let pair = PAIRED.iter().find(|pair| pair.contains(&entry.action)).map(|pair| {
            pair.iter()
                .filter_map(|action| found.iter().find(|other| other.action == *action && other.description == entry.description))
                .collect::<Vec<_>>()
        });
        let keys: Vec<&str> = match &pair {
            Some(pair) if pair.len() == 2 => pair.iter().map(|other| other.chord.as_str()).collect(),
            _ => vec![entry.chord.as_str()],
        };
        texts.push((entry.depth, format_hint(&keys, entry.description)));
    }
    texts.sort_by_key(|(depth, _)| *depth);
    let shown: Vec<&str> = texts.iter().take(AUTO_HINT_MAX).map(|(_, text)| text.as_str()).collect();
    if shown.is_empty() {
        return None;
    }
    let more = texts.len() - shown.len();
    let mut text = byline(&shown);
    if more > 0 {
        text.push_str(&format!(" \u{b7} +{more} more"));
    }
    Some(text)
}

const AUTO_HINT_MAX: usize = 4;

const PAIRED: [[&str; 2]; 3] =
    [["select:previous", "select:next"], ["confirm:previous", "confirm:next"], ["tabs:next", "tabs:previous"]];

fn describe(action: &str) -> Option<&str> {
    if let Some(command) = action.strip_prefix("command:") {
        return Some(command);
    }
    DESCRIPTIONS.iter().find(|(name, _)| *name == action).map(|(_, description)| *description)
}

fn overridden(bindings: &[Binding], index: usize) -> bool {
    let binding = &bindings[index];
    bindings[index + 1..].iter().any(|later| later.context == binding.context && same_chord(&later.chord, &binding.chord))
}

fn bound_chord<'a>(action: &str, context: &str, bindings: &'a [Binding]) -> Option<Option<&'a Chord>> {
    let mut found = false;
    let mut last = None;
    for (index, binding) in bindings.iter().enumerate() {
        if binding.context != context || binding.action.as_deref() != Some(action) {
            continue;
        }
        found = true;
        if !overridden(bindings, index) {
            last = Some(&binding.chord);
        }
    }
    if last.is_some() {
        return Some(last);
    }
    found.then_some(None)
}

const PLAIN_KEYS: [&str; 14] =
    ["up", "down", "left", "right", "enter", "escape", "tab", " ", "pageup", "pagedown", "home", "end", "backspace", "delete"];

fn best_chord<'a>(action: &str, context: &str, bindings: &'a [Binding], defaults: &[Binding]) -> Option<&'a Chord> {
    let mut best = None;
    let mut best_score = -1;
    for (index, binding) in bindings.iter().enumerate() {
        if binding.context != context || binding.action.as_deref() != Some(action) || overridden(bindings, index) {
            continue;
        }
        let candidate = &binding.chord;
        let default = defaults.iter().any(|d| {
            d.context == context && d.action.as_deref() == Some(action) && same_chord(&d.chord, candidate)
        });
        let bare = match candidate.as_slice() {
            [only] if !only.ctrl && !only.alt && !only.meta && !only.sup => Some(only),
            _ => None,
        };
        let shape = match bare {
            Some(stroke) if PLAIN_KEYS.contains(&stroke.key.as_str()) => 2,
            Some(stroke) if stroke.key.encode_utf16().count() == 1 => 1,
            _ => 0,
        };
        let score = if default { 0 } else { 3 } + shape;
        if score > best_score {
            best = Some(candidate);
            best_score = score;
        }
    }
    best
}

pub fn hint_chord(action: &str, context: &str) -> Option<String> {
    with_bindings(|bindings| hint_chord_from(action, context, bindings, &defaults()))
}

fn hint_chord_from(action: &str, context: &str, bindings: &[Binding], defaults: &[Binding]) -> Option<String> {
    let mut best = None;
    let mut best_score = -1;
    for (index, binding) in bindings.iter().enumerate() {
        if binding.context != context || binding.action.as_deref() != Some(action) || overridden(bindings, index) {
            continue;
        }
        let candidate = &binding.chord;
        let default = defaults.iter().any(|d| d.context == context && d.action.as_deref() == Some(action) && same_chord(&d.chord, candidate));
        let shape = match candidate.as_slice() {
            [only] if !only.ctrl && !only.alt && !only.meta && !only.sup => {
                if matches!(only.key.as_str(), "up" | "down" | "left" | "right") {
                    3
                } else if PLAIN_KEYS.contains(&only.key.as_str()) {
                    2
                } else if only.key.encode_utf16().count() == 1 {
                    1
                } else {
                    0
                }
            }
            _ => 0,
        };
        let score = if default { 0 } else { 4 } + shape;
        if score > best_score {
            best = Some(candidate);
            best_score = score;
        }
    }
    best.map(chord_text)
}

pub fn report_unwanted_chord() -> Option<String> {
    const ACTION: &str = "permissionPrompt:reportUnwanted";
    with_bindings(|bindings| {
        let letter = |stroke: &Keystroke| {
            let text = chord_text(&vec![stroke.clone()]);
            stroke.key.len() == 1
                && stroke.key.bytes().all(|byte| byte.is_ascii_lowercase())
                && !RESERVED.iter().any(|(key, ..)| *key == text)
        };
        let valid = bindings.iter().filter(|binding| binding.action.as_deref() == Some(ACTION)).all(|binding| {
            binding.chord.iter().all(letter) && binding.chord.first().is_none_or(|first| first.ctrl || first.alt || first.meta)
        });
        if !valid {
            return None;
        }
        let chord = bound_chord(ACTION, "PermissionPrompt", bindings).flatten()?;
        Some(chords_display(std::slice::from_ref(chord), macos_keys(), true))
    })
}

pub fn chord_hint(keys: &[&str], verb: &str, terse: bool) -> String {
    let chords: Vec<Chord> = keys.iter().filter(|key| !key.is_empty()).map(|key| chord(key)).collect();
    let shown = chords_display(&chords, macos_keys(), true);
    if shown.is_empty() {
        return shown;
    }
    format!("{shown}{}{verb}", if terse { " " } else { " to " })
}

fn default_entries() -> Vec<(&'static str, &'static str, &'static str)> {
    let platform = platform();
    let paste = if matches!(platform, "windows" | "wsl") { "alt+v" } else { "ctrl+v" };
    let mut out = Vec::new();
    for (context, table) in DEFAULTS {
        for (key, action) in *table {
            let key = match *key {
                "@PASTE" => paste,
                "@WSLPASTE" if platform == "wsl" => "ctrl+v",
                "@WSLPASTE" => continue,
                key => key,
            };
            out.push((*context, key, *action));
        }
    }
    out
}

fn defaults() -> Vec<Binding> {
    default_entries()
        .into_iter()
        .map(|(context, key, action)| Binding { chord: chord(key), action: Some(action.to_string()), context: context.to_string() })
        .collect()
}

fn platform() -> &'static str {
    crate::platform::platform().as_str()
}

pub fn released() -> bool {
    match crate::config::growthbook_feature("tengu_keybinding_customization_release") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(on)) => on,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn customization_enabled() -> bool {
    released() && !crate::config::safe_mode()
}

pub fn user_file() -> std::path::PathBuf {
    crate::config::config_dir().join("keybindings.json")
}

fn alias(action: &str) -> &str {
    match action {
        "messageSelector:up" => "select:previous",
        "messageSelector:down" => "select:next",
        "messageSelector:top" => "select:first",
        "messageSelector:bottom" => "select:last",
        "messageSelector:select" | "diff:viewDetails" => "select:accept",
        other => other,
    }
}

fn known_action(action: &str) -> bool {
    ACTIONS.contains(&action) || action.starts_with("command:")
}

fn array_index(key: &str) -> Option<u32> {
    let index: u32 = key.parse().ok()?;
    (index != u32::MAX && index.to_string() == key).then_some(index)
}

fn valid_blocks(blocks: &Value) -> Option<&Vec<Value>> {
    let blocks = blocks.as_array()?;
    let valid = blocks.iter().all(|block| {
        block.get("context").is_some_and(Value::is_string)
            && block
                .get("bindings")
                .and_then(Value::as_object)
                .is_some_and(|map| map.values().all(|action| action.is_string() || action.is_null()))
    });
    valid.then_some(blocks)
}

fn user_bindings(blocks: &[Value]) -> Vec<Binding> {
    let mut out = Vec::new();
    for block in blocks {
        let context = block["context"].as_str().unwrap_or_default();
        let Some(map) = block["bindings"].as_object() else { continue };
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort_by_key(|key| array_index(key).map_or((1, 0), |index| (0, index)));
        for key in keys {
            let action = map[key].as_str().map(alias);
            if action.is_some_and(|action| !known_action(action)) {
                continue;
            }
            out.push(Binding { chord: chord(key), action: action.map(str::to_string), context: context.to_string() });
        }
    }
    out
}

fn load(enabled: bool) -> (Vec<Binding>, Vec<Warning>) {
    let mut bindings = defaults();
    if !enabled {
        return (bindings, Vec::new());
    }
    let path = user_file();
    let failed = |bindings: Vec<Binding>, error: String| {
        debug(&format!("[keybindings] Error loading {}: {error}", path.display()));
        (bindings, vec![Warning::parse(format!("Couldn't read keybindings.json: {error}"), None)])
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (bindings, Vec::new()),
        Err(error) => return failed(bindings, error.to_string()),
    };
    let parsed = match serde_json::from_str::<Value>(&text) {
        Ok(parsed) => parsed,
        Err(error) => return failed(bindings, error.to_string()),
    };
    let Some(blocks) = parsed.as_object().and_then(|object| object.get("bindings")) else {
        const MESSAGE: &str = "keybindings.json must have a \"bindings\" array";
        debug(&format!("[keybindings] Invalid keybindings.json: {MESSAGE}"));
        return (bindings, vec![Warning::parse(MESSAGE, Some("Use format: { \"bindings\": [ ... ] }"))]);
    };
    let Some(blocks) = valid_blocks(blocks) else {
        let (message, suggestion) = if blocks.is_array() {
            (
                "keybindings.json contains invalid block structure",
                "Each block must have \"context\" (string) and \"bindings\" (object mapping keys to a string action or null)",
            )
        } else {
            ("\"bindings\" must be an array", "Set \"bindings\" to an array of keybinding blocks")
        };
        debug(&format!("[keybindings] Invalid keybindings.json: {message}"));
        return (bindings, vec![Warning::parse(message, Some(suggestion))]);
    };
    let user = user_bindings(blocks);
    debug(&format!("[keybindings] Loaded {} user bindings from {}", user.len(), path.display()));
    bindings.extend(user);
    let mut warnings = duplicate_keys(&text);
    warnings.extend(validate(blocks));
    if !warnings.is_empty() {
        debug(&format!("[keybindings] Found {} validation issue(s)", warnings.len()));
        for warning in &warnings {
            let suggestion = warning.suggestion.as_deref().map(|text| format!(" \u{2014} {text}")).unwrap_or_default();
            crate::skills::debug_log_at("WARN", &format!("[keybindings] [{}] {}{suggestion}", warning.severity, warning.message));
        }
    }
    (bindings, warnings)
}

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

const RECHECK: Duration = Duration::from_millis(200);

struct Loaded {
    checked: Instant,
    enabled: bool,
    stamp: Option<(SystemTime, u64)>,
    bindings: Vec<Binding>,
    warnings: Vec<Warning>,
}

static LOADED: Mutex<Option<Loaded>> = Mutex::new(None);

fn file_stamp() -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(user_file()).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn with_bindings<R>(read: impl FnOnce(&[Binding]) -> R) -> R {
    read(&current_bindings().as_ref().expect("bindings loaded above").bindings)
}

fn current_bindings() -> std::sync::MutexGuard<'static, Option<Loaded>> {
    let mut slot = LOADED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let stale = slot.as_ref().is_none_or(|loaded| loaded.checked.elapsed() >= RECHECK);
    if stale {
        let enabled = customization_enabled();
        let stamp = if enabled { file_stamp() } else { None };
        let previous = slot.as_ref().map(|loaded| (loaded.enabled, loaded.stamp));
        match slot.as_mut() {
            Some(loaded) if loaded.enabled == enabled && loaded.stamp == stamp => loaded.checked = Instant::now(),
            _ => {
                let path = user_file();
                let watched = previous.is_some_and(|(was_enabled, _)| was_enabled && enabled);
                if watched && stamp.is_none() {
                    debug(&format!("[keybindings] Detected deletion of {}", path.display()));
                } else if watched {
                    debug(&format!("[keybindings] Detected change to {}", path.display()));
                }
                let (bindings, warnings) = load(enabled);
                let verb = if previous.is_none() { "KeybindingSetup initialized with" } else { "Reloaded:" };
                debug(&format!("[keybindings] {verb} {} bindings, {} warnings", bindings.len(), warnings.len()));
                *slot = Some(Loaded { checked: Instant::now(), enabled, stamp, bindings, warnings });
            }
        }
    }
    slot
}

pub(crate) fn status_warnings() -> Vec<String> {
    let slot = current_bindings();
    slot.as_ref().map_or_else(Vec::new, |loaded| {
        loaded.warnings.iter().map(|warning| {
            [Some(warning.message.as_str()), warning.suggestion.as_deref()]
                .into_iter()
                .flatten()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" \u{b7} ")
        }).collect()
    })
}

const DEFAULTS: &[(&str, &[(&str, &str)])] = &[
    ("Global", &[
        ("ctrl+c", "app:interrupt"), ("ctrl+d", "app:exit"), ("ctrl+t", "app:toggleTodos"),
        ("ctrl+o", "app:toggleTranscript"), ("ctrl+shift+b", "app:toggleBrief"),
        ("ctrl+r", "history:search"), ("ctrl+up", "app:diffFileListUp"),
        ("ctrl+down", "app:diffFileListDown"), ("meta+up", "app:diffFileListUp"),
        ("meta+down", "app:diffFileListDown"), ("ctrl+]", "app:openArtifact"),
    ]),
    ("DiffPanel", &[
        ("ctrl+x b", "app:cycleDiffBase"),
    ]),
    ("FeedbackSurvey", &[
        ("ctrl+x 1", "feedbackSurvey:bad"), ("ctrl+x 2", "feedbackSurvey:fine"),
        ("ctrl+x 3", "feedbackSurvey:good"),
    ]),
    ("Chat", &[
        ("escape", "chat:cancel"), ("ctrl+l", "chat:clearInput"), ("cmd+k", "chat:clearScreen"),
        ("ctrl+x ctrl+k", "chat:killAgents"), ("shift+tab", "chat:cycleMode"),
        ("meta+p", "chat:modelPicker"), ("ctrl+x ctrl+=", "chat:increaseEffort"),
        ("ctrl+x ctrl+-", "chat:decreaseEffort"), ("ctrl+x ctrl+_", "chat:decreaseEffort"),
        ("ctrl+x =", "chat:increaseEffort"), ("ctrl+x -", "chat:decreaseEffort"),
        ("shift+up", "chat:increaseEffort"), ("shift+down", "chat:decreaseEffort"),
        ("meta+o", "chat:fastMode"), ("ctrl+y", "chat:defaultToNewerModel"),
        ("meta+t", "chat:thinkingToggle"), ("meta+w", "chat:workflowKeywordToggle"),
        ("enter", "chat:submit"), ("ctrl+x enter", "chat:queueSubmit"), ("ctrl+x ctrl+s", "chat:sendNow"),
        ("ctrl+enter", "chat:sendNow"), ("ctrl+j", "chat:newline"), ("up", "history:previous"),
        ("down", "history:next"), ("ctrl+_", "chat:undo"), ("ctrl+-", "chat:undo"),
        ("ctrl+shift+-", "chat:undo"), ("ctrl+shift+_", "chat:undo"),
        ("ctrl+x ctrl+e", "chat:externalEditor"), ("ctrl+x ctrl+a", "abovePrompt:toggle"),
        ("ctrl+x tab", "abovePrompt:focus"), ("ctrl+g", "chat:externalEditor"), ("ctrl+s", "chat:stash"),
        ("@PASTE", "chat:imagePaste"), ("@WSLPASTE", "chat:imagePaste"), ("space", "voice:pushToTalk"),
    ]),
    ("Autocomplete", &[
        ("tab", "autocomplete:accept"), ("escape", "autocomplete:dismiss"), ("up", "autocomplete:previous"),
        ("down", "autocomplete:next"),
    ]),
    ("Settings", &[
        ("escape", "confirm:no"), ("up", "select:previous"), ("down", "select:next"),
        ("k", "select:previous"), ("j", "select:next"), ("ctrl+p", "select:previous"),
        ("ctrl+n", "select:next"), ("home", "select:first"), ("end", "select:last"),
        ("pageup", "select:pageUp"), ("pagedown", "select:pageDown"), ("space", "select:accept"),
        ("enter", "select:accept"), ("/", "settings:search"), ("r", "settings:retry"),
        ("d", "settings:periodDay"), ("w", "settings:periodWeek"), ("f", "settings:fixUsage"),
        ("t", "settings:sortByTokens"), ("ctrl+u", "scroll:halfPageUp"), ("ctrl+d", "scroll:halfPageDown"),
    ]),
    ("Confirmation", &[
        ("enter", "confirm:yes"), ("escape", "confirm:no"), ("up", "confirm:previous"),
        ("down", "confirm:next"), ("tab", "confirm:nextField"), ("space", "confirm:toggle"),
        ("shift+tab", "confirm:cycleMode"),
    ]),
    ("HeldMessage", &[
        ("ctrl+x a", "heldMessage:alwaysDeliver"),
    ]),
    ("PermissionPrompt", &[
        ("ctrl+x ctrl+r", "permissionPrompt:reportUnwanted"), ("ctrl+x r", "permissionPrompt:reportUnwanted"),
    ]),
    ("Tabs", &[
        ("tab", "tabs:next"), ("shift+tab", "tabs:previous"), ("right", "tabs:next"),
        ("left", "tabs:previous"),
    ]),
    ("Transcript", &[
        ("ctrl+e", "transcript:toggleShowAll"), ("ctrl+c", "transcript:exit"), ("escape", "transcript:exit"),
        ("q", "transcript:exit"), ("ctrl+u", "scroll:halfPageUp"), ("ctrl+d", "scroll:halfPageDown"),
        ("ctrl+b", "scroll:fullPageUp"), ("ctrl+f", "scroll:fullPageDown"), ("ctrl+n", "scroll:lineDown"),
        ("ctrl+p", "scroll:lineUp"), ("g", "scroll:top"), ("shift+g", "scroll:bottom"),
        ("j", "scroll:lineDown"), ("k", "scroll:lineUp"), ("space", "scroll:fullPageDown"),
        ("b", "scroll:fullPageUp"), ("up", "scroll:lineUp"), ("down", "scroll:lineDown"),
        ("home", "scroll:top"), ("end", "scroll:bottom"),
    ]),
    ("HistorySearch", &[
        ("ctrl+r", "historySearch:next"), ("escape", "historySearch:accept"),
        ("tab", "historySearch:accept"), ("ctrl+c", "historySearch:cancel"),
        ("enter", "historySearch:execute"), ("ctrl+s", "historySearch:cycleScope"),
    ]),
    ("Task", &[
        ("ctrl+x ctrl+b", "task:background"), ("ctrl+b", "task:background"),
    ]),
    ("ThemePicker", &[
        ("ctrl+t", "theme:toggleSyntaxHighlighting"), ("ctrl+e", "theme:editCustom"),
    ]),
    ("Scroll", &[
        ("pageup", "scroll:pageUp"), ("pagedown", "scroll:pageDown"), ("wheelup", "scroll:lineUp"),
        ("wheeldown", "scroll:lineDown"), ("ctrl+home", "scroll:top"), ("ctrl+end", "scroll:bottom"),
        ("ctrl+shift+c", "selection:copy"), ("cmd+c", "selection:copy"),
        ("shift+left", "selection:extendLeft"), ("shift+right", "selection:extendRight"),
        ("shift+up", "selection:extendUp"), ("shift+down", "selection:extendDown"),
        ("shift+home", "selection:extendLineStart"), ("shift+end", "selection:extendLineEnd"),
    ]),
    ("Help", &[
        ("escape", "help:dismiss"),
    ]),
    ("Attachments", &[
        ("right", "attachments:next"), ("left", "attachments:previous"), ("backspace", "attachments:remove"),
        ("delete", "attachments:remove"), ("down", "attachments:exit"), ("escape", "attachments:exit"),
    ]),
    ("Footer", &[
        ("up", "footer:up"), ("ctrl+p", "footer:up"), ("down", "footer:down"), ("ctrl+n", "footer:down"),
        ("right", "footer:next"), ("left", "footer:previous"), ("enter", "footer:openSelected"),
        ("escape", "footer:clearSelection"), ("x", "footer:close"),
    ]),
    ("AbovePrompt", &[
        ("tab", "abovePrompt:next"), ("right", "abovePrompt:next"), ("shift+tab", "abovePrompt:previous"),
        ("left", "abovePrompt:previous"), ("enter", "abovePrompt:press"), ("space", "abovePrompt:press"),
        ("escape", "abovePrompt:leave"), ("up", "pane:scrollUp"), ("down", "pane:scrollDown"),
        ("pageup", "pane:pageUp"), ("pagedown", "pane:pageDown"), ("home", "pane:top"),
        ("end", "pane:bottom"),
    ]),
    ("AbovePromptInput", &[
        ("tab", "abovePrompt:next"), ("shift+tab", "abovePrompt:previous"), ("enter", "abovePrompt:press"),
        ("escape", "abovePrompt:leave"),
    ]),
    ("AbovePromptSelect", &[
        ("tab", "abovePrompt:next"), ("shift+tab", "abovePrompt:previous"),
        ("down", "abovePrompt:highlightNext"), ("up", "abovePrompt:highlightPrevious"),
        ("enter", "abovePrompt:press"), ("escape", "abovePrompt:leave"),
    ]),
    ("Pane", &[
        ("tab", "abovePrompt:next"), ("shift+tab", "abovePrompt:previous"), ("enter", "abovePrompt:press"),
        ("escape", "abovePrompt:leave"), ("up", "pane:scrollUp"), ("down", "pane:scrollDown"),
        ("pageup", "pane:pageUp"), ("pagedown", "pane:pageDown"), ("home", "pane:top"),
        ("end", "pane:bottom"), ("ctrl+x left", "pane:grow"), ("ctrl+x up", "pane:grow"),
        ("ctrl+x right", "pane:shrink"), ("ctrl+x down", "pane:shrink"), ("ctrl+x x", "pane:close"),
    ]),
    ("PaneField", &[
        ("pageup", "pane:pageUp"), ("pagedown", "pane:pageDown"), ("ctrl+x x", "pane:close"),
    ]),
    ("DiffDialog", &[
        ("escape", "diff:dismiss"), ("left", "diff:previousSource"), ("right", "diff:nextSource"),
        ("up", "diff:previousFile"), ("down", "diff:nextFile"), ("j", "diff:nextFile"),
        ("k", "diff:previousFile"), ("pageup", "scroll:pageUp"), ("pagedown", "scroll:pageDown"),
        ("space", "scroll:fullPageDown"), ("shift+space", "scroll:fullPageUp"), ("b", "scroll:fullPageUp"),
        ("g", "scroll:top"), ("shift+g", "scroll:bottom"), ("home", "scroll:top"), ("end", "scroll:bottom"),
    ]),
    ("ModelPicker", &[
        ("left", "modelPicker:decreaseEffort"), ("right", "modelPicker:increaseEffort"),
        ("s", "modelPicker:thisSessionOnly"),
    ]),
    ("EffortSlider", &[
        ("left", "effortSlider:decreaseEffort"), ("right", "effortSlider:increaseEffort"),
        ("tab", "effortSlider:toggleUltracode"), ("s", "effortSlider:thisSessionOnly"),
    ]),
    ("Select", &[
        ("up", "select:previous"), ("down", "select:next"), ("j", "select:next"), ("k", "select:previous"),
        ("ctrl+n", "select:next"), ("ctrl+p", "select:previous"), ("pageup", "select:pageUp"),
        ("pagedown", "select:pageDown"), ("home", "select:first"), ("end", "select:last"),
        ("enter", "select:accept"), ("escape", "select:cancel"),
    ]),
    ("Plugin", &[
        ("space", "plugin:toggle"), ("i", "plugin:install"), ("f", "plugin:favorite"),
        ("ctrl+s", "plugin:cycleMarketplace"),
    ]),
    ("Agents", &[
        ("ctrl+s", "agents:switchView"), ("ctrl+t", "agents:togglePin"), ("ctrl+f", "agents:find"),
        ("ctrl+r", "agents:rename"), ("ctrl+up", "agents:previousGroup"),
        ("meta+up", "agents:previousGroup"), ("ctrl+down", "agents:nextGroup"),
        ("meta+down", "agents:nextGroup"),
    ]),
];

const ACTIONS: &[&str] = &[
    "app:interrupt", "app:exit", "app:toggleTodos", "app:toggleTranscript", "app:toggleBrief",
    "app:toggleReplTab", "app:toggleDiffNoiseFilter", "app:diffFileListUp", "app:diffFileListDown",
    "app:toggleDiffPreSession", "app:cycleDiffBase", "app:closeSession", "app:toggleTerminal", "app:redraw",
    "app:openArtifact",
    "strip:jump1", "strip:jump2", "strip:jump3", "strip:jump4", "strip:jump5", "strip:jump6", "strip:jump7",
    "strip:jump8", "strip:jump9", "strip:next", "strip:previous", "strip:tabNext", "strip:tabPrevious",
    "strip:viewAll", "strip:toggle", "strip:new", "history:search", "history:previous", "history:next",
    "chat:cancel", "chat:killAgents", "chat:cycleMode", "chat:cycleProactivity", "chat:attentionUp",
    "chat:attentionDown", "chat:modelPicker", "chat:increaseEffort", "chat:decreaseEffort", "chat:fastMode",
    "chat:defaultToNewerModel", "chat:thinkingToggle", "chat:workflowKeywordToggle", "chat:submit",
    "chat:queueSubmit", "chat:sendNow", "chat:newline", "chat:undo", "chat:externalEditor", "chat:stash",
    "chat:imagePaste", "chat:clearInput", "chat:clearScreen", "autocomplete:accept", "autocomplete:dismiss",
    "autocomplete:previous", "autocomplete:next", "confirm:yes", "confirm:no", "confirm:previous",
    "confirm:next", "confirm:nextField", "confirm:previousField", "confirm:cycleMode",
    "heldMessage:alwaysDeliver", "permissionPrompt:reportUnwanted", "confirm:toggle",
    "tabs:next", "tabs:previous", "transcript:toggleShowAll", "transcript:exit", "historySearch:next",
    "historySearch:accept", "historySearch:cancel", "historySearch:execute", "historySearch:cycleScope",
    "task:background", "theme:toggleSyntaxHighlighting", "theme:editCustom", "help:dismiss",
    "proactivityMenu:previousMode", "proactivityMenu:nextMode", "attachments:next", "attachments:previous",
    "attachments:remove", "attachments:exit", "footer:up", "footer:down", "footer:next", "footer:previous",
    "footer:openSelected", "footer:clearSelection", "footer:close", "footer:dismiss", "abovePrompt:toggle",
    "abovePrompt:focus", "abovePrompt:next", "abovePrompt:previous", "abovePrompt:press",
    "abovePrompt:leave", "abovePrompt:highlightNext", "abovePrompt:highlightPrevious", "pane:scrollUp",
    "pane:scrollDown", "pane:pageUp", "pane:pageDown", "pane:top", "pane:bottom", "pane:grow", "pane:shrink",
    "pane:close", "pane:next", "pane:previous", "diff:dismiss", "diff:previousSource", "diff:nextSource",
    "diff:back", "diff:previousFile", "diff:nextFile", "feedbackSurvey:bad", "feedbackSurvey:fine",
    "feedbackSurvey:good", "modelPicker:decreaseEffort", "modelPicker:increaseEffort",
    "modelPicker:thisSessionOnly", "effortSlider:decreaseEffort", "effortSlider:increaseEffort",
    "effortSlider:toggleUltracode", "effortSlider:thisSessionOnly", "effortSlider:adaptive", "select:next", "select:previous",
    "select:pageUp", "select:pageDown", "select:first", "select:last", "select:accept", "select:cancel",
    "plugin:toggle", "plugin:install", "plugin:favorite", "plugin:cycleMarketplace",
    "permission:toggleDebug", "settings:search", "settings:retry", "settings:periodDay",
    "settings:periodWeek", "settings:fixUsage", "settings:sortByTokens", "voice:pushToTalk", "scroll:pageUp",
    "scroll:pageDown", "scroll:lineUp", "scroll:lineDown", "scroll:top", "scroll:bottom",
    "scroll:halfPageUp", "scroll:halfPageDown", "scroll:fullPageUp", "scroll:fullPageDown", "selection:copy",
    "selection:clear", "selection:extendLeft", "selection:extendRight", "selection:extendUp",
    "selection:extendDown", "selection:extendLineStart", "selection:extendLineEnd", "agents:switchView",
    "agents:togglePin", "agents:find", "agents:nextGroup", "agents:previousGroup", "agents:rename",
    "agents:setGroup",
];

const DESCRIPTIONS: &[(&str, &str)] = &[
    ("confirm:yes", "confirm"),
    ("confirm:no", "cancel"),
    ("confirm:previous", "navigate"),
    ("confirm:next", "navigate"),
    ("confirm:nextField", "next field"),
    ("confirm:previousField", "previous field"),
    ("confirm:toggle", "toggle"),
    ("confirm:cycleMode", "cycle mode"),
    ("select:next", "navigate"),
    ("select:previous", "navigate"),
    ("select:pageUp", "page up"),
    ("select:pageDown", "page down"),
    ("select:first", "first"),
    ("select:last", "last"),
    ("select:accept", "select"),
    ("select:cancel", "cancel"),
    ("abovePrompt:toggle", "hide/show plugin panel"),
    ("abovePrompt:focus", "focus plugin buttons, inputs and selects"),
    ("abovePrompt:next", "navigate"),
    ("abovePrompt:previous", "navigate"),
    ("abovePrompt:press", "press / submit / pick"),
    ("abovePrompt:leave", "back to prompt"),
    ("abovePrompt:highlightNext", "next option"),
    ("abovePrompt:highlightPrevious", "previous option"),
    ("pane:scrollUp", "scroll"),
    ("pane:scrollDown", "scroll"),
    ("pane:pageUp", "page up"),
    ("pane:pageDown", "page down"),
    ("pane:top", "top"),
    ("pane:bottom", "bottom"),
    ("pane:grow", "widen / heighten plugin pane"),
    ("pane:shrink", "narrow / shorten plugin pane"),
    ("pane:close", "close plugin pane"),
    ("pane:next", "show next plugin pane"),
    ("pane:previous", "show previous plugin pane"),
    ("tabs:next", "switch tab"),
    ("tabs:previous", "switch tab"),
    ("app:toggleReplTab", "switch tab"),
    ("app:toggleDiffNoiseFilter", "show/hide tests in diff panel"),
    ("app:diffFileListUp", "scroll diff panel file list"),
    ("app:diffFileListDown", "scroll diff panel file list"),
    ("app:toggleDiffPreSession", "show/hide pre-session changes in diff panel"),
    ("app:cycleDiffBase", "switch diff panel base"),
];

fn pressed(event: &KeyEvent) -> Option<Keystroke> {
    let modifiers = event.modifiers;
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let mut meta = modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
    let mut shift = modifiers.contains(KeyModifiers::SHIFT);
    let key = match event.code {
        KeyCode::Esc => "escape".to_string(),
        KeyCode::Enter => "enter".to_string(),
        KeyCode::Tab => "tab".to_string(),
        KeyCode::BackTab => {
            shift = true;
            "tab".to_string()
        }
        KeyCode::Backspace => "backspace".to_string(),
        KeyCode::Delete => "delete".to_string(),
        KeyCode::Up => "up".to_string(),
        KeyCode::Down => "down".to_string(),
        KeyCode::Left => "left".to_string(),
        KeyCode::Right => "right".to_string(),
        KeyCode::PageUp => "pageup".to_string(),
        KeyCode::PageDown => "pagedown".to_string(),
        KeyCode::Home => "home".to_string(),
        KeyCode::End => "end".to_string(),
        KeyCode::Char(c) => {
            // Legacy terminals send ctrl+\ ] ^ _ as the control codes
            // crossterm reads as ctrl+4 to ctrl+7.
            let mut c = match (ctrl, c) {
                (true, '4') => '\\',
                (true, '5') => ']',
                (true, '6') => '^',
                (true, '7') => '_',
                _ => c,
            };
            if cfg!(target_os = "macos") && !meta && !ctrl && c == '\u{2020}' {
                c = 't';
                meta = true;
            }
            if c.len_utf16() != 1 {
                return None;
            }
            let text = c.to_string();
            let lower: String = c.to_lowercase().collect();
            let upper: String = c.to_uppercase().collect();
            let caseless = lower == upper;
            shift = if c != ' ' && caseless && shift { false } else { shift || (text != lower && text == upper) };
            lower
        }
        _ => return None,
    };
    Some(Keystroke { key, ctrl, alt: meta, shift, meta, sup: modifiers.contains(KeyModifiers::SUPER) })
}

enum Resolved {
    Match(String, String),
    Unbound,
    Started(Chord),
    Cancelled,
    Nothing,
}

fn resolve(event: &KeyEvent, contexts: &[&str], bindings: &[Binding], pending: Option<&Chord>) -> Resolved {
    if event.code == KeyCode::Esc && pending.is_some() {
        return Resolved::Cancelled;
    }
    let Some(stroke) = pressed(event) else {
        return if pending.is_some() { Resolved::Cancelled } else { Resolved::Nothing };
    };
    let mut typed = pending.cloned().unwrap_or_default();
    typed.push(stroke);
    let mut longer: Vec<(String, bool)> = Vec::new();
    let mut exact = None;
    for binding in bindings.iter().filter(|binding| contexts.contains(&binding.context.as_str())) {
        if binding.chord.len() > typed.len() {
            if typed.iter().zip(&binding.chord).all(|(typed, bound)| same_keystroke(typed, bound)) {
                let text = chord_text(&binding.chord);
                let bound = binding.action.is_some();
                match longer.iter_mut().find(|(seen, _)| *seen == text) {
                    Some(entry) => entry.1 = bound,
                    None => longer.push((text, bound)),
                }
            }
        } else if same_chord(&typed, &binding.chord) {
            exact = Some(binding);
        }
    }
    if longer.iter().any(|(_, bound)| *bound) {
        return Resolved::Started(typed);
    }
    match exact {
        Some(Binding { action: Some(action), context, .. }) => Resolved::Match(action.clone(), context.clone()),
        Some(Binding { action: None, .. }) => Resolved::Unbound,
        None if pending.is_some() => Resolved::Cancelled,
        None => Resolved::Nothing,
    }
}

fn in_reach<'a>(contexts: &[&'a str]) -> Vec<&'a str> {
    let mut all = contexts.to_vec();
    all.push("Global");
    all
}

struct PendingChord {
    chord: Chord,
    started: Instant,
}

static PENDING: Mutex<Option<PendingChord>> = Mutex::new(None);

const CHORD_WAIT: Duration = Duration::from_secs(3);

pub struct Finished {
    action: String,
    context: String,
}

pub enum Press {
    Swallowed,
    Chord(Finished),
    Key,
}

pub fn press(event: &KeyEvent, contexts: &[&str]) -> Press {
    let contexts = in_reach(contexts);
    let mut pending = PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let waiting = pending.take().filter(|chord| chord.started.elapsed() < CHORD_WAIT).map(|chord| chord.chord);
    let resolved = with_bindings(|bindings| resolve(event, &contexts, bindings, waiting.as_ref()));
    match resolved {
        Resolved::Started(chord) => {
            *pending = Some(PendingChord { chord, started: Instant::now() });
            Press::Swallowed
        }
        Resolved::Cancelled => Press::Swallowed,
        Resolved::Match(action, context) if waiting.is_some() => Press::Chord(Finished { action, context }),
        Resolved::Unbound if waiting.is_some() => Press::Swallowed,
        Resolved::Match(..) | Resolved::Unbound | Resolved::Nothing => Press::Key,
    }
}

pub fn unbound_chord(event: &KeyEvent) -> Option<String> {
    let waiting = PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().filter(|chord| chord.started.elapsed() < CHORD_WAIT).map(|chord| chord.chord.clone())?;
    with_bindings(|bindings| chord_left_unbound(event, bindings, &waiting))
}

fn chord_left_unbound(event: &KeyEvent, bindings: &[Binding], waiting: &Chord) -> Option<String> {
    let KeyCode::Char(key @ 'a'..='z') = event.code else { return None };
    if event.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER) {
        return None;
    }
    let contexts = in_reach(&bindings.iter().map(|binding| binding.context.as_str()).collect::<Vec<_>>());
    matches!(resolve(event, &contexts, bindings, Some(waiting)), Resolved::Cancelled).then(|| format!("{} {key}", chord_text(waiting)))
}

static FINISHED: Mutex<Option<Finished>> = Mutex::new(None);

pub struct FinishedChord(());

impl FinishedChord {
    pub fn hold(finished: Finished) -> FinishedChord {
        *FINISHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(finished);
        FinishedChord(())
    }
}

impl Drop for FinishedChord {
    fn drop(&mut self) {
        *FINISHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

pub fn chord_timeout() -> Option<String> {
    let mut pending = PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !pending.as_ref().is_some_and(|chord| chord.started.elapsed() >= CHORD_WAIT) {
        return None;
    }
    let chord = pending.take()?.chord;
    debug("[keybindings] Chord timeout - cancelling");
    Some(format!("{} cancelled \u{2014} no next key within {}s", platform_chord(&chord), CHORD_WAIT.as_secs()))
}

pub fn action(event: &KeyEvent, contexts: &[&str]) -> Option<String> {
    let contexts = in_reach(contexts);
    if let Some(finished) = FINISHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
        return contexts.contains(&finished.context.as_str()).then(|| finished.action.clone());
    }
    with_bindings(|bindings| match resolve(event, &contexts, bindings, None) {
        Resolved::Match(action, _) => Some(action),
        _ => None,
    })
}

fn canonical(action: &str) -> Option<KeyEvent> {
    let code = match action {
        "select:previous" | "confirm:previous" => KeyCode::Up,
        "select:next" | "confirm:next" => KeyCode::Down,
        "select:pageUp" => KeyCode::PageUp,
        "select:pageDown" => KeyCode::PageDown,
        "select:first" => KeyCode::Home,
        "select:last" => KeyCode::End,
        "select:accept" | "confirm:yes" => KeyCode::Enter,
        "select:cancel" | "confirm:no" | "help:dismiss" => KeyCode::Esc,
        "confirm:nextField" | "tabs:next" => KeyCode::Tab,
        "confirm:previousField" | "confirm:cycleMode" | "tabs:previous" => {
            return Some(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        }
        "confirm:toggle" | "plugin:toggle" => KeyCode::Char(' '),
        "plugin:install" => KeyCode::Char('i'),
        "plugin:favorite" => KeyCode::Char('f'),
        "plugin:cycleMarketplace" => return Some(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        _ => return None,
    };
    Some(KeyEvent::new(code, KeyModifiers::NONE))
}

fn bound_by_default(event: &KeyEvent, contexts: &[&str]) -> bool {
    static PARSED: LazyLock<Vec<Binding>> = LazyLock::new(defaults);
    let Some(stroke) = pressed(event) else { return false };
    let contexts = in_reach(contexts);
    PARSED.iter().any(|binding| {
        binding.chord.len() == 1 && contexts.contains(&binding.context.as_str()) && same_keystroke(&binding.chord[0], &stroke)
    })
}

pub fn translate(event: KeyEvent, contexts: &[&str], typing: bool) -> KeyEvent {
    let printable = matches!(event.code, KeyCode::Char(_))
        && !event.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER);
    if typing && printable {
        return event;
    }
    match action(&event, contexts) {
        Some(action) => canonical(&action).unwrap_or(event),
        None if bound_by_default(&event, contexts) => KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
        None => event,
    }
}

#[derive(Clone, Debug)]
struct Warning {
    kind: &'static str,
    severity: &'static str,
    message: String,
    key: Option<String>,
    context: Option<String>,
    suggestion: Option<String>,
}

impl Warning {
    fn parse(message: impl Into<String>, suggestion: Option<&str>) -> Warning {
        Warning {
            kind: "parse_error",
            severity: "error",
            message: message.into(),
            key: None,
            context: None,
            suggestion: suggestion.map(str::to_string),
        }
    }
}

const CONTEXTS: [&str; 32] = [
    "Global", "Chat", "Autocomplete", "Confirmation", "HeldMessage", "PermissionPrompt", "Help", "ProactivityMenu",
    "Transcript", "HistorySearch", "Task", "ThemePicker", "Settings", "Tabs", "Attachments", "Footer", "AbovePrompt",
    "AbovePromptInput", "AbovePromptSelect", "Pane", "PaneField", "MessageSelector", "DiffDialog", "DiffPanel",
    "FeedbackSurvey", "SessionTabs", "ModelPicker", "EffortSlider", "Select", "Plugin", "Scroll", "Agents",
];

static RESERVED: [(&str, &str, &str); 7] = [
    ("ctrl+c", "Cannot be rebound - used for interrupt/exit (hardcoded)", "error"),
    ("ctrl+d", "Cannot be rebound - used for exit (hardcoded)", "error"),
    ("ctrl+m", "Cannot be rebound - identical to Enter in terminals (both send CR)", "error"),
    ("ctrl+[", "Cannot be rebound - identical to Escape in terminals", "error"),
    ("ctrl+i", "Cannot be rebound - identical to Tab in terminals", "error"),
    ("ctrl+h", "Cannot be rebound - identical to Backspace in terminals", "error"),
    ("capslock", "Caps Lock is not delivered to terminal applications", "error"),
];

static TERMINAL_RESERVED: [(&str, &str, &str); 2] = [
    ("ctrl+z", "Unix process suspend (SIGTSTP)", "warning"),
    ("ctrl+\\", "Terminal quit signal (SIGQUIT)", "error"),
];

static MAC_RESERVED: [(&str, &str, &str); 6] = [
    ("cmd+v", "macOS system paste", "error"),
    ("cmd+x", "macOS system cut", "error"),
    ("cmd+q", "macOS quit application", "error"),
    ("cmd+w", "macOS close window/tab", "error"),
    ("cmd+tab", "macOS app switcher", "error"),
    ("cmd+space", "macOS Spotlight", "error"),
];

fn reserved_keys() -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> {
    let mac: &'static [(&'static str, &'static str, &'static str)] = if platform() == "macos" { &MAC_RESERVED } else { &[] };
    RESERVED.iter().chain(TERMINAL_RESERVED.iter()).chain(mac.iter())
}

fn normalize(text: &str) -> String {
    if text == " " {
        return "space".to_string();
    }
    text.split_whitespace().map(normalize_stroke).collect::<Vec<_>>().join(" ")
}

fn normalize_stroke(stroke: &str) -> String {
    let mut modifiers: Vec<&str> = Vec::new();
    let mut key = String::new();
    for part in stroke.split('+') {
        let part = part.trim().to_lowercase();
        match part.as_str() {
            "ctrl" | "control" => modifiers.push("ctrl"),
            "alt" | "opt" | "option" | "meta" => modifiers.push("alt"),
            "cmd" | "command" | "super" | "win" => modifiers.push("cmd"),
            "shift" => modifiers.push("shift"),
            "esc" => key = "escape".to_string(),
            "return" => key = "enter".to_string(),
            "del" => key = "delete".to_string(),
            "\u{2191}" => key = "up".to_string(),
            "\u{2193}" => key = "down".to_string(),
            "\u{2190}" => key = "left".to_string(),
            "\u{2192}" => key = "right".to_string(),
            "caps" | "caps-lock" | "caps_lock" => key = "capslock".to_string(),
            other => key = other.to_string(),
        }
    }
    modifiers.sort_unstable();
    modifiers.push(&key);
    modifiers.join("+")
}

fn entries(map: &serde_json::Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<(&String, &Value)> = map.iter().collect();
    entries.sort_by_key(|(key, _)| array_index(key).map_or((1, 0), |index| (0, index)));
    entries
}

const CLIP: usize = 80;

fn clip(text: &str) -> String {
    let units = text.encode_utf16().count();
    if units <= CLIP {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut width = 0;
    for c in text.chars() {
        if width + c.len_utf16() > CLIP {
            break;
        }
        width += c.len_utf16();
        kept.push(c);
    }
    format!("{kept}\u{2026} [+{} chars]", units - width)
}

fn list(items: &[String], word: &str) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} {word} {second}"),
        [rest @ .., last] => format!("{}, {word} {last}", rest.join(", ")),
    }
}

const MODIFIER_NAMES: [&str; 11] = ["ctrl", "control", "alt", "opt", "option", "shift", "meta", "cmd", "command", "super", "win"];

fn nearest_modifier(text: &str) -> Option<&'static str> {
    let length = text.encode_utf16().count();
    let target: Vec<_> = text.chars().collect();
    let mut best = None;
    let mut best_distance = 2;
    for name in MODIFIER_NAMES {
        if name.len().abs_diff(length) > 1 {
            continue;
        }
        let distance = crate::suggestion::distance(&target, name.chars(), 1, true);
        if distance < best_distance {
            best = Some(name);
            best_distance = distance;
        }
    }
    best
}

fn check_key(text: &str, context: Option<&str>) -> Option<Warning> {
    let trimmed = text.trim();
    let strokes: Vec<&str> = if text == " " {
        Vec::new()
    } else if trimmed.is_empty() {
        vec![""]
    } else {
        trimmed.split_whitespace().collect()
    };
    let empty_part = text != " " && text.split('+').any(|part| part.trim().is_empty());
    let chars: Vec<char> = trimmed.chars().collect();
    let spaced_plus =
        chars.windows(2).any(|pair| (pair[0].is_whitespace() && pair[1] == '+') || (pair[0] == '+' && pair[1].is_whitespace()));
    let split_press = spaced_plus && strokes.iter().any(|stroke| keystroke(stroke).key.is_empty());
    if empty_part || split_press {
        let shown = clip(text);
        let (message, suggestion) = if empty_part {
            (format!("Empty key part in \"{shown}\""), "Remove extra \"+\" characters")
        } else {
            (
                format!("A space next to \"+\" splits \"{shown}\" into separate presses, and one of them has no key"),
                "Remove the spaces next to \"+\"",
            )
        };
        return Some(Warning {
            kind: "parse_error",
            severity: "error",
            message,
            key: Some(text.to_string()),
            context: None,
            suggestion: Some(suggestion.to_string()),
        });
    }
    let mut strays: Vec<&str> = Vec::new();
    let mut corrected: Vec<String> = Vec::new();
    let mut correctable = true;
    for stroke in &strokes {
        let parts: Vec<&str> = stroke.split('+').collect();
        let key_at = parts.iter().rposition(|part| !keystroke(part).key.is_empty());
        let mut held = keystroke(stroke);
        let mut kept: Vec<&str> = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            if Some(index) == key_at || keystroke(part).key.is_empty() {
                kept.push(*part);
                continue;
            }
            strays.push(*part);
            let Some(modifier) = nearest_modifier(&part.to_lowercase()) else {
                correctable = false;
                continue;
            };
            let named = keystroke(modifier);
            let flags = |stroke: &Keystroke| [stroke.ctrl, stroke.alt, stroke.shift, stroke.meta, stroke.sup];
            if flags(&held).iter().zip(flags(&named)).any(|(had, adds)| *had && adds) {
                continue;
            }
            kept.push(modifier);
            held.ctrl |= named.ctrl;
            held.alt |= named.alt;
            held.shift |= named.shift;
            held.meta |= named.meta;
            held.sup |= named.sup;
        }
        corrected.push(kept.join("+"));
    }
    if strays.is_empty() {
        return None;
    }
    let mut unique: Vec<&str> = Vec::new();
    for stray in strays {
        if !unique.contains(&stray) {
            unique.push(stray);
        }
    }
    let named = if unique.len() > 4 { 3 } else { unique.len() };
    let mut names: Vec<String> = unique[..named].iter().map(|name| format!("\"{}\"", clip(name))).collect();
    if unique.len() > named {
        names.push(format!("{} more", unique.len() - named));
    }
    let verb = if unique.len() == 1 { "is not a modifier" } else { "are not modifiers" };
    let place = context.map(|name| format!(" in {name}")).unwrap_or_default();
    let applied = clip(&chord_text(&chord(text)));
    let guess = corrected.join(" ");
    let suggestion = if correctable && guess.encode_utf16().count() <= CLIP {
        format!("Did you mean \"{guess}\"?")
    } else {
        "Use ctrl, alt, shift, meta, or cmd before \"+\"; for keys pressed one after another, put a space between them, as in \"ctrl+x ctrl+s\"".to_string()
    };
    Some(Warning {
        kind: "parse_error",
        severity: "error",
        message: format!("{} {verb}, so \"{}\"{place} applies to \"{applied}\" instead", list(&names, "and"), clip(text)),
        key: Some(text.to_string()),
        context: None,
        suggestion: Some(suggestion),
    })
}

fn suggest_action(action: &str) -> String {
    let lower: Vec<_> = action.to_lowercase().chars().collect();
    let mut best = None;
    let mut best_distance = 3;
    for candidate in ACTIONS {
        let distance = crate::suggestion::distance(&lower, candidate.chars().map(|c| c.to_ascii_lowercase()), 2, false);
        if distance < best_distance {
            best = Some(*candidate);
            best_distance = distance;
        }
    }
    if let Some(best) = best {
        return format!("Did you mean \"{best}\"?");
    }
    let namespace = action.split(':').next().unwrap_or(action);
    let prefix = format!("{namespace}:");
    let same: Vec<&str> = ACTIONS.iter().copied().filter(|candidate| candidate.starts_with(&prefix)).collect();
    if !same.is_empty() {
        return format!("Valid \"{namespace}:\" actions: {}", same.join(", "));
    }
    let mut namespaces: Vec<String> = Vec::new();
    for candidate in ACTIONS {
        let namespace = format!("{}:", candidate.split(':').next().unwrap_or(candidate));
        if !namespaces.contains(&namespace) {
            namespaces.push(namespace);
        }
    }
    format!("Valid action namespaces: {}", namespaces.join(", "))
}

fn check_block(block: &Value, index: usize, found: &mut Vec<Warning>) {
    static COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^command:[a-zA-Z0-9:\-_]+$").expect("command pattern"));
    let number = index + 1;
    let Some(object) = block.as_object() else {
        found.push(Warning::parse(format!("Keybinding block {number} is not an object"), None));
        return;
    };
    let mut context = None;
    match object.get("context").and_then(Value::as_str) {
        None => found.push(Warning::parse(format!("Keybinding block {number} missing \"context\" field"), None)),
        Some(name) if !CONTEXTS.contains(&name) => found.push(Warning {
            kind: "invalid_context",
            severity: "error",
            message: format!("Unknown context \"{name}\""),
            key: None,
            context: Some(name.to_string()),
            suggestion: Some(format!("Valid contexts: {}", CONTEXTS.join(", "))),
        }),
        Some(name) => context = Some(name),
    }
    let Some(map) = object.get("bindings").and_then(Value::as_object) else {
        found.push(Warning::parse(format!("Keybinding block {number} missing \"bindings\" field"), None));
        return;
    };
    let problem = |severity: &'static str, message: String, key: &str, suggestion: Option<String>| Warning {
        kind: "invalid_action",
        severity,
        message,
        key: Some(key.to_string()),
        context: context.map(str::to_string),
        suggestion,
    };
    for (key, action) in entries(map) {
        if let Some(mut warning) = check_key(key, context) {
            warning.context = context.map(str::to_string);
            found.push(warning);
        }
        match action {
            Value::Null => {}
            Value::String(action) if action.starts_with("command:") => {
                if !COMMAND.is_match(action) {
                    found.push(problem(
                        "warning",
                        format!("Invalid command binding \"{action}\" for \"{key}\": command name may only contain alphanumeric characters, colons, hyphens, and underscores"),
                        key,
                        None,
                    ));
                }
                if let Some(name) = context.filter(|name| *name != "Chat") {
                    found.push(problem(
                        "warning",
                        format!("Command binding \"{action}\" must be in \"Chat\" context, not \"{name}\""),
                        key,
                        Some("Move this binding to a block with \"context\": \"Chat\"".to_string()),
                    ));
                }
            }
            Value::String(action) if !known_action(action) && alias(action) == action => {
                let place = context.map(|name| format!(" in {name}")).unwrap_or_default();
                found.push(problem(
                    "error",
                    format!("Unknown action \"{action}\" for \"{key}\"{place} \u{2014} this binding is ignored"),
                    key,
                    Some(suggest_action(action)),
                ));
            }
            Value::String(action) if action == "voice:pushToTalk" => {
                let first = chord(key).into_iter().next();
                let letter = first.filter(|stroke| {
                    !stroke.ctrl
                        && !stroke.alt
                        && !stroke.shift
                        && !stroke.meta
                        && !stroke.sup
                        && stroke.key.len() == 1
                        && stroke.key.bytes().all(|byte| byte.is_ascii_lowercase())
                });
                if letter.is_some() {
                    found.push(problem(
                        "warning",
                        format!("Binding \"{key}\" to voice:pushToTalk prints into the input during warmup; use space or a modifier combo like meta+k"),
                        key,
                        None,
                    ));
                }
            }
            Value::String(_) => {}
            _ => found.push(problem("error", format!("Invalid action for \"{key}\": must be a string or null"), key, None)),
        }
    }
}

fn duplicate_bindings(blocks: &[Value], found: &mut Vec<Warning>) {
    let mut contexts: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    for block in blocks {
        let context = block["context"].as_str().unwrap_or_default();
        let Some(map) = block["bindings"].as_object() else { continue };
        let at = match contexts.iter().position(|(name, _)| *name == context) {
            Some(at) => at,
            None => {
                contexts.push((context, Vec::new()));
                contexts.len() - 1
            }
        };
        let seen = &mut contexts[at].1;
        for (key, action) in entries(map) {
            let normal = normalize(key);
            let action = action.as_str();
            match seen.iter_mut().find(|(seen, _)| *seen == normal) {
                Some((_, previous)) => {
                    if !previous.is_empty() && Some(previous.as_str()) != action {
                        found.push(Warning {
                            kind: "duplicate",
                            severity: "warning",
                            message: format!("Duplicate binding \"{key}\" in {context} context"),
                            key: Some(key.clone()),
                            context: Some(context.to_string()),
                            suggestion: Some(format!("Previously bound to \"{previous}\". Only the last binding will be used.")),
                        });
                    }
                    *previous = action.unwrap_or("null").to_string();
                }
                None => seen.push((normal, action.unwrap_or("null").to_string())),
            }
        }
    }
}

fn reserved_bindings(blocks: &[Value], found: &mut Vec<Warning>) {
    for block in blocks {
        let context = block["context"].as_str().unwrap_or_default();
        let Some(map) = block["bindings"].as_object() else { continue };
        for (key, _) in entries(map) {
            let typed: Chord = key.split(' ').map(keystroke).collect();
            let shown = chord_text(&typed);
            let normal = normalize(&shown);
            for (reserved, reason, severity) in reserved_keys() {
                if normalize(reserved) == normal {
                    found.push(Warning {
                        kind: "reserved",
                        severity: *severity,
                        message: format!("\"{shown}\" may not work: {reason}"),
                        key: Some(shown.clone()),
                        context: Some(context.to_string()),
                        suggestion: None,
                    });
                }
            }
        }
    }
}

fn validate(blocks: &[Value]) -> Vec<Warning> {
    let mut found = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        check_block(block, index, &mut found);
    }
    duplicate_bindings(blocks, &mut found);
    reserved_bindings(blocks, &mut found);
    let mut seen = std::collections::HashSet::new();
    found.retain(|warning| {
        let key = warning.key.as_deref().unwrap_or("undefined");
        let context = warning.context.as_deref().unwrap_or("undefined");
        seen.insert(format!("{}:{key}:{context}", warning.kind))
    });
    found
}

fn duplicate_keys(text: &str) -> Vec<Warning> {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#""bindings"\s*:\s*\{([^{}]*(?:\{[^{}]*\}[^{}]*)*)\}"#).expect("bindings pattern")
    });
    static CONTEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""context"\s*:\s*"([^"]+)"[^{]*$"#).expect("context pattern"));
    static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)"\s*:"#).expect("key pattern"));
    let mut found = Vec::new();
    for block in BLOCK.captures_iter(text) {
        let Some(body) = block.get(1).filter(|body| !body.as_str().is_empty()) else { continue };
        let start = block.get(0).map_or(0, |whole| whole.start());
        let context = CONTEXT.captures(&text[..start]).and_then(|found| found.get(1)).map_or("unknown", |name| name.as_str());
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for key in KEY.captures_iter(body.as_str()) {
            let Some(key) = key.get(1).map(|key| key.as_str()) else { continue };
            let count = match counts.iter_mut().find(|(seen, _)| *seen == key) {
                Some(entry) => {
                    entry.1 += 1;
                    entry.1
                }
                None => {
                    counts.push((key, 1));
                    1
                }
            };
            if count == 2 {
                found.push(Warning {
                    kind: "duplicate",
                    severity: "warning",
                    message: format!("Duplicate key \"{key}\" in {context} bindings"),
                    key: Some(key.to_string()),
                    context: Some(context.to_string()),
                    suggestion: Some(
                        "This key appears multiple times in the same context. JSON uses the last value, earlier values are ignored."
                            .to_string(),
                    ),
                });
            }
        }
    }
    found
}

const TEMPLATE_SKIPS: [&str; 3] = ["FeedbackSurvey", "PermissionPrompt", "SessionTabs"];

fn effort_steps_released() -> bool {
    matches!(crate::config::growthbook_feature("tengu_velvety_kay"), Some(Value::Bool(true)))
}

pub fn template() -> String {
    let hard: Vec<String> = RESERVED.iter().map(|(key, _, _)| normalize(key)).collect();
    let effort_steps = effort_steps_released();
    let mut blocks: Vec<(&str, serde_json::Map<String, Value>)> = Vec::new();
    for (context, key, action) in default_entries() {
        let effort_step = matches!(action, "chat:increaseEffort" | "chat:decreaseEffort");
        if TEMPLATE_SKIPS.contains(&context) || hard.contains(&normalize(key)) || (effort_step && !effort_steps) {
            continue;
        }
        if blocks.last().is_none_or(|(name, _)| *name != context) {
            blocks.push((context, serde_json::Map::new()));
        }
        if let Some((_, bindings)) = blocks.last_mut() {
            bindings.insert(key.to_string(), Value::from(action));
        }
    }
    let blocks: Vec<Value> =
        blocks.into_iter().map(|(context, bindings)| serde_json::json!({ "context": context, "bindings": bindings })).collect();
    let file = serde_json::json!({
        "$schema": "https://www.schemastore.org/claude-code-keybindings.json",
        "$docs": "https://code.claude.com/docs/en/keybindings",
        "bindings": blocks,
    });
    format!("{}\n", serde_json::to_string_pretty(&file).unwrap_or_default())
}

const CONTEXT_DESCRIPTIONS: [(&str, &str); 32] = [
    ("Global", "Active everywhere, regardless of focus"),
    ("Chat", "When the chat input is focused"),
    ("Autocomplete", "When autocomplete menu is visible"),
    ("Confirmation", "When a confirmation/permission dialog is shown"),
    ("HeldMessage", "When a message from another session waits for your approval"),
    ("PermissionPrompt", "When a permission prompt can be reported as unwanted"),
    ("Help", "When the help overlay is open"),
    ("ProactivityMenu", "When the proactivity dialog is open"),
    ("Transcript", "When viewing the transcript"),
    ("HistorySearch", "When searching command history (ctrl+r)"),
    ("Task", "When a task/agent is running in the foreground"),
    ("ThemePicker", "When the theme picker is open"),
    ("Settings", "When the settings menu is open"),
    ("Tabs", "When tab navigation is active"),
    ("Attachments", "When navigating image attachments in a select dialog"),
    ("Footer", "When footer indicators are focused"),
    ("AbovePrompt", "When a plugin's panel above the prompt, or a button in it, has keyboard focus"),
    ("AbovePromptInput", "When a plugin's input field above the prompt has keyboard focus"),
    ("AbovePromptSelect", "When a plugin's select above the prompt has keyboard focus"),
    ("Pane", "When a plugin's pane or a clicked file has keyboard focus"),
    ("PaneField", "When an input field or select in a plugin's pane has keyboard focus"),
    ("MessageSelector", "When the message selector (rewind) is open"),
    ("DiffDialog", "When the diff dialog is open"),
    ("DiffPanel", "When the diff sidebar panel is open"),
    ("FeedbackSurvey", "When the session feedback survey has been typed over"),
    ("SessionTabs", "When a session on screen can be closed under the session tabs"),
    ("ModelPicker", "When the model picker is open"),
    ("EffortSlider", "When the effort slider is open"),
    ("Select", "When a select/list component is focused"),
    ("Plugin", "When the plugin dialog is open"),
    ("Scroll", "When a scrollable view is focused (fullscreen layout)"),
    ("Agents", "When the agents view (`mikmik agents`) is open"),
];

const HELP_SECTIONS: &str = include_str!("keybindings_help.md");

fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = vec![format!("| {} |", head.join(" | ")), format!("| {} |", head.iter().map(|_| "---").collect::<Vec<_>>().join(" | "))];
    out.extend(rows.iter().map(|row| format!("| {} |", row.join(" | "))));
    out.join("\n")
}

fn reserved_section() -> String {
    let mut out = vec!["### Non-rebindable (errors)".to_string()];
    out.extend(RESERVED.iter().map(|(key, reason, _)| format!("- `{key}` \u{2014} {reason}")));
    out.push(String::new());
    out.push("### Terminal reserved (errors/warnings)".to_string());
    out.extend(TERMINAL_RESERVED.iter().map(|(key, reason, severity)| {
        format!("- `{key}` \u{2014} {reason} ({})", if *severity == "error" { "will not work" } else { "may conflict" })
    }));
    out.push(String::new());
    out.push("### macOS reserved (errors)".to_string());
    out.extend(MAC_RESERVED.iter().map(|(key, reason, _)| format!("- `{key}` \u{2014} {reason}")));
    out.join("\n")
}

fn contexts_section() -> String {
    let rows: Vec<Vec<String>> = CONTEXT_DESCRIPTIONS
        .iter()
        .filter(|(context, _)| *context != "ProactivityMenu" && !TEMPLATE_SKIPS.contains(context))
        .map(|(context, description)| vec![format!("`{context}`"), description.to_string()])
        .collect();
    table(&["Context", "Description"], &rows)
}

fn listed_action(action: &str, effort_steps: bool) -> bool {
    match action {
        "chat:cycleProactivity" | "chat:attentionUp" | "chat:attentionDown" | "agents:setGroup" => false,
        "chat:increaseEffort" | "chat:decreaseEffort" => effort_steps,
        "plugin:cycleMarketplace" => true,
        "permissionPrompt:reportUnwanted" | "effortSlider:adaptive" => false,
        _ => !action.starts_with("proactivityMenu:") && !action.starts_with("strip:") && !action.starts_with("feedbackSurvey:"),
    }
}

fn action_home(action: &str) -> &'static str {
    match action.split(':').next().unwrap_or_default() {
        "app" => "Global",
        "history" => "Global or Chat",
        "chat" => "Chat",
        "autocomplete" => "Autocomplete",
        "confirm" | "permission" => "Confirmation",
        "tabs" => "Tabs",
        "transcript" => "Transcript",
        "historySearch" => "HistorySearch",
        "task" => "Task",
        "theme" => "ThemePicker",
        "help" => "Help",
        "attachments" => "Attachments",
        "footer" => "Footer",
        "abovePrompt" => "Chat, AbovePrompt, AbovePromptInput, AbovePromptSelect or Pane",
        "pane" => "Pane",
        "diff" => "DiffDialog",
        "modelPicker" => "ModelPicker",
        "select" => "Select",
        _ => "Unknown",
    }
}

fn actions_section() -> String {
    let entries = default_entries();
    let effort_steps = effort_steps_released();
    let rows: Vec<Vec<String>> = ACTIONS
        .iter()
        .filter(|action| listed_action(action, effort_steps))
        .map(|action| {
            let bound: Vec<&(&str, &str, &str)> = entries.iter().filter(|(_, _, bound)| bound == action).collect();
            match bound.first() {
                Some((context, _, _)) => vec![
                    format!("`{action}`"),
                    bound.iter().map(|(_, key, _)| format!("`{key}`")).collect::<Vec<_>>().join(", "),
                    context.to_string(),
                ],
                None => vec![format!("`{action}`"), "(none)".to_string(), action_home(action).to_string()],
            }
        })
        .collect();
    table(&["Action", "Default Key(s)", "Context"], &rows)
}

pub fn help_skill_body(args: &str) -> String {
    let mut parts = vec![
        HELP_SECTIONS.to_string(),
        format!("## Reserved Shortcuts\n\n{}", reserved_section()),
        format!("## Available Contexts\n\n{}", contexts_section()),
        format!("## Available Actions\n\n{}", actions_section()),
    ];
    if !args.is_empty() {
        parts.push(format!("## User Request\n\n{args}"));
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod help_skill_tests {
    use super::*;

    #[test]
    fn the_help_skill_lists_contexts_and_actions() {
        let body = help_skill_body("rebind ctrl+s");
        assert!(body.starts_with("# Keybindings Skill\n"));
        assert!(body.contains("| `HeldMessage` | When a message from another session waits for your approval |"));
        assert!(!body.contains("| `SessionTabs` |"));
        assert!(body.contains("| `heldMessage:alwaysDeliver` | `ctrl+x a` | HeldMessage |"));
        assert!(body.contains("| `app:closeSession` | (none) | Global |"));
        assert!(!body.contains("`permissionPrompt:reportUnwanted`"));
        assert!(body.contains("### macOS reserved (errors)\n- `cmd+v` \u{2014} macOS system paste"));
        assert!(body.ends_with("## User Request\n\nrebind ctrl+s"));
    }
}

#[cfg(test)]
mod send_now_tests {
    use super::*;

    #[test]
    fn the_send_now_chord_skips_the_modified_enter() {
        let bindings = defaults();
        assert_eq!(send_now_chord_from(&bindings).as_deref(), Some("ctrl+x ctrl+s"));
    }

    #[test]
    fn the_hint_reads_chord_then_action() {
        let hint = send_now_chord_from(&defaults()).map(|chord| format!("{chord} to send now"));
        assert_eq!(hint.as_deref(), Some("ctrl+x ctrl+s to send now"));
    }

    #[test]
    fn only_modified_enter_bindings_still_name_the_last() {
        let bindings = vec![Binding {
            chord: chord("ctrl+enter"),
            action: Some("chat:sendNow".into()),
            context: "Chat".into(),
        }];
        assert_eq!(send_now_chord_from(&bindings).as_deref(), Some("ctrl+Enter"));
    }

    #[test]
    fn the_hint_offers_a_click_only_in_fullscreen_and_never_once_unbound() {
        assert_eq!(send_now_hint_from(&defaults(), false).as_deref(), Some("ctrl+x ctrl+s to send now"));
        assert_eq!(send_now_hint_from(&[], true).as_deref(), Some("click to send now"));
        assert_eq!(send_now_hint_from(&[], false), None);
        let mut unbound = defaults();
        let overrides: Vec<Binding> = unbound
            .iter()
            .filter(|binding| binding.context == "Chat" && binding.action.as_deref() == Some("chat:sendNow"))
            .map(|binding| Binding { chord: binding.chord.clone(), action: None, context: "Chat".into() })
            .collect();
        unbound.extend(overrides);
        assert_eq!(send_now_hint_from(&unbound, true), None);
    }
}

#[cfg(test)]
mod settings_key_tests {
    use super::*;

    fn settings_action(key: &str) -> Option<String> {
        let wanted = format!("{:?}", chord(key));
        defaults().into_iter().find(|binding| binding.context == "Settings" && format!("{:?}", binding.chord) == wanted).and_then(|binding| binding.action)
    }

    #[test]
    fn enter_and_space_both_change_a_config_row_and_escape_closes() {
        assert_eq!(settings_action("enter").as_deref(), Some("select:accept"));
        assert_eq!(settings_action("space").as_deref(), Some("select:accept"));
        assert_eq!(settings_action("escape").as_deref(), Some("confirm:no"));
    }
}

#[cfg(test)]
mod hint_chord_tests {
    use super::*;

    #[test]
    fn a_declared_hint_names_the_arrow_unless_the_user_rebound_it() {
        let table = defaults();
        assert_eq!(hint_chord_from("select:previous", "Select", &table, &table).as_deref(), Some("\u{2191}"));
        assert_eq!(hint_chord_from("confirm:no", "Confirmation", &table, &table).as_deref(), Some("Esc"));
        let mut rebound = table.clone();
        rebound.push(Binding { chord: chord("ctrl+u"), action: Some("select:previous".into()), context: "Select".into() });
        assert_eq!(hint_chord_from("select:previous", "Select", &rebound, &table).as_deref(), Some("ctrl+u"));
        assert_eq!(hint_chord_from("app:interrupt", "Confirmation", &table, &table), None);
        assert_eq!(chord_hint(&["\u{2191}", "\u{2193}"], "navigate", false), "\u{2191}/\u{2193} to navigate");
        assert_eq!(chord_hint(&["Esc"], "close", false), "esc to close");
    }

    #[test]
    fn dialog_key_hints_name_their_keys_in_lower_case() {
        assert_eq!(key_hint("enter", "confirm"), "enter to confirm");
        assert_eq!(key_hint("escape", "cancel"), "esc to cancel");
        assert_eq!(key_hint("tab", "switch"), "tab to switch");
        assert_eq!(key_hint(" ", "toggle"), "space to toggle");
        assert_eq!(key_hint("Esc", "go back"), "esc to go back");
        assert_eq!(keys_hint(&["up", "down"], "navigate"), "\u{2191}/\u{2193} to navigate");
        assert_eq!(key_hint("ctrl+o", "expand"), "ctrl+o to expand");
        assert!(confirm_guide().starts_with("enter to confirm \u{b7} "), "{}", confirm_guide());
    }
}

#[cfg(test)]
mod selection_clear_tests {
    use super::*;

    fn scroll_action(event: &KeyEvent, bindings: &[Binding]) -> Option<String> {
        match resolve(event, &in_reach(&["Scroll"]), bindings, None) {
            Resolved::Match(action, _) => Some(action),
            _ => None,
        }
    }

    #[test]
    fn a_user_key_reaches_selection_clear_in_the_scroll_context() {
        let key = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        let table = defaults();
        assert!(table.iter().all(|binding| binding.action.as_deref() != Some("selection:clear")));
        assert_ne!(scroll_action(&key, &table).as_deref(), Some("selection:clear"));
        let mut bound = table.clone();
        bound.extend(user_bindings(&[serde_json::json!({"context": "Scroll", "bindings": {"ctrl+g": "selection:clear"}})]));
        assert_eq!(scroll_action(&key, &bound).as_deref(), Some("selection:clear"));
    }
}

#[cfg(test)]
mod unbound_chord_tests {
    use super::*;

    #[test]
    fn a_plain_letter_no_context_binds_after_a_waiting_chord_is_an_unbound_chord() {
        let table = defaults();
        let ctrl_x = vec![pressed(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)).unwrap()];
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('q'), KeyModifiers::NONE), &table, &ctrl_x).as_deref(), Some("ctrl+x q"));
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('a'), KeyModifiers::NONE), &table, &ctrl_x), None);
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('x'), KeyModifiers::NONE), &table, &ctrl_x), None);
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('q'), KeyModifiers::CONTROL), &table, &ctrl_x), None);
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('Q'), KeyModifiers::SHIFT), &table, &ctrl_x), None);
        assert_eq!(chord_left_unbound(&key(KeyCode::Char('1'), KeyModifiers::NONE), &table, &ctrl_x), None);
    }
}
