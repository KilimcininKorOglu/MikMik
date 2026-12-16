use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use ratatui::style::Color;
use serde_json::{Map, Value};

use crate::tui::markdown::{ansi_color, color, Theme};

pub const PREFIX: &str = "custom:";

pub const BASES: [&str; 6] = ["dark", "light", "light-daltonized", "dark-daltonized", "light-ansi", "dark-ansi"];

const MAX_BYTES: u64 = 262_144;

const POLL: Duration = Duration::from_millis(100);
const STABLE: Duration = Duration::from_millis(300);

pub const KEYS: [&str; 72] = [
    "autoAccept", "autoAcceptShimmer", "skill", "bashBorder", "claude", "claudeShimmer",
    "claudeBlue_FOR_SYSTEM_SPINNER", "claudeBlueShimmer_FOR_SYSTEM_SPINNER", "permission",
    "permissionShimmer", "planMode", "ide", "promptBorder", "promptBorderShimmer", "text",
    "inverseText", "inactive", "inactiveShimmer", "subtle", "suggestion", "remember", "background",
    "success", "error", "warning", "merged", "warningShimmer", "diffAdded", "diffRemoved",
    "diffAddedDimmed", "diffRemovedDimmed", "diffAddedWord", "diffRemovedWord",
    "red_FOR_SUBAGENTS_ONLY", "blue_FOR_SUBAGENTS_ONLY", "green_FOR_SUBAGENTS_ONLY",
    "yellow_FOR_SUBAGENTS_ONLY", "purple_FOR_SUBAGENTS_ONLY", "orange_FOR_SUBAGENTS_ONLY",
    "pink_FOR_SUBAGENTS_ONLY", "cyan_FOR_SUBAGENTS_ONLY", "professionalBlue", "chromeYellow",
    "clawd_body", "clawd_background", "userMessageBackground", "userMessageBackgroundHover",
    "composerSidebarBackground", "selectionBg", "bashMessageBackgroundColor",
    "memoryBackgroundColor", "rate_limit_fill", "rate_limit_empty", "fastMode", "fastModeShimmer",
    "effortUltra", "briefLabelYou", "briefLabelClaude", "rainbow_red", "rainbow_orange",
    "rainbow_yellow", "rainbow_green", "rainbow_blue", "rainbow_indigo", "rainbow_violet",
    "rainbow_red_shimmer", "rainbow_orange_shimmer", "rainbow_yellow_shimmer",
    "rainbow_green_shimmer", "rainbow_blue_shimmer", "rainbow_indigo_shimmer",
    "rainbow_violet_shimmer",
];

