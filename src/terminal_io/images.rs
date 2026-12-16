use crate::util::string_enum;
use base64::Engine;
use std::time::Duration;

use super::{coerce_version, BEL, ESC, ST};

pub const DIACRITICS: [u32; 297] = [
    0x305, 0x30D, 0x30E, 0x310, 0x312, 0x33D, 0x33E, 0x33F, 0x346, 0x34A, 0x34B, 0x34C, 0x350, 0x351, 0x352, 0x357,
    0x35B, 0x363, 0x364, 0x365, 0x366, 0x367, 0x368, 0x369, 0x36A, 0x36B, 0x36C, 0x36D, 0x36E, 0x36F, 0x483, 0x484,
    0x485, 0x486, 0x487, 0x592, 0x593, 0x594, 0x595, 0x597, 0x598, 0x599, 0x59C, 0x59D, 0x59E, 0x59F, 0x5A0, 0x5A1,
    0x5A8, 0x5A9, 0x5AB, 0x5AC, 0x5AF, 0x5C4, 0x610, 0x611, 0x612, 0x613, 0x614, 0x615, 0x616, 0x617, 0x657, 0x658,
    0x659, 0x65A, 0x65B, 0x65D, 0x65E, 0x6D6, 0x6D7, 0x6D8, 0x6D9, 0x6DA, 0x6DB, 0x6DC, 0x6DF, 0x6E0, 0x6E1, 0x6E2,
    0x6E4, 0x6E7, 0x6E8, 0x6EB, 0x6EC, 0x730, 0x732, 0x733, 0x735, 0x736, 0x73A, 0x73D, 0x73F, 0x740, 0x741, 0x743,
    0x745, 0x747, 0x749, 0x74A, 0x7EB, 0x7EC, 0x7ED, 0x7EE, 0x7EF, 0x7F0, 0x7F1, 0x7F3, 0x816, 0x817, 0x818, 0x819,
    0x81B, 0x81C, 0x81D, 0x81E, 0x81F, 0x820, 0x821, 0x822, 0x823, 0x825, 0x826, 0x827, 0x829, 0x82A, 0x82B, 0x82C,
    0x82D, 0x951, 0x953, 0x954, 0xF82, 0xF83, 0xF86, 0xF87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71, 0x1B72, 0x1B73, 0x1CD0, 0x1CD1,
    0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4, 0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1,
    0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5, 0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1, 0x20E7,
    0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2, 0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA,
    0x2DEB, 0x2DEC, 0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1, 0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5,
    0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED, 0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7,
    0xAAB8, 0xAABE, 0xAABF, 0xAAC1, 0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186, 0x1D187,
    0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];

fn mark(index: usize) -> char {
    char::from_u32(DIACRITICS[index]).unwrap_or('\u{305}')
}

const KITTY_APC: &str = "\x1b_G";
const KITTY_CHUNK: usize = 4096;
pub const KITTY_PLACEHOLDER: char = '\u{10EEEE}';
const MAX_ID: u64 = 4_294_967_295;
const MAX_PIXELS: u64 = 10_000;
const MAX_NAME_BYTES: usize = KITTY_CHUNK / 4 * 3;
pub const QUERY_ID: u64 = 31;

const KITTY_RANGE: &str = "kitty graphics: an id, cell count or pixel size must be a positive integer within its range";
const KITTY_BASE64: &str = "kitty graphics: payload must be standard base64 (A-Z a-z 0-9 + / =)";
const KITTY_NAME: &str = "kitty graphics: a file path or shared-memory name must be a non-empty string of at most 3072 bytes, no NUL";

