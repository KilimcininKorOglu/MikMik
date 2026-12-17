use crate::util::string_enum;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;

use super::{env, is_ssh, mux, platform, run, BEL, ESC, ST};

const SCREEN_CHUNK: usize = 76;
const TOOL_TIMEOUT: Duration = Duration::from_millis(2000);
const POWERSHELL_SET: &str = "[Console]::InputEncoding = [Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())";
const POWERSHELL_GET: &str = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Clipboard -Raw";

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CopyPath {
        Native = "native",
        TmuxBuffer = "tmux-buffer",
        Osc52 = "osc52",
        None = "none",
    }
}

impl CopyPath {
    pub fn phrase(self) -> &'static str {
        match self {
            CopyPath::Native => "copied to clipboard",
            CopyPath::TmuxBuffer => "copied to tmux buffer",
            CopyPath::Osc52 => "sent to your terminal's clipboard",
            CopyPath::None => "not copied to clipboard",
        }
    }

    pub fn file_lead(self) -> &'static str {
        match self {
            CopyPath::Native => "Also written to",
            CopyPath::TmuxBuffer => "Paste with prefix + ], or use",
            CopyPath::Osc52 => "If paste fails, use",
            CopyPath::None => "Written to",
        }
    }

    pub fn export_hint(self) -> &'static str {
        match self {
            CopyPath::Native => "",
            CopyPath::TmuxBuffer => " \u{b7} paste with prefix + ]",
            CopyPath::Osc52 => " \u{b7} if paste fails, /export to a file",
            CopyPath::None => " \u{b7} /export to a file instead",
        }
    }

    pub fn url_note(self, noun: &str) -> Option<String> {
        match self {
            CopyPath::Native => None,
            CopyPath::TmuxBuffer => Some(format!("(Copied to tmux buffer \u{b7} select the {noun} manually if paste fails)")),
            CopyPath::None => Some(format!("(Couldn't copy \u{b7} select the {noun} and copy it with your terminal)")),
            CopyPath::Osc52 => Some(format!("(Sent via OSC 52 \u{b7} select the {noun} manually if paste fails)")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    WlCopy,
    Xclip,
    Xsel,
}

impl Tool {
    fn program(self) -> &'static str {
        match self {
            Tool::WlCopy => "wl-copy",
            Tool::Xclip => "xclip",
            Tool::Xsel => "xsel",
        }
    }

    fn args(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Tool::WlCopy => (&[], &["--primary"]),
            Tool::Xclip => (&["-selection", "clipboard"], &["-selection", "primary"]),
            Tool::Xsel => (&["--clipboard", "--input"], &["--primary", "--input"]),
        }
    }
}

struct LinuxState {
    tool: Option<Option<Tool>>,
    copy_generation: u64,
}

static LINUX: Mutex<LinuxState> = Mutex::new(LinuxState { tool: None, copy_generation: 0 });

fn linux() -> std::sync::MutexGuard<'static, LinuxState> {
    LINUX.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub fn probe() {
    if platform() != "linux" {
        return;
    }
    let found = if env("WAYLAND_DISPLAY").is_some() && super::which("wl-copy").is_some() {
        Some(Tool::WlCopy)
    } else if env("DISPLAY").is_some() {
        [Tool::Xclip, Tool::Xsel].into_iter().find(|tool| super::which(tool.program()).is_some())
    } else {
        None
    };
    linux().tool = Some(found);
}

pub fn linux_tool_label() -> &'static str {
    if platform() != "linux" {
        return "not_linux";
    }
    match linux().tool {
        None => "not_probed",
        Some(None) => "none",
        Some(Some(tool)) => tool.program(),
    }
}

pub fn predicted_path() -> CopyPath {
    if !is_ssh() {
        match platform() {
            "macos" | "windows" | "wsl" => return CopyPath::Native,
            "linux" if matches!(linux().tool, Some(Some(_))) => return CopyPath::Native,
            _ => {}
        }
    }
    if super::tmux_server_args().is_some() {
        return CopyPath::TmuxBuffer;
    }
    CopyPath::Osc52
}

pub fn vscode_mojibake_warning(text: &str) -> Option<&'static str> {
    (super::osc52_utf8_bug() && !text.is_ascii()).then_some("VS Code 1.123/1.124 will mojibake this paste \u{2014} update to \u{2265}1.125")
}

fn linux_copy(tool: Tool, text: String) {
    let generation = {
        let mut state = linux();
        state.copy_generation += 1;
        state.copy_generation
    };
    std::thread::spawn(move || {
        let (clipboard, primary) = tool.args();
        super::feed(tool.program(), clipboard, TOOL_TIMEOUT, &text);
        if linux().copy_generation == generation {
            super::feed(tool.program(), primary, TOOL_TIMEOUT, &text);
        }
    });
}