const PALETTES: [[&str; 72]; 6] = [
    [
        "rgb(175,135,255)", "rgb(208,180,255)", "rgb(175,135,255)", "rgb(253,93,177)",
        "rgb(215,119,87)", "rgb(235,159,127)", "rgb(147,165,255)", "rgb(177,195,255)",
        "rgb(177,185,249)", "rgb(207,215,255)", "rgb(72,150,140)", "rgb(71,130,200)",
        "rgb(136,136,136)", "rgb(166,166,166)", "rgb(255,255,255)", "rgb(0,0,0)",
        "rgb(153,153,153)", "rgb(193,193,193)", "rgb(80,80,80)", "rgb(177,185,249)",
        "rgb(177,185,249)", "rgb(0,204,204)", "rgb(78,186,101)", "rgb(255,107,128)",
        "rgb(255,193,7)", "rgb(175,135,255)", "rgb(255,223,57)", "rgb(34,92,43)", "rgb(122,41,54)",
        "rgb(71,88,74)", "rgb(105,72,77)", "rgb(56,166,96)", "rgb(179,89,107)", "rgb(220,38,38)",
        "rgb(106,155,204)", "rgb(22,163,74)", "rgb(202,138,4)", "rgb(130,125,189)",
        "rgb(217,119,87)", "rgb(196,102,134)", "rgb(8,145,178)", "rgb(106,155,204)",
        "rgb(251,188,4)", "rgb(215,119,87)", "rgb(0,0,0)", "rgb(55, 55, 55)", "rgb(70, 70, 70)",
        "rgb(38, 38, 38)", "rgb(38, 79, 120)", "rgb(65, 60, 65)", "rgb(55, 65, 70)",
        "rgb(177,185,249)", "rgb(80,83,112)", "rgb(255,120,20)", "rgb(255,165,70)",
        "rgb(175,135,255)", "rgb(122,180,232)", "rgb(215,119,87)", "rgb(235,95,87)",
        "rgb(245,139,87)", "rgb(250,195,95)", "rgb(145,200,130)", "rgb(130,170,220)",
        "rgb(155,130,200)", "rgb(200,130,180)", "rgb(250,155,147)", "rgb(255,185,137)",
        "rgb(255,225,155)", "rgb(185,230,180)", "rgb(180,205,240)", "rgb(195,180,230)",
        "rgb(230,180,210)",
    ],
    [
        "rgb(135,0,255)", "rgb(208,180,255)", "rgb(135,0,255)", "rgb(255,0,135)", "rgb(215,119,87)",
        "rgb(245,149,117)", "rgb(87,105,247)", "rgb(117,135,255)", "rgb(87,105,247)",
        "rgb(137,155,255)", "rgb(0,102,102)", "rgb(71,130,200)", "rgb(138,138,138)",
        "rgb(183,183,183)", "rgb(0,0,0)", "rgb(255,255,255)", "rgb(102,102,102)",
        "rgb(142,142,142)", "rgb(175,175,175)", "rgb(87,105,247)", "rgb(0,0,255)", "rgb(0,153,153)",
        "rgb(44,122,57)", "rgb(171,43,63)", "rgb(150,108,30)", "rgb(135,0,255)", "rgb(200,158,80)",
        "rgb(105,219,124)", "rgb(255,168,180)", "rgb(199,225,203)", "rgb(253,210,216)",
        "rgb(47,157,68)", "rgb(209,69,75)", "rgb(220,38,38)", "rgb(106,155,204)", "rgb(22,163,74)",
        "rgb(202,138,4)", "rgb(130,125,189)", "rgb(217,119,87)", "rgb(196,102,134)",
        "rgb(8,145,178)", "rgb(106,155,204)", "rgb(251,188,4)", "rgb(215,119,87)", "rgb(0,0,0)",
        "rgb(240, 240, 240)", "rgb(252, 252, 252)", "rgb(245, 245, 245)", "rgb(180, 213, 255)",
        "rgb(250, 245, 250)", "rgb(230, 245, 250)", "rgb(87,105,247)", "rgb(213,218,253)",
        "rgb(255,106,0)", "rgb(255,150,50)", "rgb(135,0,255)", "rgb(37,99,235)", "rgb(215,119,87)",
        "rgb(235,95,87)", "rgb(245,139,87)", "rgb(250,195,95)", "rgb(145,200,130)",
        "rgb(130,170,220)", "rgb(155,130,200)", "rgb(200,130,180)", "rgb(250,155,147)",
        "rgb(255,185,137)", "rgb(255,225,155)", "rgb(185,230,180)", "rgb(180,205,240)",
        "rgb(195,180,230)", "rgb(230,180,210)",
    ],
    [
        "rgb(135,0,255)", "rgb(208,180,255)", "rgb(135,0,255)", "rgb(0,102,204)", "rgb(255,153,51)",
        "rgb(255,183,101)", "rgb(51,102,255)", "rgb(101,152,255)", "rgb(51,102,255)",
        "rgb(101,152,255)", "rgb(51,102,102)", "rgb(71,130,200)", "rgb(138,138,138)",
        "rgb(183,183,183)", "rgb(0,0,0)", "rgb(255,255,255)", "rgb(102,102,102)",
        "rgb(142,142,142)", "rgb(175,175,175)", "rgb(51,102,255)", "rgb(51,102,255)",
        "rgb(0,153,153)", "rgb(0,102,153)", "rgb(204,0,0)", "rgb(255,153,0)", "rgb(135,0,255)",
        "rgb(255,183,50)", "rgb(153,204,255)", "rgb(255,204,204)", "rgb(209,231,253)",
        "rgb(255,233,233)", "rgb(51,102,204)", "rgb(153,51,51)", "rgb(204,0,0)", "rgb(0,102,204)",
        "rgb(0,204,0)", "rgb(255,204,0)", "rgb(128,0,128)", "rgb(255,128,0)", "rgb(255,102,178)",
        "rgb(0,178,178)", "rgb(106,155,204)", "rgb(251,188,4)", "rgb(215,119,87)", "rgb(0,0,0)",
        "rgb(220, 220, 220)", "rgb(232, 232, 232)", "rgb(235, 235, 235)", "rgb(180, 213, 255)",
        "rgb(250, 245, 250)", "rgb(230, 245, 250)", "rgb(51,102,255)", "rgb(204,217,255)",
        "rgb(255,106,0)", "rgb(255,150,50)", "rgb(135,0,255)", "rgb(37,99,235)", "rgb(255,153,51)",
        "rgb(235,95,87)", "rgb(245,139,87)", "rgb(250,195,95)", "rgb(145,200,130)",
        "rgb(130,170,220)", "rgb(155,130,200)", "rgb(200,130,180)", "rgb(250,155,147)",
        "rgb(255,185,137)", "rgb(255,225,155)", "rgb(185,230,180)", "rgb(180,205,240)",
        "rgb(195,180,230)", "rgb(230,180,210)",
    ],
    [
        "rgb(175,135,255)", "rgb(208,180,255)", "rgb(175,135,255)", "rgb(51,153,255)",
        "rgb(255,153,51)", "rgb(255,183,101)", "rgb(153,204,255)", "rgb(183,224,255)",
        "rgb(153,204,255)", "rgb(183,224,255)", "rgb(102,153,153)", "rgb(71,130,200)",
        "rgb(136,136,136)", "rgb(166,166,166)", "rgb(255,255,255)", "rgb(0,0,0)",
        "rgb(153,153,153)", "rgb(193,193,193)", "rgb(80,80,80)", "rgb(153,204,255)",
        "rgb(153,204,255)", "rgb(0,204,204)", "rgb(51,153,255)", "rgb(255,102,102)",
        "rgb(255,204,0)", "rgb(175,135,255)", "rgb(255,234,50)", "rgb(0,68,102)", "rgb(102,0,0)",
        "rgb(62,81,91)", "rgb(62,44,44)", "rgb(0,119,179)", "rgb(179,0,0)", "rgb(255,102,102)",
        "rgb(102,178,255)", "rgb(102,255,102)", "rgb(255,255,102)", "rgb(178,102,255)",
        "rgb(255,178,102)", "rgb(255,153,204)", "rgb(102,204,204)", "rgb(106,155,204)",
        "rgb(251,188,4)", "rgb(215,119,87)", "rgb(0,0,0)", "rgb(55, 55, 55)", "rgb(70, 70, 70)",
        "rgb(38, 38, 38)", "rgb(38, 79, 120)", "rgb(65, 60, 65)", "rgb(55, 65, 70)",
        "rgb(153,204,255)", "rgb(69,92,115)", "rgb(255,120,20)", "rgb(255,165,70)",
        "rgb(175,135,255)", "rgb(122,180,232)", "rgb(255,153,51)", "rgb(235,95,87)",
        "rgb(245,139,87)", "rgb(250,195,95)", "rgb(145,200,130)", "rgb(130,170,220)",
        "rgb(155,130,200)", "rgb(200,130,180)", "rgb(250,155,147)", "rgb(255,185,137)",
        "rgb(255,225,155)", "rgb(185,230,180)", "rgb(180,205,240)", "rgb(195,180,230)",
        "rgb(230,180,210)",
    ],
    [
        "ansi:magenta", "ansi:magentaBright", "ansi:magenta", "ansi:magenta", "ansi:redBright",
        "ansi:yellowBright", "ansi:blue", "ansi:blueBright", "ansi:blue", "ansi:blueBright",
        "ansi:cyan", "ansi:blueBright", "ansi:white", "ansi:whiteBright", "ansi:black",
        "ansi:white", "ansi:blackBright", "ansi:white", "ansi:blackBright", "ansi:blue",
        "ansi:blue", "ansi:cyan", "ansi:green", "ansi:red", "ansi:yellow", "ansi:magenta",
        "ansi:yellowBright", "ansi:green", "ansi:red", "ansi:green", "ansi:red", "ansi:greenBright",
        "ansi:redBright", "ansi:red", "ansi:blue", "ansi:green", "ansi:yellow", "ansi:magenta",
        "ansi:redBright", "ansi:magentaBright", "ansi:cyan", "ansi:blueBright", "ansi:yellow",
        "ansi:redBright", "ansi:black", "ansi:white", "ansi:whiteBright", "ansi:white", "ansi:cyan",
        "ansi:whiteBright", "ansi:white", "ansi:blue", "ansi:white", "ansi:red", "ansi:redBright",
        "ansi:magenta", "ansi:blue", "ansi:redBright", "ansi:red", "ansi:redBright", "ansi:yellow",
        "ansi:green", "ansi:cyan", "ansi:blue", "ansi:magenta", "ansi:redBright", "ansi:yellow",
        "ansi:yellowBright", "ansi:greenBright", "ansi:cyanBright", "ansi:blueBright",
        "ansi:magentaBright",
    ],
    [
        "ansi:magentaBright", "ansi:magentaBright", "ansi:magentaBright", "ansi:magentaBright",
        "ansi:redBright", "ansi:yellowBright", "ansi:blueBright", "ansi:blueBright",
        "ansi:blueBright", "ansi:blueBright", "ansi:cyanBright", "ansi:blue", "ansi:white",
        "ansi:whiteBright", "ansi:whiteBright", "ansi:black", "ansi:white", "ansi:whiteBright",
        "ansi:white", "ansi:blueBright", "ansi:blueBright", "ansi:cyanBright", "ansi:greenBright",
        "ansi:redBright", "ansi:yellowBright", "ansi:magentaBright", "ansi:yellowBright",
        "ansi:green", "ansi:red", "ansi:green", "ansi:red", "ansi:greenBright", "ansi:redBright",
        "ansi:redBright", "ansi:blueBright", "ansi:greenBright", "ansi:yellowBright",
        "ansi:magentaBright", "ansi:redBright", "ansi:magentaBright", "ansi:cyanBright",
        "rgb(106,155,204)", "ansi:yellowBright", "ansi:redBright", "ansi:black", "ansi:blackBright",
        "ansi:black", "ansi:blackBright", "ansi:blue", "ansi:black", "ansi:blackBright",
        "ansi:yellow", "ansi:blackBright", "ansi:redBright", "ansi:redBright", "ansi:magentaBright",
        "ansi:whiteBright", "ansi:redBright", "ansi:red", "ansi:redBright", "ansi:yellow",
        "ansi:green", "ansi:cyan", "ansi:blue", "ansi:magenta", "ansi:redBright", "ansi:yellow",
        "ansi:yellowBright", "ansi:greenBright", "ansi:cyanBright", "ansi:blueBright",
        "ansi:magentaBright",
    ],
];

