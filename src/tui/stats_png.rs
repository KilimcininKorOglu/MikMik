use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use std::collections::HashMap;
use std::io::Read;

const CELL_W: usize = 24;
const CELL_H: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

const FOREGROUND: Rgb = rgb(229, 229, 229);
pub(crate) const BACKGROUND: Rgb = rgb(30, 30, 30);

fn sgr_color(code: u32) -> Rgb {
    match code {
        30 => rgb(0, 0, 0),
        31 => rgb(205, 49, 49),
        32 => rgb(13, 188, 121),
        33 => rgb(229, 229, 16),
        34 => rgb(36, 114, 200),
        35 => rgb(188, 63, 188),
        36 => rgb(17, 168, 205),
        37 => rgb(229, 229, 229),
        90 => rgb(102, 102, 102),
        91 => rgb(241, 76, 76),
        92 => rgb(35, 209, 139),
        93 => rgb(245, 245, 67),
        94 => rgb(59, 142, 234),
        95 => rgb(214, 112, 214),
        96 => rgb(41, 184, 219),
        97 => rgb(255, 255, 255),
        _ => FOREGROUND,
    }
}

fn palette(index: u32) -> Rgb {
    const BASIC: [Rgb; 16] = [
        rgb(0, 0, 0),
        rgb(128, 0, 0),
        rgb(0, 128, 0),
        rgb(128, 128, 0),
        rgb(0, 0, 128),
        rgb(128, 0, 128),
        rgb(0, 128, 128),
        rgb(192, 192, 192),
        rgb(128, 128, 128),
        rgb(255, 0, 0),
        rgb(0, 255, 0),
        rgb(255, 255, 0),
        rgb(0, 0, 255),
        rgb(255, 0, 255),
        rgb(0, 255, 255),
        rgb(255, 255, 255),
    ];
    if index < 16 {
        return BASIC[index as usize];
    }
    if index < 232 {
        let cube = index - 16;
        let level = |step: u32| if step == 0 { 0 } else { (55 + step * 40) as u8 };
        return rgb(level(cube / 36), level(cube % 36 / 6), level(cube % 6));
    }
    let grey = ((index - 232) * 10 + 8) as u8;
    rgb(grey, grey, grey)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Segment {
    pub text: String,
    pub color: Rgb,
    pub bold: bool,
}

fn sgr_number(part: &str) -> Option<u32> {
    let part = part.trim();
    if part.is_empty() {
        return Some(0);
    }
    part.parse::<u32>().ok()
}

pub(crate) fn parse_ansi(text: &str) -> Vec<Vec<Segment>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        let mut segments = Vec::new();
        let mut color = FOREGROUND;
        let mut bold = false;
        let mut at = 0;
        while at < chars.len() {
            if chars[at] == '\x1b' && chars.get(at + 1) == Some(&'[') {
                let mut end = at + 2;
                while end < chars.len() && !chars[end].is_ascii_alphabetic() {
                    end += 1;
                }
                if chars.get(end) == Some(&'m') {
                    let params: String = chars[at + 2..end].iter().collect();
                    let codes: Vec<Option<u32>> = params.split(';').map(sgr_number).collect();
                    let mut index = 0;
                    while index < codes.len() {
                        match codes[index] {
                            Some(0) => {
                                color = FOREGROUND;
                                bold = false;
                            }
                            Some(1) => bold = true,
                            Some(code @ (30..=37 | 90..=97)) => color = sgr_color(code),
                            Some(39) => color = FOREGROUND,
                            Some(38) => match codes.get(index + 1) {
                                Some(Some(5)) if index + 2 < codes.len() => {
                                    color = codes[index + 2].map_or(FOREGROUND, palette);
                                    index += 2;
                                }
                                Some(Some(2)) if index + 4 < codes.len() => {
                                    // `{r, g, b}` from the numbers as given; a
                                    // byte keeps their low eight bits.
                                    let part = |offset: usize| codes[index + offset].unwrap_or(0) as u8;
                                    color = rgb(part(2), part(3), part(4));
                                    index += 4;
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                        index += 1;
                    }
                }
                at = end + 1;
                continue;
            }
            if chars[at] == '\x1b' {
                if chars.get(at + 1) == Some(&']') {
                    let mut end = at + 2;
                    while end < chars.len() && chars[end] != '\x07' && !(chars[end] == '\x1b' && chars.get(end + 1) == Some(&'\\')) {
                        end += 1;
                    }
                    at = if chars.get(end) == Some(&'\x1b') { end + 2 } else { end + 1 };
                } else {
                    at += 1;
                }
                continue;
            }
            let start = at;
            while at < chars.len() && chars[at] != '\x1b' {
                at += 1;
            }
            segments.push(Segment { text: chars[start..at].iter().collect(), color, bold });
        }
        if segments.is_empty() {
            segments.push(Segment { text: String::new(), color: FOREGROUND, bold: false });
        }
        out.push(segments);
    }
    out
}

static ATLAS: LazyLock<HashMap<u32, Vec<u8>>> = LazyLock::new(|| {
    let mut bytes = Vec::new();
    flate2::read::DeflateDecoder::new(&include_bytes!("stats_png_atlas.bin")[..])
        .read_to_end(&mut bytes)
        .expect("the glyph atlas inflates");
    let count = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let mut glyphs = HashMap::with_capacity(count);
    let mut at = 2;
    for _ in 0..count {
        let code = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        at += 4;
        glyphs.insert(code, bytes[at..at + CELL_W * CELL_H].to_vec());
        at += CELL_W * CELL_H;
    }
    glyphs
});

static MISSING: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let mut glyph = vec![0u8; CELL_W * CELL_H];
    for row in 2..CELL_H - 4 {
        for column in 1..CELL_W - 1 {
            let edge = row == 2 || row == CELL_H - 5 || column == 1 || column == CELL_W - 2;
            if edge && (column + row) % 2 == 0 {
                glyph[row * CELL_W + column] = 255;
            }
        }
    }
    glyph
});