fn within(value: u64, max: u64, error: &'static str) -> Result<(), &'static str> {
    if value >= 1 && value <= max { Ok(()) } else { Err(error) }
}

fn is_base64(text: &str) -> bool {
    let body = text.trim_end_matches('=');
    text.len() - body.len() <= 2 && body.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

fn utf8_base64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

fn apc(control: &str, payload: Option<&str>) -> String {
    match payload {
        Some(payload) => format!("{KITTY_APC}{control};{payload}{ST}"),
        None => format!("{KITTY_APC}{control}{ST}"),
    }
}

fn id_color(id: u64) -> Result<String, &'static str> {
    within(id, MAX_ID, KITTY_RANGE)?;
    Ok(if id < 256 {
        format!("\x1b[38;5;{id}m")
    } else {
        format!("\x1b[38;2;{};{};{}m", id >> 16 & 255, id >> 8 & 255, id & 255)
    })
}

pub fn kitty_placeholder(id: u64, columns: usize, rows: usize) -> Result<String, &'static str> {
    within(columns as u64, DIACRITICS.len() as u64, KITTY_RANGE)?;
    within(rows as u64, DIACRITICS.len() as u64, KITTY_RANGE)?;
    let color = id_color(id)?;
    Ok((0..rows)
        .map(|row| {
            let cells: String = (0..columns).map(|column| format!("{KITTY_PLACEHOLDER}{}{}", mark(row), mark(column))).collect();
            format!("{color}{cells}\x1b[39m")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

pub enum KittyPixels<'a> {
    Png { base64: &'a str },
    Rgba { base64: &'a str, width: u64, height: u64 },
    Rgb { base64: &'a str, width: u64, height: u64 },
    Named { format: &'static str, shared_memory: bool, name: &'a str, width: u64, height: u64 },
}

pub fn kitty_transmit(id: u64, pixels: &KittyPixels<'_>, columns: usize, rows: usize) -> Result<String, &'static str> {
    within(id, MAX_ID, KITTY_RANGE)?;
    within(columns as u64, DIACRITICS.len() as u64, KITTY_RANGE)?;
    within(rows as u64, DIACRITICS.len() as u64, KITTY_RANGE)?;
    let format = |format: &str, width: u64, height: u64| -> Result<String, &'static str> {
        let code = match format {
            "png" => "f=100",
            "rgba" => "f=32",
            _ => "f=24",
        };
        if format == "png" {
            return Ok(code.to_string());
        }
        within(width, MAX_PIXELS, KITTY_RANGE)?;
        within(height, MAX_PIXELS, KITTY_RANGE)?;
        Ok(format!("{code},s={width},v={height}"))
    };
    let place = format!("i={id},c={columns},r={rows}");
    let (spec, base64) = match pixels {
        KittyPixels::Named { format: kind, shared_memory, name, width, height } => {
            let spec = format(kind, *width, *height)?;
            if name.is_empty() || name.contains('\0') || name.len() > MAX_NAME_BYTES {
                return Err(KITTY_NAME);
            }
            let medium = if *shared_memory { "t=s" } else { "t=f" };
            return Ok(apc(&format!("a=T,U=1,q=1,{spec},{medium},{place}"), Some(&utf8_base64(name))));
        }
        KittyPixels::Png { base64 } => (format("png", 0, 0)?, *base64),
        KittyPixels::Rgba { base64, width, height } => (format("rgba", *width, *height)?, *base64),
        KittyPixels::Rgb { base64, width, height } => (format("rgb", *width, *height)?, *base64),
    };
    if !is_base64(base64) {
        return Err(KITTY_BASE64);
    }
    let head = format!("a=T,U=1,q=2,{spec},{place}");
    if base64.len() <= KITTY_CHUNK {
        return Ok(apc(&head, Some(base64)));
    }
    let mut out = String::new();
    for start in (0..base64.len()).step_by(KITTY_CHUNK) {
        let more = if start + KITTY_CHUNK >= base64.len() { "m=0" } else { "m=1" };
        let control = if start == 0 { format!("{head},{more}") } else { format!("{more},q=2") };
        out.push_str(&apc(&control, Some(&base64[start..(start + KITTY_CHUNK).min(base64.len())])));
    }
    Ok(out)
}

pub fn kitty_delete(id: u64) -> Result<String, &'static str> {
    within(id, MAX_ID, KITTY_RANGE)?;
    Ok(apc(&format!("a=d,d=I,i={id},q=2"), None))
}

pub fn kitty_query(id: u64) -> Result<String, &'static str> {
    within(id, MAX_ID, KITTY_RANGE)?;
    Ok(apc(&format!("i={id},s=1,v=1,a=q,t=d,f=24"), Some("AAAA")))
}

pub fn kitty_file_query(id: u64, path: &str) -> Result<String, &'static str> {
    within(id, MAX_ID, KITTY_RANGE)?;
    if path.is_empty() || path.contains('\0') || path.len() > MAX_NAME_BYTES {
        return Err(KITTY_NAME);
    }
    Ok(apc(&format!("i={id},s=1,v=1,a=q,t=f,f=32"), Some(&utf8_base64(path))))
}

pub fn kitty_graphics_terminal(name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    if let Some(rest) = name.strip_prefix("kitty(") {
        return coerce_version(rest).is_some_and(|version| version >= (0, 28, 0));
    }
    ["kitty", "ghostty"].iter().any(|terminal| name == *terminal || name.starts_with(&format!("{terminal} ")))
}

pub fn iterm_images_terminal(name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    let Some(rest) = name.strip_prefix("iTerm2") else { return false };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    coerce_version(rest.trim()).is_some_and(|version| version >= (3, 5, 0))
}

const ITERM_FILE: &str = "\x1b]1337;File=";
const ITERM_MAX_ID: u64 = 16_777_216;
const ITERM_PLACEHOLDER: char = '\u{2800}';

const ITERM_RANGE: &str = "iTerm2 image: an id, cell count or size must be a positive integer within its range";
const ITERM_BASE64: &str = "iTerm2 image: payload must be standard base64 (A-Z a-z 0-9 + / =)";
const ITERM_EMPTY: &str = "iTerm2 image: the payload is empty";
const TMUX_SHAPE: &str = "tmux passthrough: expected exactly one iTerm2 File= sequence ending in BEL";

fn iterm_cell(id: u64, row: usize, column: usize) -> String {
    let base = DIACRITICS.len() as u64;
    let digit = |value: u64| mark(value as usize);
    format!(
        "{ITERM_PLACEHOLDER}{}{}{}{}{}",
        mark(row),
        mark(column),
        digit(id / (base * base)),
        digit(id / base % base),
        digit(id % base),
    )
}

pub fn iterm_placeholder(id: u64, columns: usize, rows: usize) -> Result<String, &'static str> {
    within(id, ITERM_MAX_ID - 1, ITERM_RANGE)?;
    within(columns as u64, DIACRITICS.len() as u64, ITERM_RANGE)?;
    within(rows as u64, DIACRITICS.len() as u64, ITERM_RANGE)?;
    Ok((0..rows).map(|row| (0..columns).map(|column| iterm_cell(id, row, column)).collect::<String>()).collect::<Vec<_>>().join("\n"))
}

pub fn iterm_image(png_base64: &str, columns: usize, rows: usize) -> Result<String, &'static str> {
    within(columns as u64, DIACRITICS.len() as u64, ITERM_RANGE)?;
    within(rows as u64, DIACRITICS.len() as u64, ITERM_RANGE)?;
    if !is_base64(png_base64) {
        return Err(ITERM_BASE64);
    }
    if png_base64.is_empty() {
        return Err(ITERM_EMPTY);
    }
    let padding = if png_base64.ends_with("==") { 2 } else if png_base64.ends_with('=') { 1 } else { 0 };
    let size = png_base64.len() as f64 / 4.0 * 3.0 - padding as f64;
    let args = format!("inline=1;size={size};width={columns};height={rows};preserveAspectRatio=1;doNotMoveCursor=1");
    Ok(format!("{ITERM_FILE}{args}:{png_base64}{BEL}"))
}

const TMUX_LIMIT: usize = 262_144;
const TMUX_PART_ROOM: usize = 64;

fn tmux_weight(text: &str) -> usize {
    super::js_len(text) + text.matches('\x1b').count()
}

fn tmux_wrap(text: &str) -> String {
    format!("{ESC}Ptmux;{}{ST}", text.replace('\x1b', "\x1b\x1b"))
}

pub fn tmux_passthrough_stream(text: &str) -> String {
    let mut out = String::new();
    let mut batch = String::new();
    let mut weight = 0;
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let kind = rest.strip_prefix('\x1b').and_then(|after| after.chars().next());
        let end = match kind {
            Some('_' | 'P') => rest[2..].find(ST).map_or(rest.len(), |found| 2 + found + ST.len()),
            Some(']') => {
                let bel = rest[2..].find(BEL).map(|found| 2 + found);
                let st = rest[2..].find(ST).map(|found| 2 + found);
                match (bel, st) {
                    (Some(bel), Some(st)) if bel < st => bel + BEL.len(),
                    (Some(bel), None) => bel + BEL.len(),
                    (_, Some(st)) => st + ST.len(),
                    (None, None) => rest.len(),
                }
            }
            _ => {
                let first = rest.chars().next().map_or(1, char::len_utf8);
                rest[first..].find('\x1b').map_or(rest.len(), |found| first + found)
            }
        };
        let piece = &rest[..end];
        let piece_weight = tmux_weight(piece);
        if !batch.is_empty() && weight + piece_weight > TMUX_LIMIT {
            out.push_str(&tmux_wrap(&batch));
            batch.clear();
            weight = 0;
        }
        batch.push_str(piece);
        weight += piece_weight;
        at += end;
    }
    if batch.is_empty() { out } else { out + &tmux_wrap(&batch) }
}