const ANSI_NAMES: [&str; 16] = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white", "blackBright", "redBright",
    "greenBright", "yellowBright", "blueBright", "magentaBright", "cyanBright", "whiteBright",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    User,
    Plugin(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomTheme {
    pub slug: String,
    pub name: String,
    pub base: &'static str,
    pub overrides: Vec<(String, String)>,
    pub source: Source,
}

impl CustomTheme {
    pub fn setting(&self) -> String {
        setting_for(&self.slug)
    }

    pub fn origin(&self) -> String {
        match &self.source {
            Source::User => "custom".to_string(),
            Source::Plugin(plugin) => format!("from {plugin}"),
        }
    }
}

pub fn setting_for(slug: &str) -> String {
    format!("{PREFIX}{slug}")
}

pub fn slug_of(setting: &str) -> Option<&str> {
    setting.strip_prefix(PREFIX)
}

pub fn base_named(name: &str) -> Option<&'static str> {
    BASES.iter().copied().find(|base| *base == name)
}

pub fn palette(base: &str) -> &'static [&'static str; 72] {
    let index = BASES.iter().position(|candidate| *candidate == base).unwrap_or(0);
    &PALETTES[index]
}

pub fn preset(base: &str, key: &str) -> Option<&'static str> {
    KEYS.iter().position(|candidate| *candidate == key).map(|index| palette(base)[index])
}

fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

fn rgb_channels(value: &str) -> Option<[u16; 3]> {
    let mut rest = value.strip_prefix("rgb(")?;
    let mut channels = [0u16; 3];
    for (index, channel) in channels.iter_mut().enumerate() {
        if let Some(c) = rest.chars().next().filter(|c| js_space(*c)) {
            rest = &rest[c.len_utf8()..];
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if !(1..=3).contains(&digits) {
            return None;
        }
        *channel = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        if index < 2 {
            rest = rest.strip_prefix(',')?;
        }
    }
    if let Some(c) = rest.chars().next().filter(|c| js_space(*c)) {
        rest = &rest[c.len_utf8()..];
    }
    (rest == ")").then_some(channels)
}

fn ansi256_index(value: &str) -> Option<u16> {
    let digits = value.strip_prefix("ansi256(")?.strip_suffix(')')?;
    if !(1..=3).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn hex_channels(value: &str) -> Option<[u16; 3]> {
    let digits = value.strip_prefix('#')?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let nibble = |index: usize| u16::from_str_radix(&digits[index..index + 1], 16).ok();
    match digits.len() {
        6 => Some([
            u16::from_str_radix(&digits[0..2], 16).ok()?,
            u16::from_str_radix(&digits[2..4], 16).ok()?,
            u16::from_str_radix(&digits[4..6], 16).ok()?,
        ]),
        3 => Some([nibble(0)? * 17, nibble(1)? * 17, nibble(2)? * 17]),
        _ => None,
    }
}

pub fn valid_color(value: &str) -> bool {
    rgb_channels(value).is_some()
        || hex_channels(value).is_some()
        || ansi256_index(value).is_some()
        || value.strip_prefix("ansi:").is_some_and(|name| ANSI_NAMES.contains(&name))
}

pub fn color_of(value: &str, truecolor: bool) -> Option<Color> {
    let rgb = |[r, g, b]: [u16; 3]| {
        let (r, g, b) = (r.min(255) as u8, g.min(255) as u8, b.min(255) as u8);
        if truecolor { Color::Rgb(r, g, b) } else { color(r, g, b) }
    };
    if let Some(channels) = rgb_channels(value).or_else(|| hex_channels(value)) {
        return Some(rgb(channels));
    }
    if let Some(index) = ansi256_index(value) {
        return Some(Color::Indexed(index.min(255) as u8));
    }
    value.strip_prefix("ansi:").filter(|name| ANSI_NAMES.contains(name)).map(ansi_color)
}

pub fn apply(theme: &mut Theme, overrides: &[(String, String)], truecolor: bool) {
    const RAINBOW: [&str; 14] = [
        "rainbow_red", "rainbow_orange", "rainbow_yellow", "rainbow_green", "rainbow_blue", "rainbow_indigo",
        "rainbow_violet", "rainbow_red_shimmer", "rainbow_orange_shimmer", "rainbow_yellow_shimmer",
        "rainbow_green_shimmer", "rainbow_blue_shimmer", "rainbow_indigo_shimmer", "rainbow_violet_shimmer",
    ];
    for (key, value) in overrides {
        let Some(c) = color_of(value, truecolor) else { continue };
        theme.tokens.set_raw(key, value);
        match key.as_str() {
            "claude" => theme.accent = c,
            "suggestion" => theme.suggestion = c,
            "claudeShimmer" => theme.shimmer = c,
            "text" => {
                theme.text = c;
                theme.user = c;
            }
            "inactive" => theme.dim = c,
            "permission" => theme.code = c,
            "success" => theme.success = c,
            "error" => {
                theme.error = c;
                theme.mode_dont_ask = c;
            }
            "warning" => {
                theme.warning = c;
                theme.mode_auto = c;
            }
            "promptBorder" => theme.border = c,
            "bashBorder" => theme.mode = c,
            "userMessageBackground" => theme.user_bg = c,
            "clawd_background" => theme.logo_bg = c,
            "clawd_body" => theme.logo_fg = c,
            "subtle" => theme.subtle = c,
            "diffAdded" => theme.diff_added_bg = c,
            "diffRemoved" => theme.diff_removed_bg = c,
            "diffAddedWord" => theme.diff_added_word_bg = c,
            "diffRemovedWord" => theme.diff_removed_word_bg = c,
            "diffAddedDimmed" => theme.diff_added_dimmed_bg = Some(c),
            "diffRemovedDimmed" => theme.diff_removed_dimmed_bg = Some(c),
            "autoAccept" => theme.mode_accept = c,
            "planMode" => theme.mode_plan = c,
            other => {
                if theme.tokens.set(other, c) {
                    continue;
                }
                if let Some(index) = RAINBOW.iter().position(|name| *name == other) {
                    theme.rainbow[index] = c;
                }
            }
        }
    }
}

pub fn parse(slug: &str, text: &str, source: Source) -> Option<CustomTheme> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => {
            warn(&format!("[theme] {slug}.json: invalid JSON"));
            return None;
        }
    };
    let Value::Object(object) = value else { return None };
    let base = object.get("base").and_then(Value::as_str).and_then(base_named).unwrap_or("dark");
    let name = object.get("name").and_then(Value::as_str).unwrap_or(slug).to_string();
    let mut overrides: Vec<(String, String)> = Vec::new();
    if let Some(Value::Object(entries)) = object.get("overrides") {
        for (key, value) in entries {
            let Some(value) = value.as_str() else { continue };
            if KEYS.contains(&key.as_str()) && valid_color(value) {
                overrides.push((key.clone(), value.to_string()));
            }
        }
    }
    Some(CustomTheme { slug: slug.to_string(), name, base, overrides, source })
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

pub fn themes_dir() -> PathBuf {
    crate::config::config_dir().join("themes")
}

fn read_theme(path: &Path, slug: String, source: &Source) -> Option<CustomTheme> {
    let text = match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => return None,
        Ok(meta) if meta.len() > MAX_BYTES => {
            warn(&format!("[theme] {} exceeds 256KB; skipping", path.display()));
            return None;
        }
        Ok(_) => std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) => Err(error),
    };
    match text {
        Ok(text) => parse(&slug, &text, source.clone()),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                warn(&format!("[theme] failed to read {}", path.display()));
            }
            None
        }
    }
}