fn shade(code: u32) -> Option<f64> {
    match code {
        0x2591 => Some(0.25),
        0x2592 => Some(0.5),
        0x2593 => Some(0.75),
        0x2588 => Some(1.0),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    pub scale: usize,
    pub padding_x: usize,
    pub padding_y: usize,
    pub border_radius: usize,
    pub background: Rgb,
}

impl Default for Options {
    fn default() -> Self {
        Options { scale: 1, padding_x: 48, padding_y: 48, border_radius: 16, background: BACKGROUND }
    }
}

struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: usize, height: usize, background: Rgb) -> Canvas {
        let mut pixels = vec![0u8; width * height * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[background.r, background.g, background.b, 255]);
        }
        Canvas { width, height, pixels }
    }

    fn round_corners(&mut self, radius: usize) {
        let r = radius as f64;
        let (w, h) = (self.width, self.height);
        for y in 0..radius {
            for x in 0..radius {
                let dx = r - x as f64 - 0.5;
                let dy = r - y as f64 - 0.5;
                if dx * dx + dy * dy <= r * r {
                    continue;
                }
                for (px, py) in [(x, y), (w - 1 - x, y), (x, h - 1 - y), (w - 1 - x, h - 1 - y)] {
                    self.pixels[(py * w + px) * 4 + 3] = 0;
                }
            }
        }
    }

    fn fill_cell(&mut self, x: usize, y: usize, color: Rgb, background: Rgb, coverage: f64, scale: usize) {
        let mix = |fore: u8, back: u8| (f64::from(fore) * coverage + f64::from(back) * (1.0 - coverage)).round() as u8;
        let (r, g, b) = (mix(color.r, background.r), mix(color.g, background.g), mix(color.b, background.b));
        for row in 0..CELL_H * scale {
            let start = ((y + row) * self.width + x) * 4;
            for column in 0..CELL_W * scale {
                let at = start + column * 4;
                self.pixels[at] = r;
                self.pixels[at + 1] = g;
                self.pixels[at + 2] = b;
            }
        }
    }

    fn draw_glyph(&mut self, x: usize, y: usize, glyph: &[u8], color: Rgb, bold: bool, scale: usize) {
        for row in 0..CELL_H {
            for column in 0..CELL_W {
                let alpha = glyph[row * CELL_W + column];
                if alpha == 0 {
                    continue;
                }
                let alpha = if bold { (f64::from(alpha) * 1.4).min(255.0) } else { f64::from(alpha) };
                let rest = 255.0 - alpha;
                // `a + b >> 8`: the sum, truncated to an integer, shifted.
                let blend = |fore: u8, back: u8| ((f64::from(fore) * alpha + f64::from(back) * rest) as i32 >> 8) as u8;
                for dy in 0..scale {
                    let start = ((y + row * scale + dy) * self.width + x + column * scale) * 4;
                    for dx in 0..scale {
                        let at = start + dx * 4;
                        self.pixels[at] = blend(color.r, self.pixels[at]);
                        self.pixels[at + 1] = blend(color.g, self.pixels[at + 1]);
                        self.pixels[at + 2] = blend(color.b, self.pixels[at + 2]);
                    }
                }
            }
        }
    }
}