pub fn iterm_through_tmux(sequence: &str, row: u32, column: u32) -> Result<String, &'static str> {
    let colon = sequence.get(ITERM_FILE.len()..).and_then(|rest| rest.find(':')).map(|found| ITERM_FILE.len() + found);
    let well_formed = sequence.starts_with(ITERM_FILE)
        && sequence.ends_with(BEL)
        && !sequence[1..].contains('\x1b')
        && sequence.find(BEL) == Some(sequence.len() - BEL.len());
    let (true, Some(colon)) = (well_formed, colon) else { return Err(TMUX_SHAPE) };
    let position = format!("\x1b[{row};{column}H");
    let whole = format!("\x1b7{position}{sequence}\x1b8");
    if tmux_weight(&whole) <= TMUX_LIMIT {
        return Ok(tmux_wrap(&whole));
    }
    let args = &sequence[ITERM_FILE.len()..colon];
    let payload = &sequence[colon + 1..sequence.len() - BEL.len()];
    let step = TMUX_LIMIT - TMUX_PART_ROOM;
    let mut out = tmux_wrap(&format!("{ESC}]1337;MultipartFile={args}{BEL}"));
    for start in (0..payload.len()).step_by(step) {
        out.push_str(&tmux_wrap(&format!("{ESC}]1337;FilePart={}{BEL}", &payload[start..(start + step).min(payload.len())])));
    }
    out.push_str(&tmux_wrap(&format!("\x1b7{position}{ESC}]1337;FileEnd{BEL}\x1b8")));
    Ok(out)
}