fn fire(program: &'static str, args: &'static [&'static str], text: &str) {
    let text = text.to_string();
    std::thread::spawn(move || {
        run(program, args, Some(&text), TOOL_TIMEOUT);
    });
}

fn native_copy(text: &str) -> bool {
    match platform() {
        "macos" => {
            fire("pbcopy", &[], text);
            true
        }
        "linux" => {
            let tool = linux().tool;
            match tool {
                Some(Some(tool)) => {
                    linux_copy(tool, text.to_string());
                    true
                }
                _ => false,
            }
        }
        "wsl" => {
            fire("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", POWERSHELL_SET], text);
            true
        }
        "windows" => {
            fire("powershell", &["-NoProfile", "-NonInteractive", "-Command", POWERSHELL_SET], text);
            true
        }
        _ => false,
    }
}

fn tmux_copy(text: &str) -> bool {
    let Some(server) = super::tmux_server_args() else { return false };
    let lc_terminal = crate::runtime_env::var("LC_TERMINAL").unwrap_or_else(|_| "unset".to_string());
    let label = if server.is_empty() { "$TMUX" } else { "attacher socket" };
    let mut args: Vec<&str> = server.iter().map(String::as_str).collect();
    args.extend(["load-buffer", "-w", "-"]);
    let code = run("tmux", &args, Some(text), TOOL_TIMEOUT).code;
    crate::skills::debug_log_line(&format!("clipboard: tmux load-buffer -w - \u{2192} exit {code} (server={label} LC_TERMINAL={lc_terminal})"));
    if code == 0 {
        return true;
    }
    let mut args: Vec<&str> = server.iter().map(String::as_str).collect();
    args.extend(["load-buffer", "-"]);
    let code = run("tmux", &args, Some(text), TOOL_TIMEOUT).code;
    crate::skills::debug_log_line(&format!("clipboard: retry tmux load-buffer - \u{2192} exit {code} (server={label} LC_TERMINAL={lc_terminal})"));
    code == 0
}

pub fn set_clipboard(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let ssh = is_ssh();
    let system = platform();
    let mut native = false;
    if !ssh {
        if system == "linux" && linux().tool.is_none() {
            probe();
        }
        native = native_copy(text);
    }
    tmux_copy(text);
    let mux = mux();
    let skip = native && matches!(system, "linux" | "wsl") && super::is_vte_based(super::terminal().as_deref())
        || super::prints_unknown_sequences();
    let emit = if skip {
        "none(vte)"
    } else {
        match mux {
            Some("tmux") => "raw+dcs",
            Some("screen") => "dcs",
            _ => "raw",
        }
    };
    crate::skills::debug_log_line(&format!(
        "clipboard: setClipboard mux={} ssh={ssh} native={native} predicted={} emit={emit} bytes={}",
        mux.unwrap_or("none"),
        predicted_path().as_str(),
        super::js_len(text),
    ));
    if skip {
        return String::new();
    }
    match mux {
        Some("tmux") => {
            let raw = format!("{ESC}]52;c;{encoded}{BEL}");
            let wrapped = super::passthrough(&raw);
            raw + &wrapped
        }
        Some("screen") => {
            let chunks: Vec<&str> = encoded
                .as_bytes()
                .chunks(SCREEN_CHUNK)
                .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
                .collect();
            format!("{ESC}P{ESC}]52;c;{}{BEL}{ST}", chunks.join(&format!("{ST}{ESC}P")))
        }
        _ => super::osc(&["52", "c", &encoded]),
    }
}

pub fn copy(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let sequence = set_clipboard(text);
    if sequence.is_empty() {
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    out.write_all(sequence.as_bytes())?;
    out.flush()
}

pub fn copy_and_report(text: &str) -> std::io::Result<CopyPath> {
    let sequence = set_clipboard(text);
    if !sequence.is_empty() {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        out.write_all(sequence.as_bytes())?;
        out.flush()?;
    }
    let path = predicted_path();
    Ok(if path == CopyPath::Osc52 && sequence.is_empty() { CopyPath::None } else { path })
}

pub fn copy_command_result(path: CopyPath, text: &str, written_to: Option<&str>) -> String {
    let phrase = path.phrase();
    let mut capital = phrase.chars();
    let phrase = capital.next().map(|first| first.to_uppercase().collect::<String>() + capital.as_str()).unwrap_or_default();
    let characters = super::js_len(text);
    let lines = text.matches('\n').count() + 1;
    let plural = |count: usize, word: &str| if count == 1 { word.to_string() } else { format!("{word}s") };
    let head = format!("{phrase} ({characters} {}, {lines} {})", plural(characters, "character"), plural(lines, "line"));
    let warning = vscode_mojibake_warning(text);
    match written_to {
        Some(file) => {
            let note = warning.map(|warning| format!("\n\u{26a0} {warning}; the file below is unaffected")).unwrap_or_default();
            format!("{head}{note}\n{} {file}", path.file_lead())
        }
        None => {
            let note = warning.map(|warning| format!("\n\u{26a0} {warning}")).unwrap_or_default();
            format!("{head}{note}")
        }
    }
}

pub fn export_result(path: CopyPath) -> String {
    format!("Conversation {}{}", path.phrase(), path.export_hint())
}

const SHIFT_SELECT: [&str; 26] = [
    "ghostty", "kitty", "WezTerm", "alacritty", "xterm", "gnome-terminal", "vte-based", "konsole", "windows-terminal", "mintty",
    "pycharm", "intellij", "webstorm", "phpstorm", "rubymine", "clion", "goland", "rider", "datagrip", "appcode", "dataspell", "aqua",
    "gateway", "fleet", "jetbrains", "androidstudio",
];
const VSCODE_FAMILY: [&str; 5] = ["vscode", "cursor", "windsurf", "antigravity", "codium"];

pub fn native_selection_modifier() -> &'static str {
    let terminal = super::terminal();
    match terminal.as_deref() {
        Some("Apple_Terminal") => return "Fn",
        Some("iTerm.app") => return "Option",
        _ => {}
    }
    let mac = platform() == "macos";
    if terminal.as_deref().is_some_and(|name| VSCODE_FAMILY.contains(&name)) {
        return if mac { "Option" } else { "Shift" };
    }
    if terminal.as_deref().is_some_and(|name| SHIFT_SELECT.contains(&name)) {
        return "Shift";
    }
    if crate::runtime_env::var("LC_TERMINAL").as_deref() == Ok("iTerm2") {
        return "Option";
    }
    if is_ssh() || mux().is_some() || mac {
        "Shift (Option in iTerm2, Fn in Terminal.app)"
    } else {
        "Shift"
    }
}