fn cells(text: &str) -> usize {
    bun_width::width(text)
}

pub(crate) fn ansi_to_png(text: &str, options: Options) -> Vec<u8> {
    let Options { scale, padding_x, padding_y, border_radius, background } = options;
    let mut lines = parse_ansi(text);
    while lines.last().is_some_and(|line| line.iter().all(|segment| segment.text.trim().is_empty())) {
        lines.pop();
    }
    if lines.is_empty() {
        lines.push(vec![Segment { text: String::new(), color: background, bold: false }]);
    }
    let columns = lines.iter().map(|line| line.iter().map(|segment| cells(&segment.text)).sum::<usize>()).max().unwrap_or(0).max(1);
    let width = (columns * CELL_W + padding_x * 2) * scale;
    let height = (lines.len() * CELL_H + padding_y * 2) * scale;
    let mut canvas = Canvas::new(width, height, background);
    if border_radius > 0 {
        canvas.round_corners(border_radius * scale);
    }
    let (left, top) = (padding_x * scale, padding_y * scale);
    for (row, line) in lines.iter().enumerate() {
        let mut column = 0;
        for segment in line {
            for grapheme in segment.text.chars() {
                let mut buf = [0; 4];
                let wide = cells(grapheme.encode_utf8(&mut buf));
                if wide == 0 {
                    continue;
                }
                let x = left + column * CELL_W * scale;
                let y = top + row * CELL_H * scale;
                let code = u32::from(grapheme);
                match shade(code) {
                    Some(coverage) => canvas.fill_cell(x, y, segment.color, background, coverage, scale),
                    None => {
                        let glyph = ATLAS.get(&code).map_or(MISSING.as_slice(), Vec::as_slice);
                        canvas.draw_glyph(x, y, glyph, segment.color, segment.bold, scale);
                    }
                }
                column += wide;
            }
        }
    }
    encode_png(&canvas.pixels, width, height)
}

fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        let mut table = [0u32; 256];
        for (index, entry) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 != 0 { 0xEDB8_8320 ^ (value >> 1) } else { value >> 1 };
            }
            *entry = value;
        }
        table
    });
    let mut crc = u32::MAX;
    for byte in bytes {
        crc = TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ u32::MAX
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub(super) fn encode_png(pixels: &[u8], width: usize, height: usize) -> Vec<u8> {
    use std::io::Write;
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&(width as u32).to_be_bytes());
    header.extend_from_slice(&(height as u32).to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let stride = width * 4;
    let mut raw = Vec::with_capacity(height * (stride + 1));
    for row in pixels.chunks_exact(stride) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    encoder.write_all(&raw).expect("writing to memory");
    let compressed = encoder.finish().expect("writing to memory");
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &compressed);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Ran {
    pub code: i32,
    pub stderr: String,
}

pub(crate) trait Runner {
    fn run(&self, program: &str, args: &[&str], timeout: Option<Duration>) -> Ran;
}

pub(crate) struct System;

impl Runner for System {
    fn run(&self, program: &str, args: &[&str], timeout: Option<Duration>) -> Ran {
        let mut command = crate::platform::command(program);
        command.args(args);
        match crate::plugin_market::git_env::run_with_timeout(&mut command, timeout) {
            Ok(run) => Ran {
                code: if run.timed_out { 1 } else { run.output.status.code().unwrap_or(1) },
                stderr: String::from_utf8_lossy(&run.output.stderr).into_owned(),
            },
            Err(error) => Ran { code: 1, stderr: error.to_string() },
        }
    }
}

const COPIED: &str = "Screenshot copied to clipboard";

fn platform() -> &'static str {
    crate::platform::platform().as_str()
}