pub const TMUX_NEEDS_PASSTHROUGH: &str = "images inside tmux need tmux 3.3 or later with allow-passthrough and focus-events on: run `tmux set -g allow-passthrough on` and `tmux set -g focus-events on`, detach and attach tmux again, then restart Claude Code";
pub const TMUX_TOO_OLD: &str = "images inside tmux need tmux 3.3 or later, with kitty 0.28 or later, Ghostty, or iTerm2 3.5 or later as the terminal outside it: update tmux, then end every tmux session so the new version runs (`tmux kill-server` ends them all, and Claude Code with them), start tmux again, run `tmux set -g allow-passthrough on` and `tmux set -g focus-events on`, detach and attach again, then start Claude Code";
pub const TMUX_WRONG_OUTER: &str = "images inside tmux need kitty 0.28 or later, Ghostty, or iTerm2 3.5 or later as the terminal outside tmux: attach tmux from one of those, run `tmux set -g allow-passthrough on` and `tmux set -g focus-events on`, detach and attach again, then restart Claude Code";
pub const TMUX_UNKNOWN_OUTER: &str = "tmux does not know which terminal is outside it, so Claude Code draws no images here: attach tmux from kitty 0.28 or later, Ghostty, or iTerm2 3.5 or later, run `tmux set -g allow-passthrough on` and `tmux set -g focus-events on`, detach and attach again, then restart Claude Code";
pub const TMUX_NO_REPLY: &str = "tmux did not say whether it passes images through; restart Claude Code to ask again";
pub const TERMINAL_NO_VERSION: &str = "the terminal did not answer Claude Code's version query, so tmux was not asked whether it passes images through; restart Claude Code to ask again";
pub const TMUX_NO_PANE: &str = "TMUX_PANE is not set (as in a tmux popup), so Claude Code cannot ask tmux about this pane; run Claude Code in a tmux pane to draw images";
pub const TMUX_NOT_TMUX: &str = "TMUX is set, but the terminal did not answer as tmux; if this is not a tmux pane, unset TMUX and restart Claude Code";