fn stem(name: &str) -> &str {
    name.strip_suffix(".json").unwrap_or(name)
}

pub fn load_dir(dir: &Path, source: &Source, prefix: &str) -> Vec<CustomTheme> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if dir.is_file() {
                let name = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                return read_theme(dir, format!("{prefix}{}", stem(&name)), source).into_iter().collect();
            }
            if error.kind() != std::io::ErrorKind::NotFound {
                warn(&format!("[theme] readdir {} failed", dir.display()));
            }
            return Vec::new();
        }
    };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
        .into_iter()
        .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "json"))
        .filter_map(|name| read_theme(&dir.join(&name), format!("{prefix}{}", stem(&name)), source))
        .collect()
}

fn plugin_theme_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let folder = root.join("themes");
    if folder.is_dir() {
        paths.push(folder);
    }
    let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(manifest) = manifest {
        let named = manifest
            .get("experimental")
            .and_then(|experimental| experimental.get("themes"))
            .filter(|themes| !themes.is_null())
            .or_else(|| manifest.get("themes"));
        match named {
            Some(Value::String(path)) => paths.push(root.join(path)),
            Some(Value::Array(items)) => paths.extend(items.iter().filter_map(Value::as_str).map(|path| root.join(path))),
            _ => {}
        }
    }
    paths
}