pub fn native_copy_hint() -> String {
    format!("Hold {} while selecting to use your terminal's native copy", native_selection_modifier())
}

pub fn read_clipboard(primary: bool) -> String {
    if is_ssh() {
        return String::new();
    }
    match platform() {
        "macos" => {
            let ran = run("pbpaste", &[], None, TOOL_TIMEOUT);
            if ran.code == 0 { ran.stdout } else { String::new() }
        }
        system @ ("windows" | "wsl") => {
            let program = if system == "wsl" { "powershell.exe" } else { "powershell" };
            let ran = run(program, &["-NoProfile", "-NonInteractive", "-Command", POWERSHELL_GET], None, TOOL_TIMEOUT);
            if ran.code != 0 {
                return String::new();
            }
            let text = ran.stdout.replace("\r\n", "\n");
            text.strip_suffix('\n').map(str::to_string).unwrap_or(text)
        }
        _ => {
            let tools: [(&str, &[&str]); 3] = if primary {
                [("wl-paste", &["--primary", "--no-newline"]), ("xclip", &["-selection", "primary", "-o"]), ("xsel", &["--primary", "--output"])]
            } else {
                [("wl-paste", &["--no-newline"]), ("xclip", &["-selection", "clipboard", "-o"]), ("xsel", &["--clipboard", "--output"])]
            };
            for (program, args) in tools {
                let ran = run(program, args, None, TOOL_TIMEOUT);
                if ran.code == 0 {
                    return ran.stdout;
                }
            }
            String::new()
        }
    }
}

pub fn is_copy_keys(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch == 'c')
}

const REPEAT_GUARD: Duration = Duration::from_millis(2000);
const COPIED_FOR: Duration = Duration::from_millis(2000);

#[derive(Default)]
pub struct CopyFeedback {
    last: Option<(String, Instant)>,
    via: Option<(CopyPath, Instant)>,
}

impl CopyFeedback {
    pub fn reset(&mut self) {
        *self = CopyFeedback::default();
    }

    pub fn copy(&mut self, text: &str) -> std::io::Result<()> {
        if self.last.as_ref().is_some_and(|(last, at)| last == text && at.elapsed() < REPEAT_GUARD) {
            return Ok(());
        }
        self.last = Some((text.to_string(), Instant::now()));
        let predicted = predicted_path();
        copy(text)?;
        let shown = if predicted == CopyPath::Osc52 && super::prints_unknown_sequences() {
            if predicted_path() == CopyPath::Native { CopyPath::Native } else { CopyPath::None }
        } else {
            predicted
        };
        self.via = Some((shown, Instant::now()));
        Ok(())
    }

    pub fn via(&self) -> Option<CopyPath> {
        match self.via {
            Some((CopyPath::Native, at)) if at.elapsed() >= COPIED_FOR => None,
            Some((via, _)) => Some(via),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_wording_follows_the_path() {
        assert_eq!(
            copy_command_result(CopyPath::TmuxBuffer, "a\nb", Some("/tmp/r.md")),
            "Copied to tmux buffer (3 characters, 2 lines)\nPaste with prefix + ], or use /tmp/r.md"
        );
        assert_eq!(copy_command_result(CopyPath::Native, "x", None), "Copied to clipboard (1 character, 1 line)");
        assert_eq!(export_result(CopyPath::Osc52), "Conversation sent to your terminal's clipboard \u{b7} if paste fails, /export to a file");
        assert_eq!(
            CopyPath::None.url_note("URL").as_deref(),
            Some("(Couldn't copy \u{b7} select the URL and copy it with your terminal)")
        );
        assert!(is_copy_keys("ccc") && !is_copy_keys("") && !is_copy_keys("cx"));
    }
}