fn copy_png(runner: &dyn Runner, platform: &str, path: &Path) -> Result<&'static str, String> {
    let path = path.display().to_string();
    match platform {
        "macos" => {
            let quoted = path.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!("set the clipboard to (read (POSIX file \"{quoted}\") as \u{ab}class PNGf\u{bb})");
            let ran = runner.run("osascript", &["-e", &script], Some(Duration::from_secs(5)));
            if ran.code == 0 { Ok(COPIED) } else { Err(format!("Couldn't copy to clipboard: {}", ran.stderr)) }
        }
        "linux" => {
            let ran = runner.run("xclip", &["-selection", "clipboard", "-t", "image/png", "-i", &path], None);
            if ran.code == 0 { Ok(COPIED) } else { Err("Couldn't copy to clipboard. Install xclip: sudo apt install xclip".into()) }
        }
        "windows" => {
            let quoted = format!("'{}'", path.replace('\'', "''"));
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Clipboard]::SetImage([System.Drawing.Image]::FromFile({quoted}))"
            );
            let ran = runner.run("powershell", &["-NoProfile", "-Command", &script], Some(Duration::from_secs(5)));
            if ran.code == 0 { Ok(COPIED) } else { Err(format!("Couldn't copy to clipboard: {}", ran.stderr)) }
        }
        other => Err(format!("Copying a screenshot isn't supported on {other}")),
    }
}