pub fn plugin_themes(plugins: &[(String, PathBuf)]) -> Vec<CustomTheme> {
    let mut themes = Vec::new();
    for (name, root) in plugins {
        let source = Source::Plugin(name.clone());
        for path in plugin_theme_paths(root) {
            themes.extend(load_dir(&path, &source, &format!("{name}:")));
        }
    }
    sort_by_name(&mut themes);
    themes
}

fn sort_by_name(themes: &mut [CustomTheme]) {
    themes.sort_by(|a, b| crate::agent_import::locale_compare(&a.name, &b.name));
}

pub fn save(theme: &CustomTheme) -> std::io::Result<()> {
    save_in(&themes_dir(), theme)
}

fn save_in(dir: &Path, theme: &CustomTheme) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.json", theme.slug));
    let mut overrides = Map::new();
    for (key, value) in &theme.overrides {
        overrides.insert(key.clone(), Value::String(value.clone()));
    }
    let mut object = Map::new();
    object.insert("name".into(), Value::String(theme.name.clone()));
    object.insert("base".into(), Value::String(theme.base.to_string()));
    object.insert("overrides".into(), Value::Object(overrides));
    let text = serde_json::to_string_pretty(&Value::Object(object)).map_err(std::io::Error::other)? + "\n";
    let temp = dir.join(format!(".{}.json.{}", theme.slug, uuid::Uuid::new_v4()));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

pub fn slugify(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::new();
    let mut gap = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push('-');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    if out.is_empty() { "theme".to_string() } else { out }
}

pub fn unique_slug(name: &str, themes: &[CustomTheme]) -> String {
    let slug = slugify(name);
    if !themes.iter().any(|theme| theme.slug == slug) {
        return slug;
    }
    (2..)
        .map(|n| format!("{slug}-{n}"))
        .find(|candidate| !themes.iter().any(|theme| &theme.slug == candidate))
        .unwrap_or(slug)
}

#[derive(Default)]
struct Store {
    user: Option<Vec<CustomTheme>>,
    plugins: Option<Vec<CustomTheme>>,
}

static STORE: Mutex<Store> = Mutex::new(Store { user: None, plugins: None });
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn disabled() -> bool {
    crate::config::safe_mode()
}

fn read_user() -> Vec<CustomTheme> {
    if disabled() {
        return Vec::new();
    }
    let mut themes = load_dir(&themes_dir(), &Source::User, "");
    sort_by_name(&mut themes);
    themes
}

fn read_plugins() -> Vec<CustomTheme> {
    if disabled() {
        return Vec::new();
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let plugins: Vec<(String, PathBuf)> =
        crate::skills::installed_plugins_with_ids(&cwd).into_iter().map(|(name, root, _)| (name, root)).collect();
    plugin_themes(&plugins)
}

fn loaded<T>(read: impl FnOnce(&Store) -> T) -> T {
    let (user, plugins) = {
        let store = STORE.lock();
        (store.user.is_none(), store.plugins.is_none())
    };
    let user = user.then(read_user);
    let plugins = plugins.then(read_plugins);
    let mut store = STORE.lock();
    if let Some(user) = user {
        store.user.get_or_insert(user);
    }
    if let Some(plugins) = plugins {
        store.plugins.get_or_insert(plugins);
    }
    read(&store)
}

pub fn themes() -> Vec<CustomTheme> {
    loaded(|store| store.user.iter().chain(store.plugins.iter()).flatten().cloned().collect())
}

pub fn find(slug: &str) -> Option<CustomTheme> {
    loaded(|store| store.user.iter().chain(store.plugins.iter()).flatten().find(|theme| theme.slug == slug).cloned())
}

pub fn for_setting(setting: &str) -> Option<CustomTheme> {
    find(slug_of(setting)?)
}

pub fn base_of_setting(setting: &str) -> Option<&'static str> {
    slug_of(setting)?;
    Some(for_setting(setting).map_or("dark", |theme| theme.base))
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn reload_user() {
    let themes = read_user();
    let mut store = STORE.lock();
    if store.user.as_ref() != Some(&themes) {
        store.user = Some(themes);
        GENERATION.fetch_add(1, Ordering::SeqCst);
        crate::tui::wake();
    }
}

type Stamp = (bool, u64, Option<SystemTime>);

fn scan(dir: &Path) -> BTreeMap<PathBuf, Stamp> {
    let Ok(entries) = std::fs::read_dir(dir) else { return BTreeMap::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = std::fs::metadata(entry.path()).ok()?;
            Some((entry.path(), (meta.is_dir(), meta.len(), meta.modified().ok())))
        })
        .collect()
}

