use std::io::Write;
use std::path::{Path, PathBuf};

use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use super::{App, UiItem};

pub(super) struct PendingOpen {
    path: PathBuf,
    existed: bool,
}

pub(super) fn open(app: &mut App) {
    let path = crate::keybindings::user_file();
    let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        file.write_all(crate::keybindings::template().as_bytes())
    });
    let existed = match written {
        Ok(()) => false,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => true,
        Err(error) => {
            app.items.push(UiItem::Error(error.to_string()));
            app.repin();
            return;
        }
    };
    app.keybindings_open = Some(PendingOpen { path, existed });
}

pub(super) async fn run_pending(app: &mut App, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) {
    let Some(open) = app.keybindings_open.take() else {
        return;
    };
    let error = match super::memory_panel::editor() {
        None => None,
        Some((editor, _)) => edit(&editor, &open.path, terminal).await.err(),
    };
    let shown = open.path.display();
    let text = match error {
        Some(error) => format!("{} {shown}. {error}", if open.existed { "Opened" } else { "Created" }),
        None => {
            let safe = if crate::config::safe_mode() {
                format!(
                    " (Safe mode: custom keybindings are disabled this session \u{2014} changes take effect after you {}.)",
                    crate::config::leave_safe_mode()
                )
            } else {
                String::new()
            };
            if open.existed {
                format!("Opened {shown} in your editor.{safe}")
            } else {
                format!("Created {shown} with template. Opened in your editor.{safe}")
            }
        }
    };
    super::memory_panel::record_local(app, "keybindings", &text);
    app.items.push(UiItem::CommandResult(text));
}

async fn edit(editor: &str, path: &Path, terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>) -> Result<(), String> {
    let name = editor_name(editor);
    let argv = crate::platform::shell::editor_words(super::prompt_editor::wait_command(editor));
    if argv.is_empty() {
        return Err("No editor is configured. Set $EDITOR or $VISUAL.".into());
    }
    let windowed = super::memory_panel::is_gui(editor);
    let _ = terminal.show_cursor();
    #[cfg(unix)]
    let interrupt = super::EditorInterrupt::ignore().ok();
    if !super::restore_terminal() {
        return Err(format!("Couldn't open {name} \u{2014} the terminal could not be handed over"));
    }
    if !windowed {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen);
    }
    let status = super::run_editor(&argv, path).await;
    if !windowed {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    }
    if let Ok(restored) = super::setup_terminal() {
        *terminal = restored;
    }
    #[cfg(unix)]
    drop(interrupt);
    let _ = terminal.clear();
    let status = status.map_err(|error| format!("Couldn't open {name} \u{2014} {}", error.root_cause()))?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Err(format!("{name} closed unexpectedly ({})", signal_name(signal)));
        }
    }
    match status.code() {
        Some(code) if code != 0 => Err(format!("{name} quit unexpectedly (exit code {code})")),
        _ => Ok(()),
    }
}

#[cfg(unix)]
pub(super) fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        other => return other.to_string(),
    };
    name.to_string()
}

fn editor_name(editor: &str) -> String {
    const IDES: [(&str, &str); 9] = [
        ("cursor", "Cursor"),
        ("windsurf", "Devin Desktop"),
        ("vscode", "VS Code"),
        ("intellij", "IntelliJ IDEA"),
        ("pycharm", "PyCharm"),
        ("webstorm", "WebStorm"),
        ("phpstorm", "PhpStorm"),
        ("rubymine", "RubyMine"),
        ("clion", "CLion"),
    ];
    const EDITORS: [(&str, &str); 12] = [
        ("code", "VS Code"),
        ("cursor", "Cursor"),
        ("windsurf", "Devin Desktop"),
        ("antigravity", "Antigravity"),
        ("vi", "Vim"),
        ("vim", "Vim"),
        ("nano", "nano"),
        ("notepad", "Notepad"),
        ("start /wait notepad", "Notepad"),
        ("emacs", "Emacs"),
        ("subl", "Sublime Text"),
        ("atom", "Atom"),
    ];
    let known = |name: &str| EDITORS.iter().find(|(key, _)| *key == name).map(|(_, shown)| (*shown).to_string());
    if let Some((_, shown)) = IDES.iter().find(|(key, _)| *key == editor) {
        return (*shown).to_string();
    }
    if let Some(shown) = known(&editor.trim().to_lowercase()) {
        return shown;
    }
    let words = crate::platform::shell::editor_words(editor);
    let first = words.first().map_or(editor, String::as_str);
    let program = Path::new(first).file_name().and_then(|name| name.to_str()).unwrap_or(first).to_lowercase();
    let program = if program.is_empty() { editor.to_lowercase() } else { program };
    if let Some(shown) = known(&program) {
        return shown;
    }
    let mut chars = program.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}