fn write_temp(bytes: &[u8]) -> std::io::Result<PathBuf> {
    let base = crate::runtime_env::var("CLAUDE_CODE_TMPDIR").ok().filter(|dir| !dir.is_empty()).unwrap_or_else(|| "/tmp".into());
    #[cfg(unix)]
    let leaf = format!("claude-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let leaf = "claude".to_string();
    let dir = PathBuf::from(base).join(leaf).join("screenshots");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use crate::platform::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let path = dir.join(format!("screenshot-{}.png", chrono::Utc::now().timestamp_millis()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW);
    }
    use std::io::Write;
    options.open(&path)?.write_all(bytes)?;
    Ok(path)
}

pub(crate) fn copy_screenshot(runner: &dyn Runner, text: &str) -> (bool, String) {
    let bytes = ansi_to_png(text, Options::default());
    let path = match write_temp(&bytes) {
        Ok(path) => path,
        Err(error) => return (false, format!("Couldn't copy screenshot: {error}")),
    };
    let copied = copy_png(runner, platform(), &path);
    let _ = std::fs::remove_file(&path);
    match copied {
        Ok(note) => (true, note.to_string()),
        Err(note) => (false, note),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn sgr_runs_keep_their_colour_and_weight() {
        let lines = parse_ansi("a\x1b[1;31mb\x1b[0m\x1b]8;;x\x07c\x1b[38;5;196md\x1b[38;2;218;119;86me\x1b[2Kf");
        let runs: Vec<(&str, Rgb, bool)> = lines[0].iter().map(|s| (s.text.as_str(), s.color, s.bold)).collect();
        assert_eq!(
            runs,
            vec![
                ("a", FOREGROUND, false),
                ("b", rgb(205, 49, 49), true),
                ("c", FOREGROUND, false),
                ("d", rgb(255, 0, 0), false),
                ("e", rgb(218, 119, 86), false),
                ("f", rgb(218, 119, 86), false),
            ]
        );
        assert_eq!(palette(240), rgb(88, 88, 88));
        assert_eq!(palette(110), rgb(135, 175, 215));
    }

    fn pixel(png: &[u8], x: usize, y: usize) -> [u8; 4] {
        let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).expect("a valid PNG").to_rgba8();
        image.get_pixel(x as u32, y as u32).0
    }

    #[test]
    fn the_card_has_padding_rounded_corners_and_mixed_shade_cells() {
        let png = ansi_to_png("\x1b[38;2;218;119;86m\u{2592}\x1b[39m\n\n", Options::default());
        let (w, h) = (u32::from_be_bytes(png[16..20].try_into().unwrap()), u32::from_be_bytes(png[20..24].try_into().unwrap()));
        assert_eq!((w, h), (120, 144));
        assert_eq!(pixel(&png, 0, 0), [30, 30, 30, 0]);
        assert_eq!(pixel(&png, 60, 5), [30, 30, 30, 255]);
        assert_eq!(pixel(&png, 50, 60), [124, 75, 58, 255]);
    }

    #[test]
    fn glyphs_blend_from_the_atlas_and_unknowns_draw_the_box() {
        let png = ansi_to_png("\u{4e00}", Options::default());
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        assert_eq!(w, 24 * 2 + 96);
        assert_eq!(pixel(&png, 48 + 1, 48 + 2), [30, 30, 30, 255]);
        assert_eq!(pixel(&png, 48 + 2, 48 + 2), [228, 228, 228, 255]);
        assert!(ATLAS.contains_key(&u32::from('A')));
    }

    #[test]
    fn pixels_match_the_reference_renderer() {
        use sha2::{Digest, Sha256};
        let rows = |png: &[u8]| {
            let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).unwrap().to_rgba8();
            let mut raw = Vec::new();
            for row in image.as_raw().chunks_exact(image.width() as usize * 4) {
                raw.push(0);
                raw.extend_from_slice(row);
            }
            format!("{:x}", Sha256::digest(&raw))
        };
        for (text, sha) in [
            ("\x1b[38;2;218;119;86m\u{2592}\x1b[39m\n\n", "ce2f445db1aaf62ca23f012e9e06a472a222a16575c4ec16cb0a547fafe95ca9"),
            ("\u{4e00}", "818a572b0462dbb9231901a931d5f256682cd228e46917f5cced42de56041e9f"),
            ("A\x1b[1mB\x1b[0m \x1b[90m\u{2713}", "4ff170d4af3517184ceff7c0afd7fead0dd4ccf3254afcb4c127f74b3c418b6c"),
        ] {
            assert_eq!(rows(&ansi_to_png(text, Options::default())), sha, "{text:?}");
        }
    }

    struct Fake(RefCell<Vec<(String, Vec<String>)>>, i32);

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str], _: Option<Duration>) -> Ran {
            self.0.borrow_mut().push((program.into(), args.iter().map(|a| a.to_string()).collect()));
            Ran { code: self.1, stderr: "denied".into() }
        }
    }

    #[test]
    fn the_clipboard_programs_and_their_answers() {
        let ok = Fake(RefCell::new(Vec::new()), 0);
        assert_eq!(copy_png(&ok, "macos", Path::new("/t/a\"b.png")), Ok(COPIED));
        assert_eq!(
            ok.0.borrow()[0],
            ("osascript".into(), vec!["-e".into(), "set the clipboard to (read (POSIX file \"/t/a\\\"b.png\") as \u{ab}class PNGf\u{bb})".into()])
        );
        let failing = Fake(RefCell::new(Vec::new()), 1);
        assert_eq!(copy_png(&failing, "macos", Path::new("/t/x.png")), Err("Couldn't copy to clipboard: denied".into()));
        assert_eq!(
            copy_png(&failing, "linux", Path::new("/t/x.png")),
            Err("Couldn't copy to clipboard. Install xclip: sudo apt install xclip".into())
        );
        assert_eq!(copy_png(&failing, "freebsd", Path::new("/t/x.png")), Err("Copying a screenshot isn't supported on freebsd".into()));
    }
}