pub fn watch() {
    static STARTED: Once = Once::new();
    if disabled() {
        return;
    }
    STARTED.call_once(|| {
        let dir = themes_dir();
        let spawned = std::thread::Builder::new().name("theme-watch".into()).spawn(move || {
            // The folder and its entries are watched for changes; the thread
            // looks every `POLL` only while a write settles, or where the
            // file system gives no events.
            let mut waiter = crate::fs_wake::Waiter::new();
            let mut seen = scan(&dir);
            let mut pending: BTreeMap<PathBuf, Instant> = BTreeMap::new();
            // The first look comes after `POLL`, once armed: a change since
            // the first scan shows in it.
            let mut armed = false;
            loop {
                if armed && pending.is_empty() {
                    waiter.wait_until(None);
                } else {
                    waiter.wait(POLL);
                }
                armed = waiter.arm(std::iter::once(dir.as_path()).chain(seen.keys().map(PathBuf::as_path)));
                let now = Instant::now();
                let current = scan(&dir);
                for path in seen.keys().filter(|path| !current.contains_key(*path)) {
                    pending.insert(path.clone(), now);
                }
                for (path, stamp) in &current {
                    if seen.get(path) != Some(stamp) {
                        pending.insert(path.clone(), now);
                    }
                }
                seen = current;
                let before = pending.len();
                pending.retain(|_, since| now.duration_since(*since) < STABLE);
                if pending.len() < before {
                    reload_user();
                }
            }
        });
        if let Err(error) = spawned {
            warn(&format!("[theme] watcher error: {error}"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("claude-theme-test-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn colours_follow_the_reference_pattern() {
        for good in ["rgb(1,2,3)", "rgb( 255, 0,9 )", "rgb(999,0,0)", "#AbCdEf", "#abc", "ansi256(7)", "ansi256(255)", "ansi:redBright", "ansi:white"] {
            assert!(valid_color(good), "{good}");
        }
        for bad in ["rgb(1,2)", "rgb(  1,2,3)", "rgb(1,2,3) ", "rgb(1234,0,0)", "#abcd", "#ggg", "ansi256()", "ansi256(1000)", "ansi:purple", "red", "", "RGB(1,2,3)"] {
            assert!(!valid_color(bad), "{bad}");
        }
        assert_eq!(color_of("#abc", true), Some(Color::Rgb(0xaa, 0xbb, 0xcc)));
        assert_eq!(color_of("rgb(300, 0, 7)", true), Some(Color::Rgb(255, 0, 7)));
        assert_eq!(color_of("ansi256(42)", false), Some(Color::Indexed(42)));
        assert_eq!(color_of("ansi:blueBright", true), Some(Color::LightBlue));
        assert_eq!(color_of("rgb(255,255,255)", false), Some(Color::Indexed(231)));
        assert_eq!(color_of("nope", true), None);
    }

    #[test]
    fn a_file_keeps_only_tokens_of_its_base_with_valid_colours() {
        let theme = parse(
            "ocean",
            "\u{feff}{\"name\":\"Ocean\",\"base\":\"light-ansi\",\"overrides\":{\"claude\":\"#123456\",\"nope\":\"#123456\",\"text\":\"blue\",\"error\":7,\"rainbow_red\":\"ansi:cyan\"}}",
            Source::User,
        )
        .unwrap();
        assert_eq!(theme.name, "Ocean");
        assert_eq!(theme.base, "light-ansi");
        assert_eq!(
            theme.overrides,
            vec![("claude".to_string(), "#123456".to_string()), ("rainbow_red".to_string(), "ansi:cyan".to_string())]
        );
    }

    #[test]
    fn missing_or_unknown_fields_fall_back() {
        let theme = parse("plain", "{\"base\":\"auto\",\"name\":3,\"overrides\":[\"x\"]}", Source::User).unwrap();
        assert_eq!((theme.name.as_str(), theme.base), ("plain", "dark"));
        assert!(theme.overrides.is_empty());
        assert!(parse("bad", "{nope", Source::User).is_none());
        assert!(parse("list", "[1,2]", Source::User).is_none());
        assert!(parse("null", "null", Source::User).is_none());
    }

    #[test]
    fn overrides_reach_the_fields_drawn_with_their_token() {
        let mut theme = Theme::for_name("light");
        let before = theme.suggestion;
        apply(
            &mut theme,
            &[
                ("claude".into(), "rgb(1,2,3)".into()),
                ("warning".into(), "#ff0000".into()),
                ("rainbow_violet_shimmer".into(), "ansi256(9)".into()),
                ("ide".into(), "#00ff00".into()),
            ],
            true,
        );
        assert_eq!(theme.accent, Color::Rgb(1, 2, 3));
        assert_eq!(theme.warning, Color::Rgb(255, 0, 0));
        assert_eq!(theme.mode_auto, Color::Rgb(255, 0, 0));
        assert_eq!(theme.rainbow[13], Color::Indexed(9));
        assert_eq!(theme.suggestion, before);
    }

    #[test]
    fn presets_come_from_the_base_table() {
        assert_eq!(preset("dark", "claude"), Some("rgb(215,119,87)"));
        assert_eq!(preset("dark-ansi", "claude"), Some("ansi:redBright"));
        assert_eq!(preset("light-daltonized", "bashBorder"), Some("rgb(0,102,204)"));
        assert_eq!(preset("unknown", "text"), Some("rgb(255,255,255)"));
        assert_eq!(preset("dark", "nope"), None);
        for table in PALETTES {
            assert!(table.iter().all(|value| valid_color(value)));
        }
    }

    #[test]
    fn slugs_are_lower_case_runs_numbered_past_taken_ones() {
        assert_eq!(slugify("  My Theme!! v2 "), "my-theme-v2");
        assert_eq!(slugify("Été"), "t");
        assert_eq!(slugify("***"), "theme");
        let taken = |slug: &str| CustomTheme { slug: slug.into(), name: slug.into(), base: "dark", overrides: Vec::new(), source: Source::User };
        let themes = vec![taken("ocean"), taken("ocean-2")];
        assert_eq!(unique_slug("Ocean", &themes), "ocean-3");
        assert_eq!(unique_slug("Forest", &themes), "forest");
    }

    #[test]
    fn a_folder_loads_json_files_and_a_file_path_loads_itself() {
        let dir = temp_dir("folder");
        std::fs::write(dir.join("b.json"), "{\"name\":\"Beta\"}").unwrap();
        std::fs::write(dir.join("a.json"), "{\"name\":\"Alpha\",\"base\":\"light\"}").unwrap();
        std::fs::write(dir.join("notes.txt"), "{}").unwrap();
        std::fs::write(dir.join("big.json"), vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        std::fs::create_dir(dir.join("nested.json")).unwrap();
        let themes = load_dir(&dir, &Source::User, "");
        let slugs: Vec<&str> = themes.iter().map(|theme| theme.slug.as_str()).collect();
        assert_eq!(slugs, ["a", "b"]);
        let single = load_dir(&dir.join("a.json"), &Source::Plugin("kit".into()), "kit:");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].slug, "kit:a");
        assert!(load_dir(&dir.join("missing"), &Source::User, "").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plugin_themes_are_prefixed_named_and_sorted() {
        let root = temp_dir("plugins");
        let one = root.join("one");
        std::fs::create_dir_all(one.join("themes")).unwrap();
        std::fs::write(one.join("themes/sea.json"), "{\"name\":\"Sea\"}").unwrap();
        std::fs::create_dir_all(one.join("extra")).unwrap();
        std::fs::write(one.join("extra/dusk.json"), "{\"name\":\"dusk\"}").unwrap();
        std::fs::create_dir_all(one.join(".claude-plugin")).unwrap();
        std::fs::write(one.join(".claude-plugin/plugin.json"), "{\"name\":\"one\",\"themes\":\"./extra\"}").unwrap();
        let two = root.join("two");
        std::fs::create_dir_all(two.join(".claude-plugin")).unwrap();
        std::fs::write(two.join("solo.json"), "{\"name\":\"Amber\"}").unwrap();
        std::fs::write(two.join(".claude-plugin/plugin.json"), "{\"experimental\":{\"themes\":[\"./solo.json\"]},\"themes\":\"./none\"}").unwrap();
        let themes = plugin_themes(&[("one".into(), one), ("two".into(), two)]);
        let rows: Vec<(String, String, String)> =
            themes.iter().map(|theme| (theme.slug.clone(), theme.name.clone(), theme.origin())).collect();
        assert_eq!(
            rows,
            vec![
                ("two:solo".to_string(), "Amber".to_string(), "from two".to_string()),
                ("one:dusk".to_string(), "dusk".to_string(), "from one".to_string()),
                ("one:sea".to_string(), "Sea".to_string(), "from one".to_string()),
            ]
        );
        assert_eq!(themes[0].setting(), "custom:two:solo");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saved_files_read_back_in_the_reference_layout() {
        let dir = temp_dir("save");
        let theme = CustomTheme {
            slug: "my-theme".into(),
            name: "My Theme".into(),
            base: "light",
            overrides: vec![("text".into(), "#000000".into()), ("claude".into(), "ansi:red".into())],
            source: Source::User,
        };
        save_in(&dir.join("themes"), &theme).unwrap();
        let text = std::fs::read_to_string(dir.join("themes/my-theme.json")).unwrap();
        assert_eq!(std::fs::read_dir(dir.join("themes")).unwrap().count(), 1, "no temporary file is left");
        assert_eq!(
            text,
            "{\n  \"name\": \"My Theme\",\n  \"base\": \"light\",\n  \"overrides\": {\n    \"text\": \"#000000\",\n    \"claude\": \"ansi:red\"\n  }\n}\n"
        );
        assert_eq!(parse("my-theme", &text, Source::User), Some(theme));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