const PANE_FORMAT: &str = "#{client_termtype}\t#{allow-passthrough}\t#{focus-events}\t#{pane_top}\t#{pane_left}\t#{status}\t#{status-position}\t#{window_bigger}";

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Passthrough {
        Off = "off",
        On = "on",
        All = "all",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxPane {
    pub termtype: String,
    pub passthrough: Passthrough,
    pub has_focus_events: bool,
    pub is_placed: bool,
    pub top: u64,
    pub left: u64,
    pub has_passthrough_option: bool,
}

pub fn parse_pane(stdout: &str) -> Option<TmuxPane> {
    let line = stdout.strip_suffix('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).unwrap_or(stdout);
    let fields: Vec<&str> = line.split('\t').collect();
    if fields.len() != 8 {
        return None;
    }
    let numeric = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let (termtype, allow, focus, top, left, status, position, bigger) =
        (fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], fields[6], fields[7]);
    if !numeric(top) || !numeric(left) {
        return None;
    }
    let status_rows = if status == "on" {
        1
    } else if status.len() == 1 && ('2'..='5').contains(&status.chars().next()?) {
        status.parse().ok()?
    } else {
        0
    };
    let offset = if position == "top" { status_rows } else { 0 };
    Some(TmuxPane {
        termtype: termtype.to_string(),
        passthrough: match allow {
            "on" | "1" => Passthrough::On,
            "all" => Passthrough::All,
            _ => Passthrough::Off,
        },
        has_focus_events: focus == "1",
        is_placed: bigger != "1",
        top: top.parse::<u64>().ok()? + offset,
        left: left.parse().ok()?,
        has_passthrough_option: !allow.is_empty(),
    })
}

pub fn probe_pane() -> Option<TmuxPane> {
    let pane = super::env("TMUX_PANE");
    let mut args = vec!["display-message", "-p"];
    if let Some(pane) = pane.as_deref() {
        args.extend(["-t", pane]);
    }
    args.push(PANE_FORMAT);
    let ran = super::run("tmux", &args, None, Duration::from_millis(1000));
    if ran.code == 0 { parse_pane(&ran.stdout) } else { None }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub value: bool,
    pub source: String,
}

pub fn tmux_verdict(pane: Option<&TmuxPane>, version_name: Option<&str>, has_pane: bool) -> (Verdict, Verdict) {
    let is_tmux = version_name.is_some_and(|name| name.starts_with("tmux "));
    let outer = pane.map(|pane| pane.termtype.as_str()).filter(|termtype| !termtype.is_empty());
    let kitty = kitty_graphics_terminal(outer);
    let iterm = !kitty && iterm_images_terminal(outer);
    let blocked = !is_tmux
        || !has_pane
        || pane.is_none_or(|pane| pane.passthrough == Passthrough::Off || !pane.has_focus_events);
    if blocked {
        let source = if version_name.is_none() {
            TERMINAL_NO_VERSION.to_string()
        } else if !is_tmux {
            TMUX_NOT_TMUX.to_string()
        } else if !has_pane {
            TMUX_NO_PANE.to_string()
        } else {
            match pane {
                None => TMUX_NO_REPLY.to_string(),
                Some(pane) if !pane.has_passthrough_option => TMUX_TOO_OLD.to_string(),
                Some(_) if kitty || iterm => TMUX_NEEDS_PASSTHROUGH.to_string(),
                Some(_) => match outer {
                    None => TMUX_UNKNOWN_OUTER.to_string(),
                    Some(outer) => format!("{TMUX_WRONG_OUTER}; tmux says it is {outer}"),
                },
            }
        };
        let verdict = Verdict { value: false, source };
        return (verdict.clone(), verdict);
    }
    let Some(pane) = pane else { unreachable!("an unblocked pane was answered") };
    let base = match outer {
        None => format!("tmux passthrough {}, but tmux does not know which terminal is outside", pane.passthrough.as_str()),
        Some(outer) => format!("tmux passthrough {}, outer terminal {outer}", pane.passthrough.as_str()),
    };
    let iterm_problem = if !iterm {
        None
    } else if pane.passthrough == Passthrough::All {
        Some("iTerm2 pictures need `tmux set -g allow-passthrough on`, not `all`; then restart Claude Code")
    } else if !pane.is_placed {
        Some("the tmux window is bigger than this terminal, so Claude Code cannot tell where on screen to draw iTerm2 pictures; make the window fit, then restart Claude Code")
    } else {
        None
    };
    (
        Verdict { value: kitty, source: base.clone() },
        Verdict {
            value: iterm && iterm_problem.is_none(),
            source: match iterm_problem {
                None => base,
                Some(problem) => format!("{base}: {problem}"),
            },
        },
    )
}

pub const PANE_ANSWER_FRESH: Duration = Duration::from_millis(1500);

pub fn pane_answer_fresh(asked: bool, answered_at_ms: Option<f64>, now_ms: f64) -> bool {
    !asked || answered_at_ms.is_some_and(|at| now_ms >= at && now_ms - at <= PANE_ANSWER_FRESH.as_millis() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_transmissions_chunk_and_place() {
        assert_eq!(kitty_delete(7).unwrap(), "\x1b_Ga=d,d=I,i=7,q=2\x1b\\");
        assert_eq!(kitty_query(QUERY_ID).unwrap(), "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        let small = kitty_transmit(5, &KittyPixels::Png { base64: "QUJD" }, 2, 1).unwrap();
        assert_eq!(small, "\x1b_Ga=T,U=1,q=2,f=100,i=5,c=2,r=1;QUJD\x1b\\");
        let big = "A".repeat(4097);
        let chunked = kitty_transmit(5, &KittyPixels::Rgb { base64: &big, width: 3, height: 4 }, 1, 1).unwrap();
        assert!(chunked.starts_with("\x1b_Ga=T,U=1,q=2,f=24,s=3,v=4,i=5,c=1,r=1,m=1;"));
        assert!(chunked.ends_with("\x1b_Gm=0,q=2;A\x1b\\"));
        assert_eq!(kitty_transmit(0, &KittyPixels::Png { base64: "" }, 1, 1), Err(KITTY_RANGE));
        assert_eq!(kitty_transmit(1, &KittyPixels::Png { base64: "a$" }, 1, 1), Err(KITTY_BASE64));
        assert_eq!(kitty_placeholder(300, 1, 2).unwrap(), "\x1b[38;2;0;1;44m\u{10EEEE}\u{305}\u{305}\x1b[39m\n\x1b[38;2;0;1;44m\u{10EEEE}\u{30D}\u{305}\x1b[39m");
    }

    #[test]
    fn iterm_images_and_tmux_parts() {
        let image = iterm_image("QUJD", 2, 1).unwrap();
        assert_eq!(image, "\x1b]1337;File=inline=1;size=3;width=2;height=1;preserveAspectRatio=1;doNotMoveCursor=1:QUJD\x07");
        assert_eq!(iterm_through_tmux(&image, 3, 4).unwrap(), format!("\x1bPtmux;\x1b\x1b7\x1b\x1b[3;4H\x1b\x1b]1337;File=inline=1;size=3;width=2;height=1;preserveAspectRatio=1;doNotMoveCursor=1:QUJD\x07\x1b\x1b8\x1b\\"));
        assert_eq!(iterm_image("", 1, 1), Err(ITERM_EMPTY));
        assert!(iterm_images_terminal(Some("iTerm2 3.5.1")) && !iterm_images_terminal(Some("iTerm2 3.4")));
        assert!(kitty_graphics_terminal(Some("kitty(0.28.1)")) && !kitty_graphics_terminal(Some("kitty(0.27.0)")));
    }

    #[test]
    fn tmux_panes_explain_themselves() {
        let pane = parse_pane("ghostty\ton\t1\t0\t5\ton\ttop\t0\n").unwrap();
        assert_eq!(pane.top, 1);
        let (kitty, iterm) = tmux_verdict(Some(&pane), Some("tmux 3.4"), true);
        assert!(kitty.value && !iterm.value);
        let terminfo = parse_pane("xterm-ghostty\ton\t1\t0\t5\ton\ttop\t0\n").unwrap();
        assert!(!tmux_verdict(Some(&terminfo), Some("tmux 3.4"), true).0.value);
        let old = parse_pane("\t\t0\t0\t0\toff\tbottom\t0").unwrap();
        assert_eq!(tmux_verdict(Some(&old), Some("tmux 3.2a"), true).0.source, TMUX_TOO_OLD);
        assert_eq!(tmux_verdict(None, None, true).0.source, TERMINAL_NO_VERSION);
        let wrong = parse_pane("xterm-256color\toff\t1\t0\t0\ton\tbottom\t0").unwrap();
        assert_eq!(tmux_verdict(Some(&wrong), Some("tmux 3.4"), true).0.source, format!("{TMUX_WRONG_OUTER}; tmux says it is xterm-256color"));
    }
}
