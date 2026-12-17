use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

const SAMPLE_RATE: u32 = 16_000;
const STREAM_PATH: &str = "/api/ws/speech_to_text/voice_stream";
const KEEP_ALIVE: &str = r#"{"type":"KeepAlive"}"#;
const CLOSE_STREAM: &str = r#"{"type":"CloseStream"}"#;
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(8);
const FINALIZE_SAFETY: Duration = Duration::from_millis(5_000);
const FINALIZE_NO_DATA: Duration = Duration::from_millis(1_500);
const KEYTERMS_BYTES: usize = 1_024;
const KEYTERMS_MAX: usize = 50;
const COALESCED_FRAME: usize = 32_000;
const LANG_HINT_SHOWS: u64 = 2;

const BASE_KEYTERMS: [&str; 14] = [
    "MCP", "symlink", "grep", "regex", "localhost", "codebase", "TypeScript", "JSON", "OAuth", "webhook", "gRPC",
    "dotfiles", "subagent", "worktree",
];
const VSCODE_KEYTERMS: [&str; 4] = ["VS Code", "IDE", "webview", "IntelliSense"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceMode {
    #[default]
    Hold,
    Tap,
}

impl VoiceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VoiceMode::Hold => "hold",
            VoiceMode::Tap => "tap",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceState {
    #[default]
    Idle,
    Recording,
    Processing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceSettings {
    pub enabled: bool,
    pub mode: VoiceMode,
    pub auto_submit: bool,
}

impl VoiceSettings {
    pub fn read(voice: Option<&Value>, voice_enabled: Option<&Value>) -> VoiceSettings {
        let field = |name: &str| voice.and_then(|voice| voice.get(name));
        VoiceSettings {
            enabled: field("enabled").or(voice_enabled).and_then(Value::as_bool) == Some(true),
            mode: if field("mode").and_then(Value::as_str) == Some("tap") { VoiceMode::Tap } else { VoiceMode::Hold },
            auto_submit: field("autoSubmit").and_then(Value::as_bool) == Some(true),
        }
    }

    pub fn merged() -> VoiceSettings {
        VoiceSettings::read(
            crate::config::merged_setting("voice").as_ref(),
            crate::config::merged_setting("voiceEnabled").as_ref(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictationLanguage {
    pub code: String,
    pub fell_back_from: Option<String>,
}

const LANG_CODES: [&str; 20] =
    ["en", "es", "fr", "ja", "de", "pt", "it", "ko", "hi", "id", "ru", "pl", "tr", "nl", "uk", "el", "cs", "da", "sv", "no"];

const LANG_NAMES: &[(&str, &str)] = &[
    ("english", "en"),
    ("spanish", "es"),
    ("espa\u{f1}ol", "es"),
    ("espanol", "es"),
    ("french", "fr"),
    ("fran\u{e7}ais", "fr"),
    ("francais", "fr"),
    ("japanese", "ja"),
    ("\u{65e5}\u{672c}\u{8a9e}", "ja"),
    ("german", "de"),
    ("deutsch", "de"),
    ("portuguese", "pt"),
    ("portugu\u{ea}s", "pt"),
    ("portugues", "pt"),
    ("italian", "it"),
    ("italiano", "it"),
    ("korean", "ko"),
    ("\u{d55c}\u{ad6d}\u{c5b4}", "ko"),
    ("hindi", "hi"),
    ("hindi (india)", "hi"),
    ("\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}", "hi"),
    ("\u{939}\u{93f}\u{902}\u{926}\u{940}", "hi"),
    ("indonesian", "id"),
    ("bahasa indonesia", "id"),
    ("bahasa", "id"),
    ("russian", "ru"),
    ("\u{440}\u{443}\u{441}\u{441}\u{43a}\u{438}\u{439}", "ru"),
    ("polish", "pl"),
    ("polski", "pl"),
    ("turkish", "tr"),
    ("t\u{fc}rk\u{e7}e", "tr"),
    ("turkce", "tr"),
    ("dutch", "nl"),
    ("nederlands", "nl"),
    ("ukrainian", "uk"),
    ("\u{443}\u{43a}\u{440}\u{430}\u{457}\u{43d}\u{441}\u{44c}\u{43a}\u{430}", "uk"),
    ("greek", "el"),
    ("\u{3b5}\u{3bb}\u{3bb}\u{3b7}\u{3bd}\u{3b9}\u{3ba}\u{3ac}", "el"),
    ("czech", "cs"),
    ("\u{10d}e\u{161}tina", "cs"),
    ("cestina", "cs"),
    ("danish", "da"),
    ("dansk", "da"),
    ("swedish", "sv"),
    ("svenska", "sv"),
    ("norwegian", "no"),
    ("norsk", "no"),
    ("bokm\u{e5}l", "no"),
    ("bokmal", "no"),
    ("nynorsk", "no"),
];

const REGIONS: [&str; 17] = [
    "latin american", "latin-american", "american", "australian", "austrian", "belgian", "brazil", "brazilian", "british",
    "canadian", "castilian", "european", "indian", "mexican", "swiss", "uk", "us",
];

pub fn dictation_language(language: Option<&str>) -> DictationLanguage {
    let english = |fell_back_from: Option<String>| DictationLanguage { code: "en".into(), fell_back_from };
    let Some(raw) = language.filter(|raw| !raw.is_empty()) else { return english(None) };
    let lowered = crate::unicode_norm::nfc(raw).to_lowercase();
    let text = lowered.trim();
    if text.is_empty() {
        return english(None);
    }
    if LANG_CODES.contains(&text) {
        return DictationLanguage { code: text.into(), fell_back_from: None };
    }
    let without_region = REGIONS
        .iter()
        .find_map(|region| {
            let rest = text.strip_prefix(region)?;
            rest.starts_with([' ', '-']).then(|| rest.trim_start_matches([' ', '-']))
        })
        .unwrap_or(text);
    let word = without_region.split(|c: char| !c.is_alphabetic() && !combining_mark(c)).next().unwrap_or("");
    let name = |key: &str| LANG_NAMES.iter().find(|(name, _)| *name == key).map(|(_, code)| *code);
    let named = if matches!(word, "bahasa" | "hindi") { name(text) } else { name(text).or_else(|| name(word)) };
    if let Some(code) = named {
        return DictationLanguage { code: code.into(), fell_back_from: None };
    }
    let primary = text.split(['-', '_']).next().unwrap_or("");
    let primary = if matches!(primary, "nb" | "nn") { "no" } else { primary };
    if LANG_CODES.contains(&primary) {
        return DictationLanguage { code: primary.into(), fell_back_from: None };
    }
    english(Some(raw.to_string()))
}

fn combining_mark(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x0900..=0x0903 | 0x093A..=0x094F | 0x0951..=0x0957 | 0x0962..=0x0963 | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorder {
    Rec,
    Arecord,
}

fn runs(program: &str) -> bool {
    let Ok(mut child) = crate::platform::command(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < Duration::from_secs(3) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn sox_install_command() -> Option<&'static str> {
    let managers: &[(&str, &str)] = if cfg!(target_os = "macos") {
        &[("brew", "brew install sox")]
    } else if cfg!(target_os = "linux") {
        &[("apt-get", "sudo apt-get install sox"), ("dnf", "sudo dnf install sox"), ("pacman", "sudo pacman -S sox")]
    } else {
        &[]
    };
    managers.iter().find(|(manager, _)| runs(manager)).map(|(_, command)| *command)
}

#[cfg(target_os = "linux")]
fn arecord_records() -> bool {
    if !runs("arecord") {
        return false;
    }
    let Ok(mut child) = crate::platform::command("arecord")
        .args(["-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    std::thread::sleep(Duration::from_millis(150));
    match child.try_wait() {
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            true
        }
        Ok(Some(status)) => status.success(),
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn arecord_records() -> bool {
    false
}

pub fn recording_availability() -> Result<Recorder, String> {
    if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return Err("Voice mode needs a microphone, and there's no audio device here.\n\nRun Claude Code on your computer to use voice mode.".into());
    }
    if arecord_records() {
        return Ok(Recorder::Arecord);
    }
    let sox = runs("sox");
    if sox && runs("rec") {
        return Ok(Recorder::Rec);
    }
    if crate::platform::platform() == crate::platform::Platform::Wsl {
        return Err("Voice mode could not find a working audio recorder in WSL.\n\nWSL2 with WSLg provides audio via PulseAudio \u{2014} install SoX with its PulseAudio backend (sudo apt install sox libsox-fmt-pulse) so Claude Code can record through it.\n\nIf WSLg is not available (for example WSL1), run Claude Code in native Windows instead.".into());
    }
    if !sox {
        return Err(match sox_install_command() {
            Some(command) => format!("Voice mode needs SoX to record. Install it with: {command}"),
            None => "Voice mode needs SoX to record. Install it:\n  macOS: brew install sox\n  Ubuntu/Debian: sudo apt-get install sox\n  Fedora: sudo dnf install sox".into(),
        });
    }
    Err("Voice mode needs a microphone, and SoX couldn't open one.\n\nRemote servers usually have no microphone. Run Claude Code on a computer with a microphone.".into())
}

fn recorder_command(recorder: Recorder) -> (&'static str, &'static [&'static str]) {
    match recorder {
        Recorder::Rec => ("rec", &["-q", "--buffer", "1024", "-t", "raw", "-r", "16000", "-e", "signed", "-b", "16", "-c", "1", "-"]),
        Recorder::Arecord => ("arecord", &["-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "-q", "-"]),
    }
}

struct Capture {
    child: Option<tokio::process::Child>,
}

impl Capture {
    fn start(recorder: Recorder, chunks: mpsc::UnboundedSender<Vec<u8>>) -> std::io::Result<Capture> {
        let (program, args) = recorder_command(recorder);
        let mut child = crate::platform::command_async(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("recorder has no stdout"))?;
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 4096];
            while let Ok(read @ 1..) = stdout.read(&mut buffer).await {
                if chunks.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Capture { child: Some(child) })
    }

    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        if let Some(pid) = child.id() {
            let _ = crate::platform::kill(pid as i32, crate::platform::SIGTERM);
        }
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        });
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn pcm_level(pcm: &[u8]) -> f32 {
    let samples = pcm.len() / 2;
    if samples == 0 {
        return 0.0;
    }
    let sum: f64 = pcm.chunks_exact(2).map(|pair| f64::from(i16::from_le_bytes([pair[0], pair[1]])).powi(2)).sum();
    ((sum / samples as f64).sqrt() / 2000.0).min(1.0).sqrt() as f32
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceDecision {
    Reply(String),
    Disable,
    Enable(VoiceMode),
}

#[derive(Clone, Debug, Default)]
pub struct VoiceGate {
    pub listed: bool,
    pub org_sign_in: bool,
    pub signed_in: bool,
    pub denial: Option<String>,
    pub enabled: bool,
    pub lock: Option<(String, bool)>,
}

const NEEDS_CLAUDE_AI: &str = "Voice mode needs a Claude.ai account. Run /login to sign in.";

pub fn decide(args: &str, gate: &VoiceGate) -> VoiceDecision {
    if !gate.listed {
        let text = if gate.org_sign_in {
            "Voice mode needs a claude.ai login, and Claude Code does not use one under an organization sign-in. To use voice mode, run /login and choose the account or organization that has your Claude subscription (individual, Team, or Enterprise). That login replaces the organization sign-in.".to_string()
        } else if !gate.signed_in {
            NEEDS_CLAUDE_AI.to_string()
        } else {
            gate.denial.clone().unwrap_or_else(|| "Voice mode isn't available.".to_string())
        };
        return VoiceDecision::Reply(text);
    }
    let mode = match args.trim().to_lowercase().as_str() {
        "" => None,
        "on" | "hold" => Some(Some(VoiceMode::Hold)),
        "tap" => Some(Some(VoiceMode::Tap)),
        "off" => Some(None),
        _ => return VoiceDecision::Reply(format!("Unknown mode: \"{}\". Use hold, tap, or off.", args.trim())),
    };
    let off = matches!(mode, Some(None)) || (mode.is_none() && gate.enabled);
    if let Some((source, value)) = gate.lock.as_ref().filter(|(source, value)| source != "userSettings" && *value == off) {
        let held = match source.as_str() {
            "policySettings" => "enterprise managed settings. Ask your admin to change this.".to_string(),
            "flagSettings" => "settings passed when Claude Code started. Restart Claude Code with different settings to change this.".to_string(),
            source => {
                let file = if source == "projectSettings" { "settings.json" } else { "settings.local.json" };
                format!("{} in this project. Edit that file to change this.", Path::new(".claude").join(file).display())
            }
        };
        return VoiceDecision::Reply(format!("Voice mode is turned {} by {held}", if *value { "on" } else { "off" }));
    }
    if off {
        return VoiceDecision::Disable;
    }
    VoiceDecision::Enable(mode.flatten().unwrap_or(VoiceMode::Hold))
}

pub fn enable_reply(mode: VoiceMode, key: &str, language: &DictationLanguage, last: Option<&str>, shown: u64) -> (String, Option<(u64, String)>) {
    let instruction = match mode {
        VoiceMode::Tap => format!("Tap {key} (with input empty) to start, tap again to send."),
        VoiceMode::Hold => format!("Hold {key} to record."),
    };
    let changed = last != Some(language.code.as_str());
    let shown = if changed { 0 } else { shown };
    let show = language.fell_back_from.is_none() && shown < LANG_HINT_SHOWS;
    let hint = match &language.fell_back_from {
        Some(raw) => format!(" \"{raw}\" isn't a supported dictation language; using English. Change it in /config."),
        None if show => format!(" Dictation language: {} (/config to change).", language.code),
        None => String::new(),
    };
    let store = (changed || show).then(|| (shown + u64::from(show), language.code.clone()));
    (format!("Turned on voice mode ({}). {instruction}{hint}", mode.as_str()), store)
}

fn stream_available() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber() && crate::cloud::claude_ai_token().is_some()
}

fn write_voice(voice: Option<Value>, enabled: bool, mode: Option<VoiceMode>) -> bool {
    let mut object = voice.and_then(|voice| voice.as_object().cloned()).unwrap_or_default();
    object.insert("enabled".into(), Value::Bool(enabled));
    if let Some(mode) = mode {
        object.insert("mode".into(), Value::String(mode.as_str().into()));
    }
    crate::config::transact_user_settings(|settings| {
        crate::config::set_path_in(settings, &["voiceEnabled"], Some(Value::Bool(enabled)));
        crate::config::set_path_in(settings, &["voice"], Some(Value::Object(object)));
        Ok(())
    })
    .is_ok()
}

pub fn run_voice_command(args: &str, cwd: &Path) -> String {
    const WRITE_FAILED: &str = "Couldn't update settings. Check your settings file for syntax errors.";
    let voice = crate::config::merged_setting("voice");
    let project_is_user = crate::config::config_dir() == cwd.join(".claude");
    let lock = crate::config::setting_by_source("voice").into_iter().rev().find_map(|(source, value)| {
        let enabled = value.get("enabled")?.as_bool()?;
        (!(source == "projectSettings" && project_is_user)).then_some((source, enabled))
    });
    let gate = VoiceGate {
        listed: crate::commands::voice_command_enabled(),
        org_sign_in: !crate::org_state::live_hybrid_organizations().is_empty(),
        signed_in: crate::tools::remote_trigger::claude_ai_subscriber(),
        denial: crate::policy_limits::denied_reason("allow_voice_mode", "Voice mode", "is", None),
        enabled: VoiceSettings::read(voice.as_ref(), crate::config::merged_setting("voiceEnabled").as_ref()).enabled,
        lock,
    };
    let mode = match decide(args, &gate) {
        VoiceDecision::Reply(text) => return text,
        VoiceDecision::Disable => {
            return if write_voice(voice, false, None) { "Turned off voice mode".into() } else { WRITE_FAILED.into() };
        }
        VoiceDecision::Enable(mode) => mode,
    };
    if let Err(reason) = recording_availability() {
        return reason;
    }
    if !stream_available() {
        return NEEDS_CLAUDE_AI.into();
    }
    let mode = if args.trim().is_empty() { VoiceSettings::read(voice.as_ref(), None).mode } else { mode };
    if !write_voice(voice, true, Some(mode)) {
        return WRITE_FAILED.into();
    }
    let key = crate::keybindings::shortcut("voice:pushToTalk", "Chat", "space");
    let language = crate::config::merged_setting("language");
    let language = dictation_language(language.as_ref().and_then(Value::as_str));
    let global = crate::config::read_global_root();
    let (reply, store) = enable_reply(
        mode,
        &key,
        &language,
        global.get("voiceLangHintLastLanguage").and_then(Value::as_str),
        global.get("voiceLangHintShownCount").and_then(Value::as_u64).unwrap_or(0),
    );
    if let Some((shown, code)) = store {
        crate::config::set_global_path(&["voiceLangHintShownCount"], Some(json!(shown)));
        crate::config::set_global_path(&["voiceLangHintLastLanguage"], Some(Value::String(code)));
    }
    reply
}

pub fn keyterms_header<'a>(terms: impl IntoIterator<Item = &'a str>) -> String {
    let mut seen = HashSet::new();
    let mut out = String::new();
    for term in terms {
        let printable: String = term.chars().map(|c| if c == ',' { ' ' } else { c }).filter(|c| (' '..='~').contains(c)).collect();
        let term = printable.split_whitespace().collect::<Vec<_>>().join(" ");
        if term.is_empty() || seen.contains(&term) {
            continue;
        }
        let separator = usize::from(!out.is_empty());
        if out.len() + separator + term.len() > KEYTERMS_BYTES {
            break;
        }
        if separator == 1 {
            out.push(',');
        }
        out.push_str(&term);
        seen.insert(term);
    }
    out
}

fn branch_words(branch: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(branch.len() + 8);
    let mut previous = None;
    for c in branch.chars() {
        if previous.is_some_and(|p: char| p.is_ascii_lowercase()) && c.is_ascii_uppercase() {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    spaced
        .split(|c: char| matches!(c, '-' | '_' | '.' | '/') || c.is_whitespace())
        .filter(|word| (3..=20).contains(&word.encode_utf16().count()))
        .map(str::to_string)
        .collect()
}

pub fn session_keyterms(cwd: &Path) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut add = |term: String| {
        if !terms.contains(&term) {
            terms.push(term);
        }
    };
    if crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() == Ok("claude-vscode") {
        VSCODE_KEYTERMS.iter().for_each(|term| add(term.to_string()));
    }
    BASE_KEYTERMS.iter().for_each(|term| add(term.to_string()));
    if let Some(name) = cwd.file_name().and_then(|name| name.to_str()).filter(|name| (3..=50).contains(&name.encode_utf16().count())) {
        add(name.to_string());
    }
    crate::config::git_branch(cwd).iter().flat_map(|branch| branch_words(branch)).for_each(&mut add);
    terms.truncate(KEYTERMS_MAX);
    terms
}

fn client_platform() -> &'static str {
    match crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() {
        Ok("claude-vscode") => "claude_code_vscode",
        Ok("remote" | "remote_aibo" | "remote_baku" | "remote_cowork" | "remote_desktop" | "remote_mobile" | "remote_projects" | "claude-in-teams") => "claude_code_remote",
        Ok("sdk-cli" | "sdk-ts" | "sdk-py") => "claude_code_sdk",
        Ok("mcp") => "claude_code_mcp",
        Ok("claude-code-github-action") => "claude_code_github_action",
        Ok("local-agent") => "claude_code_local_agent",
        Ok("claude_in_slack") => "claude_in_slack",
        Ok("claude-in-slack") => "claude-in-slack",
        _ => "claude_code_cli",
    }
}

fn forward_interims() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_VOICE_FORWARD_INTERIMS_TYPED")
        || crate::config::growthbook_feature("tengu_brick_follow") == Some(Value::Bool(true))
}

pub fn stream_url(base_api_url: &str, language: &str, forward_interims: bool) -> String {
    let base = base_api_url.replacen("https://", "wss://", 1).replacen("http://", "ws://", 1);
    let typed = if forward_interims { "&forward_interims=typed" } else { "" };
    format!("{base}{STREAM_PATH}?encoding=linear16&sample_rate={SAMPLE_RATE}&channels=1&endpointing_ms=300&utterance_end_ms=1000&language={language}&use_conversation_engine=true{typed}")
}

pub fn stream_headers(token: &str, keyterms: &[String]) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Authorization", format!("Bearer {token}")),
        ("User-Agent", crate::config::user_agent()),
        ("x-app", "cli".to_string()),
        ("anthropic-client-platform", client_platform().to_string()),
    ];
    let terms = keyterms_header(keyterms.iter().map(String::as_str));
    if !terms.is_empty() {
        headers.push(("x-config-keyterms", terms));
    }
    headers
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerFrame {
    Interim(String),
    Endpoint,
    Error(String),
    Ignored,
}

pub fn parse_server_frame(text: &str) -> ServerFrame {
    let Ok(frame) = serde_json::from_str::<Value>(text) else { return ServerFrame::Ignored };
    let field = |name: &str| frame.get(name).and_then(Value::as_str);
    match field("type") {
        Some("TranscriptInterim" | "TranscriptText") => ServerFrame::Interim(field("data").unwrap_or_default().to_string()),
        Some("TranscriptEndpoint") => ServerFrame::Endpoint,
        Some("TranscriptError") => ServerFrame::Error(field("description").or(field("error_code")).unwrap_or("unknown transcription error").to_string()),
        Some("error") => ServerFrame::Error(field("message").map(str::to_string).unwrap_or_else(|| {
            let keys: Vec<&str> = frame.as_object().map(|object| object.keys().map(String::as_str).collect()).unwrap_or_default();
            format!("unstructured error frame (keys: {})", keys.join(", "))
        })),
        _ => ServerFrame::Ignored,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    Ready,
    Transcript { text: String, is_final: bool },
    Error { message: String, fatal: bool },
    Unauthenticated,
    Closed,
}

enum StreamCommand {
    Audio(Vec<u8>),
    Finalize(oneshot::Sender<&'static str>),
    Close,
}

#[derive(Clone, Debug)]
pub struct StreamOptions {
    pub base_api_url: String,
    pub token: Option<String>,
    pub language: String,
    pub keyterms: Vec<String>,
}

pub struct VoiceStream {
    commands: mpsc::UnboundedSender<StreamCommand>,
}

impl VoiceStream {
    pub fn connect(options: StreamOptions) -> (VoiceStream, mpsc::UnboundedReceiver<StreamEvent>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (events, event_receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_stream(options, receiver, events));
        (VoiceStream { commands }, event_receiver)
    }

    pub fn send(&self, pcm: Vec<u8>) {
        let _ = self.commands.send(StreamCommand::Audio(pcm));
    }

    pub async fn finalize(&self) -> &'static str {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(StreamCommand::Finalize(reply)).is_err() {
            return "ws_already_closed";
        }
        answer.await.unwrap_or("ws_already_closed")
    }

    pub fn close(&self) {
        let _ = self.commands.send(StreamCommand::Close);
    }
}

struct Finalizing {
    reply: oneshot::Sender<&'static str>,
    safety: tokio::time::Instant,
    no_data: Option<tokio::time::Instant>,
}

async fn run_stream(options: StreamOptions, mut commands: mpsc::UnboundedReceiver<StreamCommand>, events: mpsc::UnboundedSender<StreamEvent>) {
    let emit = |event: StreamEvent| {
        let _ = events.send(event);
    };
    let token = match options.token {
        Some(token) => Some(token),
        None => {
            if crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").map_or(true, |token| token.trim().is_empty()) {
                crate::oauth::refresh_stored(false).await;
            }
            crate::cloud::claude_ai_token()
        }
    };
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        crate::skills::debug_log_line("[voice_stream] No OAuth token available");
        emit(StreamEvent::Unauthenticated);
        emit(StreamEvent::Closed);
        return;
    };
    let url = stream_url(&options.base_api_url, &options.language, forward_interims());
    let headers = stream_headers(&token, &options.keyterms);
    let (mut reader, mut writer) = match crate::ws::connect(&url, "", &headers).await {
        Ok(parts) => parts,
        Err(error) => {
            let text = error.to_string();
            let status = text.strip_prefix("Unexpected server response: ").and_then(|code| code.parse::<u16>().ok());
            emit(match status {
                Some(status) => StreamEvent::Error { message: format!("WebSocket upgrade rejected with HTTP {status}"), fatal: (400..500).contains(&status) },
                None => StreamEvent::Error { message: format!("Voice stream connection error: {text}"), fatal: false },
            });
            emit(StreamEvent::Closed);
            return;
        }
    };
    // Reads run on their own task: a frame half read is never dropped by
    // the select below.
    let (incoming_tx, mut incoming) = mpsc::unbounded_channel();
    let read_task = tokio::spawn(async move {
        loop {
            let message = reader.next().await.map_err(|error| error.to_string());
            let last = !matches!(message, Ok(crate::ws::Incoming::Text(_) | crate::ws::Incoming::Ping(_)));
            if incoming_tx.send(message).is_err() || last {
                break;
            }
        }
    });
    let _ = writer.text(KEEP_ALIVE).await;
    emit(StreamEvent::Ready);
    let mut keep_alive = tokio::time::interval_at(tokio::time::Instant::now() + KEEP_ALIVE_EVERY, KEEP_ALIVE_EVERY);
    let mut pending = String::new();
    let mut close_sent = false;
    let mut finalize_asked = false;
    let mut finalizing: Option<Finalizing> = None;
    let resolve = |finalizing: &mut Option<Finalizing>, pending: &mut String, reason: &'static str| {
        let Some(done) = finalizing.take() else { return };
        if !pending.is_empty() {
            emit(StreamEvent::Transcript { text: std::mem::take(pending), is_final: true });
        }
        let _ = done.reply.send(reason);
    };
    let promote = |pending: &mut String| {
        if !pending.is_empty() {
            emit(StreamEvent::Transcript { text: std::mem::take(pending), is_final: true });
        }
    };
    loop {
        let safety = finalizing.as_ref().map(|done| done.safety);
        let no_data = finalizing.as_ref().and_then(|done| done.no_data);
        tokio::select! {
            _ = keep_alive.tick() => {
                let _ = writer.text(KEEP_ALIVE).await;
            }
            _ = sleep_until(safety) => resolve(&mut finalizing, &mut pending, "safety_timeout"),
            _ = sleep_until(no_data) => resolve(&mut finalizing, &mut pending, "no_data_timeout"),
            command = commands.recv() => match command {
                Some(StreamCommand::Audio(pcm)) => {
                    if !close_sent && writer.binary(&pcm).await.is_err() {
                        promote(&mut pending);
                        if !finalize_asked {
                            emit(StreamEvent::Error { message: "Voice stream connection error: write failed".into(), fatal: false });
                        }
                        break;
                    }
                }
                Some(StreamCommand::Finalize(reply)) => {
                    if finalize_asked || close_sent {
                        let _ = reply.send("ws_already_closed");
                        continue;
                    }
                    finalize_asked = true;
                    close_sent = true;
                    let now = tokio::time::Instant::now();
                    finalizing = Some(Finalizing { reply, safety: now + FINALIZE_SAFETY, no_data: Some(now + FINALIZE_NO_DATA) });
                    let _ = writer.text(CLOSE_STREAM).await;
                }
                Some(StreamCommand::Close) | None => break,
            },
            message = incoming.recv() => match message {
                Some(Ok(crate::ws::Incoming::Text(text))) => match parse_server_frame(&text) {
                    ServerFrame::Interim(words) => {
                        if close_sent {
                            if let Some(done) = finalizing.as_mut() {
                                done.no_data = None;
                            }
                        }
                        if !words.is_empty() {
                            pending.clone_from(&words);
                            emit(StreamEvent::Transcript { text: words, is_final: false });
                        }
                    }
                    ServerFrame::Endpoint => {
                        promote(&mut pending);
                        if close_sent {
                            resolve(&mut finalizing, &mut pending, "post_closestream_endpoint");
                        }
                    }
                    ServerFrame::Error(message) => {
                        promote(&mut pending);
                        if !finalize_asked {
                            emit(StreamEvent::Error { message, fatal: false });
                        }
                    }
                    ServerFrame::Ignored => {}
                },
                Some(Ok(crate::ws::Incoming::Ping(payload))) => {
                    let _ = writer.pong(&payload).await;
                }
                Some(Ok(crate::ws::Incoming::Close(close))) => {
                    promote(&mut pending);
                    resolve(&mut finalizing, &mut pending, "ws_close");
                    if let Some((code, reason)) = close.filter(|(code, _)| !finalize_asked && *code != 1000 && *code != 1005) {
                        let reason = if reason.is_empty() { String::new() } else { format!(" \u{2014} {reason}") };
                        emit(StreamEvent::Error { message: format!("Connection closed: code {code}{reason}"), fatal: false });
                    }
                    break;
                }
                Some(Err(error)) => {
                    promote(&mut pending);
                    if !finalize_asked {
                        emit(StreamEvent::Error { message: format!("Voice stream connection error: {error}"), fatal: false });
                    }
                    break;
                }
                None => break,
            },
        }
    }
    resolve(&mut finalizing, &mut pending, "ws_close");
    read_task.abort();
    let _ = writer.close().await;
    emit(StreamEvent::Closed);
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    Level(f32),
    Ready,
    Transcript { text: String, is_final: bool },
    StreamError { message: String, fatal: bool },
    Unauthenticated,
    StreamClosed,
    MicrophoneEnded { had_data: bool },
    StartFailed { message: String, hint: Option<String> },
    Finalized,
}

enum SessionCommand {
    Finish,
    Reconnect,
}

pub struct VoiceSession {
    commands: mpsc::UnboundedSender<SessionCommand>,
    pub events: mpsc::UnboundedReceiver<SessionEvent>,
}

impl VoiceSession {
    pub fn start(cwd: PathBuf, language: Option<String>, notify: fn()) -> VoiceSession {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (events, event_receiver) = mpsc::unbounded_channel();
        tokio::spawn(run_session(cwd, language, receiver, events, notify));
        VoiceSession { commands, events: event_receiver }
    }

    pub fn finish(&self) {
        let _ = self.commands.send(SessionCommand::Finish);
    }

    pub fn reconnect(&self) {
        let _ = self.commands.send(SessionCommand::Reconnect);
    }
}

async fn run_session(
    cwd: PathBuf,
    language: Option<String>,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    events: mpsc::UnboundedSender<SessionEvent>,
    notify: fn(),
) {
    let emit = |event: SessionEvent| {
        if events.send(event).is_ok() {
            notify();
        }
    };
    let recorder = match tokio::task::spawn_blocking(recording_availability).await {
        Ok(Ok(recorder)) => recorder,
        Ok(Err(reason)) => return emit(SessionEvent::StartFailed { message: reason, hint: None }),
        Err(_) => return emit(SessionEvent::StartFailed { message: "audio recording isn't available".into(), hint: None }),
    };
    let (chunk_tx, mut chunks) = mpsc::unbounded_channel();
    let mut capture = match Capture::start(recorder, chunk_tx) {
        Ok(capture) => capture,
        Err(error) => {
            crate::skills::debug_log_line(&format!("[voice] Recording failed \u{2014} {error}"));
            return emit(SessionEvent::StartFailed { message: "Couldn't start recording. Check that your microphone is accessible.".into(), hint: None });
        }
    };
    let options = StreamOptions {
        base_api_url: crate::startup_fetch::base_api_url(),
        token: None,
        language: dictation_language(language.as_deref()).code,
        keyterms: session_keyterms(&cwd),
    };
    let (mut stream, mut stream_events) = VoiceStream::connect(options.clone());
    let mut stream_open = true;
    let mut ready = false;
    let mut microphone_open = true;
    let mut had_data = false;
    let mut waiting: Vec<Vec<u8>> = Vec::new();
    loop {
        tokio::select! {
            command = commands.recv() => match command {
                None => break,
                Some(SessionCommand::Finish) => {
                    capture.stop();
                    if ready {
                        stream.finalize().await;
                        while let Ok(event) = stream_events.try_recv() {
                            if let StreamEvent::Transcript { text, is_final } = event {
                                emit(SessionEvent::Transcript { text, is_final });
                            }
                        }
                    }
                    stream.close();
                    return emit(SessionEvent::Finalized);
                }
                Some(SessionCommand::Reconnect) => {
                    stream.close();
                    (stream, stream_events) = VoiceStream::connect(options.clone());
                    stream_open = true;
                    ready = false;
                }
            },
            chunk = chunks.recv(), if microphone_open => match chunk {
                Some(pcm) => {
                    had_data = true;
                    emit(SessionEvent::Level(pcm_level(&pcm)));
                    if ready {
                        stream.send(pcm);
                    } else {
                        waiting.push(pcm);
                    }
                }
                None => {
                    microphone_open = false;
                    emit(SessionEvent::MicrophoneEnded { had_data });
                }
            },
            event = stream_events.recv(), if stream_open => match event {
                Some(StreamEvent::Ready) => {
                    ready = true;
                    let mut frame = Vec::new();
                    for pcm in waiting.drain(..) {
                        if !frame.is_empty() && frame.len() + pcm.len() > COALESCED_FRAME {
                            stream.send(std::mem::take(&mut frame));
                        }
                        frame.extend_from_slice(&pcm);
                    }
                    if !frame.is_empty() {
                        stream.send(frame);
                    }
                    emit(SessionEvent::Ready);
                }
                Some(StreamEvent::Transcript { text, is_final }) => emit(SessionEvent::Transcript { text, is_final }),
                Some(StreamEvent::Error { message, fatal }) => emit(SessionEvent::StreamError { message, fatal }),
                Some(StreamEvent::Unauthenticated) => emit(SessionEvent::Unauthenticated),
                Some(StreamEvent::Closed) | None => {
                    stream_open = false;
                    ready = false;
                    emit(SessionEvent::StreamClosed);
                }
            },
        }
    }
    capture.stop();
    stream.close();
}

const BURST_GAP: u64 = 120;
const HOLD_START: u32 = 5;
const WARMUP_PRINTED: u32 = 2;
const TAP_GAP: u64 = 700;
const TAP_GAP_NOW: u64 = 2_000;
const DOUBLE_TAP: u64 = 300;
const RELEASE: u64 = 200;
const REPEAT_FALLBACK: u64 = 600;
const CHORD_FALLBACK: u64 = 2_000;
const TAP_SILENCE: u64 = 60_000;
const TAP_LIMIT: u64 = 600_000;
const TAP_CONNECT: u64 = 20_000;
const BREAKER_WINDOW: u64 = 10_000;
const BREAKER_FAILURES: usize = 3;
const RETRY_DELAY: u64 = 250;
const LEVELS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoStop {
    pub notice: Option<&'static str>,
    pub cause: StopCause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopCause {
    Limit,
    ConnectionLost,
    MicrophoneLost,
    Prompt,
}

const SILENT_MINUTE: AutoStop = AutoStop { notice: Some("dictation stopped after 1m with no new words"), cause: StopCause::Limit };
const TEN_MINUTES: AutoStop = AutoStop { notice: Some("dictation stopped at its 10m limit"), cause: StopCause::Limit };
const CONNECTION_LOST: AutoStop = AutoStop { notice: Some("dictation stopped: lost the connection"), cause: StopCause::ConnectionLost };
const MICROPHONE_LOST: AutoStop = AutoStop { notice: Some("dictation stopped: lost the microphone"), cause: StopCause::MicrophoneLost };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceKey {
    Talk,
    Cancel,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceAction {
    Anchor { strip: u32 },
    ResetAnchor,
    Start,
    Finish,
    Cancel,
    Reconnect,
    Interim(String),
    Transcript { text: String, kept: bool },
    Submit,
    Notice(&'static str),
    Error(String),
}

pub fn empty_transcript_error(had_audio_signal: bool, connected: bool) -> String {
    if !had_audio_signal {
        let device = match crate::platform::platform() {
            crate::platform::Platform::Macos => Some("System Settings \u{2192} Sound \u{2192} Input"),
            crate::platform::Platform::Windows => Some("Settings \u{2192} System \u{2192} Sound \u{2192} Input"),
            _ => None,
        };
        return match device {
            Some(device) => format!("No audio detected from microphone. Open {device} to pick your microphone, and check that Claude Code or your terminal app has microphone access."),
            None => "No audio detected from microphone. Check that the correct input device is selected and that Claude Code has microphone access.".into(),
        };
    }
    if !connected {
        return "Voice connection failed. Check your network and try again.".into();
    }
    "No speech detected.".into()
}

#[derive(Clone, Debug, Default)]
pub struct VoiceController {
    pub settings: VoiceSettings,
    state: VoiceState,
    warming_up: bool,
    pub awaiting_double_tap: bool,
    burst: u32,
    printed: u32,
    burst_ends: Option<u64>,
    engaged: bool,
    last_tap: Option<u64>,
    tap_start_due: Option<u64>,
    first_tap: Option<u64>,
    submit_due: Option<u64>,
    tap: bool,
    repeat_seen: bool,
    fallback_due: Option<u64>,
    release_due: Option<u64>,
    silence_due: Option<(u64, Option<AutoStop>)>,
    limit_due: Option<u64>,
    retry_due: Option<u64>,
    started: u64,
    words: String,
    heard: bool,
    connected: bool,
    retried: bool,
    transcribed: bool,
    stop: Option<AutoStop>,
    kept: bool,
    levels: VecDeque<f32>,
    failures: VecDeque<u64>,
    hint: Option<String>,
}

impl VoiceController {
    pub fn state(&self) -> VoiceState {
        self.state
    }

    pub fn warming_up(&self) -> bool {
        self.warming_up
    }

    pub fn level(&self) -> Option<f32> {
        (self.state == VoiceState::Recording).then(|| self.levels.back().copied().unwrap_or(0.0))
    }

    pub fn set_settings(&mut self, settings: VoiceSettings) -> Vec<VoiceAction> {
        let mut actions = Vec::new();
        if !settings.enabled && self.state != VoiceState::Idle {
            self.teardown(&mut actions);
        } else if self.tap && settings.mode == VoiceMode::Hold {
            self.finish(Some(AutoStop { notice: None, cause: StopCause::Prompt }), &mut actions);
        }
        self.settings = settings;
        actions
    }

    pub fn key(&mut self, now: u64, key: VoiceKey, bare: bool, empty: bool, at_end: bool) -> (bool, Vec<VoiceAction>) {
        let mut actions = Vec::new();
        if !self.settings.enabled {
            return (false, actions);
        }
        // Any key ends the wait before a tap starts, and the tap clock
        // counts only push-to-talk presses in a row.
        let last = self.last_tap.take();
        self.tap_start_due = None;
        if key == VoiceKey::Cancel && self.state != VoiceState::Idle {
            self.teardown(&mut actions);
            actions.push(VoiceAction::ResetAnchor);
            return (true, actions);
        }
        if self.settings.mode != VoiceMode::Tap && self.awaiting_double_tap {
            if key != VoiceKey::Talk || !bare || !at_end || self.submit_due.is_some() {
                self.clear_double_tap();
            } else if self.state == VoiceState::Idle {
                match self.first_tap {
                    Some(first) if now.saturating_sub(first) <= DOUBLE_TAP => {
                        self.first_tap = None;
                        self.submit_due = Some(now + BURST_GAP);
                        return (true, actions);
                    }
                    Some(_) => self.clear_double_tap(),
                    None => self.first_tap = Some(now),
                }
            }
        }
        if key != VoiceKey::Talk {
            self.end_burst();
            return (false, actions);
        }
        let taken = match self.settings.mode {
            VoiceMode::Tap => self.tap_key(now, last, bare, empty, &mut actions),
            VoiceMode::Hold => self.hold_key(now, bare, &mut actions),
        };
        (taken, actions)
    }

    fn tap_key(&mut self, now: u64, last: Option<u64>, bare: bool, empty: bool, actions: &mut Vec<VoiceAction>) -> bool {
        let first = self.burst == 0;
        if self.state == VoiceState::Idle && first && !empty {
            return false;
        }
        // A tap while the last words come in still types (`noteStrayKey`).
        let taken = !(self.state == VoiceState::Processing && bare && first);
        self.burst += 1;
        self.burst_ends = Some(now + BURST_GAP);
        let idle_first = self.state == VoiceState::Idle && first;
        self.last_tap = if idle_first { last } else { Some(now) };
        if self.state == VoiceState::Recording {
            if first {
                self.tap = false;
                self.finish(None, actions);
            }
        } else if idle_first {
            let gap = last.map_or(u64::MAX, |last| now.saturating_sub(last));
            if gap >= TAP_GAP_NOW {
                self.start_tap(now, actions);
            } else if gap >= TAP_GAP {
                self.tap_start_due = Some(now + BURST_GAP);
            }
        }
        taken
    }

    fn hold_key(&mut self, now: u64, bare: bool, actions: &mut Vec<VoiceAction>) -> bool {
        if self.engaged && self.state != VoiceState::Idle {
            if self.state == VoiceState::Recording {
                self.repeat_seen = true;
                self.fallback_due = None;
                self.release_due = Some(now + RELEASE);
            }
            return true;
        }
        match self.state {
            VoiceState::Recording => return !bare,
            VoiceState::Processing if !bare => return true,
            _ => {}
        }
        let before = self.burst;
        self.burst += 1;
        if !bare || (self.state == VoiceState::Idle && self.burst >= HOLD_START) {
            self.burst = 0;
            self.burst_ends = None;
            self.engaged = true;
            self.warming_up = false;
            let strip = if bare { std::mem::take(&mut self.printed) } else { 0 };
            actions.push(VoiceAction::Anchor { strip });
            self.begin(now, false, actions);
            if self.state == VoiceState::Recording {
                self.fallback_due = Some(now + if bare { REPEAT_FALLBACK } else { CHORD_FALLBACK });
            } else {
                self.engaged = false;
                actions.push(VoiceAction::ResetAnchor);
            }
            return true;
        }
        let taken = before >= WARMUP_PRINTED;
        if !taken {
            self.printed += 1;
        }
        if self.state == VoiceState::Idle && self.burst >= WARMUP_PRINTED {
            self.warming_up = true;
        }
        self.burst_ends = Some(now + BURST_GAP);
        taken
    }

    fn start_tap(&mut self, now: u64, actions: &mut Vec<VoiceAction>) {
        actions.push(VoiceAction::Anchor { strip: 0 });
        self.begin(now, true, actions);
        if self.state == VoiceState::Idle {
            actions.push(VoiceAction::ResetAnchor);
        }
    }

    fn begin(&mut self, now: u64, tap: bool, actions: &mut Vec<VoiceAction>) {
        while self.failures.front().is_some_and(|at| now.saturating_sub(*at) > BREAKER_WINDOW) {
            self.failures.pop_front();
        }
        if self.failures.len() >= BREAKER_FAILURES {
            actions.push(VoiceAction::Error(match &self.hint {
                Some(hint) => format!("{hint} Voice input is paused for a moment."),
                None => "Voice input is failing repeatedly and has been paused. Check your microphone and try again in a moment.".into(),
            }));
            return;
        }
        self.set_state(VoiceState::Recording);
        self.started = now;
        self.words.clear();
        self.repeat_seen = false;
        self.heard = false;
        self.connected = false;
        self.retried = false;
        self.transcribed = false;
        self.levels.clear();
        self.tap = tap;
        if tap {
            self.silence_due = Some((now + TAP_CONNECT, None));
            self.limit_due = Some(now + TAP_LIMIT);
        }
        actions.push(VoiceAction::Start);
    }

    fn finish(&mut self, stop: Option<AutoStop>, actions: &mut Vec<VoiceAction>) {
        if self.state != VoiceState::Recording {
            return;
        }
        self.kept = std::mem::take(&mut self.tap);
        self.stop = stop;
        self.clear_timers();
        self.set_state(VoiceState::Processing);
        actions.push(VoiceAction::Finish);
    }

    fn teardown(&mut self, actions: &mut Vec<VoiceAction>) {
        self.clear_timers();
        self.tap = false;
        self.words.clear();
        self.levels.clear();
        actions.push(VoiceAction::Interim(String::new()));
        actions.push(VoiceAction::Cancel);
        self.set_state(VoiceState::Idle);
    }

    fn clear_timers(&mut self) {
        self.fallback_due = None;
        self.release_due = None;
        self.silence_due = None;
        self.limit_due = None;
        self.retry_due = None;
    }

    fn set_state(&mut self, state: VoiceState) {
        self.state = state;
        if state == VoiceState::Recording {
            self.clear_double_tap();
        } else {
            self.engaged = false;
            self.warming_up = false;
        }
    }

    fn clear_double_tap(&mut self) {
        self.first_tap = None;
        self.submit_due = None;
        self.awaiting_double_tap = false;
    }

    fn end_burst(&mut self) {
        self.burst = 0;
        self.printed = 0;
        self.burst_ends = None;
        self.warming_up = false;
    }

    fn record_failure(&mut self, now: u64, hint: Option<String>) {
        self.failures.push_back(now);
        self.hint = hint;
    }

    pub fn tick(&mut self, now: u64, empty: bool) -> Vec<VoiceAction> {
        let mut actions = Vec::new();
        let due = |at: Option<u64>| at.is_some_and(|at| now >= at);
        if due(self.burst_ends) {
            self.end_burst();
        }
        if due(self.tap_start_due) {
            self.tap_start_due = None;
            if self.state == VoiceState::Idle && self.settings.mode == VoiceMode::Tap && empty {
                self.start_tap(now, &mut actions);
            }
        }
        if due(self.submit_due) {
            self.submit_due = None;
            if self.state == VoiceState::Idle && self.awaiting_double_tap {
                self.awaiting_double_tap = false;
                actions.push(VoiceAction::Submit);
            }
        }
        if self.state != VoiceState::Recording {
            return actions;
        }
        if due(self.fallback_due) {
            self.fallback_due = None;
            if !self.repeat_seen {
                self.repeat_seen = true;
                self.release_due = Some(now + RELEASE);
            }
        }
        if due(self.retry_due) {
            self.retry_due = None;
            actions.push(VoiceAction::Reconnect);
        }
        if due(self.release_due) {
            self.finish(None, &mut actions);
        } else if due(self.limit_due) {
            self.finish(Some(TEN_MINUTES), &mut actions);
        } else if due(self.silence_due.as_ref().map(|(at, _)| *at)) {
            let stop = self.silence_due.take().and_then(|(_, stop)| stop);
            self.finish(stop, &mut actions);
        }
        actions
    }

    pub fn next_due(&self) -> Option<u64> {
        [self.burst_ends, self.tap_start_due, self.submit_due, self.fallback_due, self.release_due, self.limit_due, self.retry_due, self.silence_due.as_ref().map(|(at, _)| *at)]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn event(&mut self, now: u64, event: SessionEvent) -> Vec<VoiceAction> {
        let mut actions = Vec::new();
        match event {
            SessionEvent::Level(level) => {
                if self.state == VoiceState::Recording {
                    self.heard |= level > 0.01;
                    if self.levels.len() >= LEVELS {
                        self.levels.pop_front();
                    }
                    self.levels.push_back(level);
                }
            }
            SessionEvent::Ready => {
                self.connected = true;
                if self.tap && self.state == VoiceState::Recording {
                    self.silence_due = Some((now + TAP_SILENCE, Some(SILENT_MINUTE)));
                }
            }
            SessionEvent::Transcript { text, is_final } => self.transcript(now, &text, is_final, &mut actions),
            SessionEvent::StreamError { message, fatal } => {
                if self.state == VoiceState::Idle {
                    return actions;
                }
                if !fatal && !self.transcribed && self.state == VoiceState::Recording && !self.retried {
                    self.retried = true;
                    self.retry_due = Some(now + RETRY_DELAY);
                    if self.tap {
                        self.silence_due = Some((now + TAP_CONNECT, self.connected.then_some(CONNECTION_LOST)));
                    }
                    return actions;
                }
                if !self.transcribed {
                    self.record_failure(now, None);
                }
                let salvaged = self.words.trim().to_string();
                if !salvaged.is_empty() {
                    actions.push(VoiceAction::Transcript { text: salvaged, kept: self.tap });
                }
                actions.push(VoiceAction::Error(format!("Voice stream error: {message}")));
                self.teardown(&mut actions);
            }
            SessionEvent::Unauthenticated => {
                if self.state != VoiceState::Idle {
                    actions.push(VoiceAction::Error("voice mode needs a claude.ai account \u{b7} /login to sign in".into()));
                    self.teardown(&mut actions);
                }
            }
            SessionEvent::StreamClosed => {
                if self.tap && self.retry_due.is_none() {
                    self.finish(Some(CONNECTION_LOST), &mut actions);
                }
            }
            SessionEvent::MicrophoneEnded { had_data } => {
                if self.state == VoiceState::Recording {
                    if !had_data {
                        self.record_failure(now, None);
                    }
                    let stop = self.tap.then_some(MICROPHONE_LOST);
                    self.finish(stop, &mut actions);
                }
            }
            SessionEvent::StartFailed { message, hint } => {
                if self.state != VoiceState::Idle {
                    self.record_failure(now, hint);
                    actions.push(VoiceAction::Error(message));
                    self.teardown(&mut actions);
                }
            }
            SessionEvent::Finalized => self.finalized(now, &mut actions),
        }
        actions
    }

    fn transcript(&mut self, now: u64, text: &str, is_final: bool, actions: &mut Vec<VoiceAction>) {
        if self.state == VoiceState::Idle {
            return;
        }
        self.transcribed = true;
        self.failures.clear();
        self.hint = None;
        let words = text.trim();
        if self.tap && self.state == VoiceState::Recording && (!is_final || !words.is_empty()) {
            self.silence_due = Some((now + TAP_SILENCE, Some(SILENT_MINUTE)));
        }
        if is_final {
            if words.is_empty() {
                return;
            }
            if !self.words.is_empty() {
                self.words.push(' ');
            }
            self.words.push_str(words);
            actions.push(VoiceAction::Interim(self.words.clone()));
        } else {
            let shown = match (self.words.is_empty(), words.is_empty()) {
                (true, _) => words.to_string(),
                (false, true) => self.words.clone(),
                (false, false) => format!("{} {words}", self.words),
            };
            actions.push(VoiceAction::Interim(shown));
        }
    }

    fn finalized(&mut self, now: u64, actions: &mut Vec<VoiceAction>) {
        if self.state != VoiceState::Processing {
            return;
        }
        let words = std::mem::take(&mut self.words).trim().to_string();
        let stop = self.stop.take();
        let cause = stop.as_ref().map(|stop| stop.cause).filter(|cause| *cause != StopCause::Limit);
        if !words.is_empty() {
            actions.push(VoiceAction::Transcript { text: words.clone(), kept: self.kept });
        }
        if let Some(notice) = stop.and_then(|stop| stop.notice).filter(|_| !words.is_empty() || cause.is_some()) {
            actions.push(VoiceAction::Notice(notice));
        }
        if words.is_empty() && cause.is_none() && now.saturating_sub(self.started) > 2_000 {
            actions.push(VoiceAction::Error(empty_transcript_error(self.heard, self.connected)));
        }
        actions.push(VoiceAction::Interim(String::new()));
        self.levels.clear();
        self.set_state(VoiceState::Idle);
    }

    pub fn prompt_out_of_reach(&mut self, detached: bool) -> Vec<VoiceAction> {
        let mut actions = Vec::new();
        if self.tap {
            let notice = if detached { "dictation stopped: the terminal detached" } else { "dictation stopped: the prompt lost focus" };
            self.finish(Some(AutoStop { notice: Some(notice), cause: StopCause::Prompt }), &mut actions);
        }
        actions
    }

    pub fn prompt_changed(&mut self, cleared: bool) -> Vec<VoiceAction> {
        let mut actions = Vec::new();
        if self.tap {
            let notice = (!cleared).then_some("dictation stopped: the prompt changed");
            self.finish(Some(AutoStop { notice, cause: StopCause::Prompt }), &mut actions);
        }
        actions
    }
}

pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled(mode: VoiceMode) -> VoiceController {
        VoiceController { settings: VoiceSettings { enabled: true, mode, auto_submit: false }, ..VoiceController::default() }
    }

    #[test]
    fn settings_read_the_voice_object_before_the_legacy_flag() {
        let read = |voice: Value, legacy: Option<Value>| VoiceSettings::read(Some(&voice), legacy.as_ref());
        assert!(!read(json!({}), None).enabled);
        assert!(read(json!({}), Some(json!(true))).enabled);
        assert!(!read(json!({"enabled": false}), Some(json!(true))).enabled);
        let tap = read(json!({"enabled": true, "mode": "tap", "autoSubmit": true}), None);
        assert_eq!(tap, VoiceSettings { enabled: true, mode: VoiceMode::Tap, auto_submit: true });
        assert_eq!(read(json!({"mode": "loud"}), None).mode, VoiceMode::Hold);
    }

    #[test]
    fn dictation_language_follows_ult() {
        let code = |text: &str| dictation_language(Some(text));
        let ok = |code: &str| DictationLanguage { code: code.into(), fell_back_from: None };
        assert_eq!(dictation_language(None), ok("en"));
        assert_eq!(code("  "), ok("en"));
        assert_eq!(code("JA"), ok("ja"));
        assert_eq!(code("日本語"), ok("ja"));
        assert_eq!(code("British English"), ok("en"));
        assert_eq!(code("british -  english"), ok("en"));
        assert_eq!(code("Brazilian Portuguese"), ok("pt"));
        assert_eq!(code("Latin American Spanish"), ok("es"));
        assert_eq!(code("Hindi (India)"), ok("hi"));
        assert_eq!(code("Bahasa Indonesia"), ok("id"));
        assert_eq!(code("nb-NO"), ok("no"));
        assert_eq!(code("pt_BR"), ok("pt"));
        assert_eq!(code(" Klingon "), DictationLanguage { code: "en".into(), fell_back_from: Some(" Klingon ".into()) });
        assert_eq!(code("bahasa melayu").code, "en");
    }

    #[test]
    fn voice_on_enables_without_toggling_or_overriding_policy() {
        let mut gate = VoiceGate { listed: true, signed_in: true, ..VoiceGate::default() };
        assert_eq!(decide("on", &gate), VoiceDecision::Enable(VoiceMode::Hold));
        gate.enabled = true;
        assert_eq!(decide(" ON ", &gate), VoiceDecision::Enable(VoiceMode::Hold));
        gate.lock = Some(("policySettings".into(), false));
        assert_eq!(decide("on", &gate), decide("hold", &gate));
    }

    #[test]
    fn voice_command_decides_like_the_reference() {
        let listed = VoiceGate { listed: true, signed_in: true, ..VoiceGate::default() };
        let reply = |text: &str| VoiceDecision::Reply(text.into());
        assert_eq!(decide("", &VoiceGate::default()), reply(NEEDS_CLAUDE_AI));
        assert!(matches!(decide("", &VoiceGate { org_sign_in: true, ..VoiceGate::default() }), VoiceDecision::Reply(text) if text.starts_with("Voice mode needs a claude.ai login")));
        let denied = VoiceGate { signed_in: true, denial: Some("Voice mode is disabled by your organization's policy.".into()), ..VoiceGate::default() };
        assert_eq!(decide("tap", &denied), reply("Voice mode is disabled by your organization's policy."));
        assert_eq!(decide("", &VoiceGate { signed_in: true, ..VoiceGate::default() }), reply("Voice mode isn't available."));
        assert_eq!(decide(" Loud ", &listed), reply("Unknown mode: \"Loud\". Use hold, tap, or off."));
        assert_eq!(decide("", &listed), VoiceDecision::Enable(VoiceMode::Hold));
        assert_eq!(decide("TAP", &listed), VoiceDecision::Enable(VoiceMode::Tap));
        assert_eq!(decide("off", &listed), VoiceDecision::Disable);
        assert_eq!(decide("", &VoiceGate { enabled: true, ..listed.clone() }), VoiceDecision::Disable);
        let locked = |source: &str, value: bool| VoiceGate { lock: Some((source.into(), value)), ..listed.clone() };
        assert_eq!(decide("hold", &locked("policySettings", false)), reply("Voice mode is turned off by enterprise managed settings. Ask your admin to change this."));
        let project = Path::new(".claude").join("settings.json");
        assert_eq!(decide("off", &locked("projectSettings", true)), reply(&format!("Voice mode is turned on by {} in this project. Edit that file to change this.", project.display())));
        assert_eq!(decide("off", &locked("policySettings", false)), VoiceDecision::Disable);
        assert_eq!(decide("tap", &locked("userSettings", false)), VoiceDecision::Enable(VoiceMode::Tap));
    }

    #[test]
    fn enabling_names_the_key_and_the_dictation_language_twice() {
        let en = dictation_language(Some("English"));
        assert_eq!(
            enable_reply(VoiceMode::Hold, "space", &en, None, 0),
            ("Turned on voice mode (hold). Hold space to record. Dictation language: en (/config to change).".into(), Some((1, "en".into())))
        );
        assert_eq!(enable_reply(VoiceMode::Hold, "space", &en, Some("en"), 1).1, Some((2, "en".into())));
        assert_eq!(
            enable_reply(VoiceMode::Tap, "meta+k", &en, Some("en"), 2),
            ("Turned on voice mode (tap). Tap meta+k (with input empty) to start, tap again to send.".into(), None)
        );
        let elvish = dictation_language(Some("Elvish"));
        assert_eq!(
            enable_reply(VoiceMode::Hold, "space", &elvish, Some("en"), 2),
            ("Turned on voice mode (hold). Hold space to record. \"Elvish\" isn't a supported dictation language; using English. Change it in /config.".into(), None)
        );
        assert_eq!(enable_reply(VoiceMode::Hold, "space", &dictation_language(Some("fr")), Some("en"), 2).1, Some((1, "fr".into())));
    }

    #[test]
    fn stream_address_headers_and_keyterms() {
        assert_eq!(
            stream_url("https://api.anthropic.com", "en", false),
            "wss://api.anthropic.com/api/ws/speech_to_text/voice_stream?encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language=en&use_conversation_engine=true"
        );
        assert!(stream_url("http://127.0.0.1:9", "fr", true).starts_with("ws://127.0.0.1:9/api/"));
        assert!(stream_url("http://127.0.0.1:9", "fr", true).ends_with("&language=fr&use_conversation_engine=true&forward_interims=typed"));
        assert_eq!(keyterms_header(["MCP", "MCP", "foo,bar", "tab\there", " a  b ", "caf\u{e9}", ""]), "MCP,foo bar,tabhere,a b,caf");
        let long: Vec<String> = (0..200).map(|i| format!("term{i:03}")).collect();
        let header = keyterms_header(long.iter().map(String::as_str));
        assert!(header.len() <= KEYTERMS_BYTES && header.len() > KEYTERMS_BYTES - 8);
        assert_eq!(branch_words("feature/voiceMode-PTT_fix.v2"), ["feature", "voice", "Mode", "PTT", "fix"]);
        let headers = stream_headers("tok", &["MCP".into(), "worktree".into()]);
        let names: Vec<&str> = headers.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["Authorization", "User-Agent", "x-app", "anthropic-client-platform", "x-config-keyterms"]);
        assert_eq!(headers[0].1, "Bearer tok");
        assert_eq!(headers[4].1, "MCP,worktree");
    }

    #[test]
    fn server_frames_and_levels() {
        assert_eq!(parse_server_frame(r#"{"type":"TranscriptInterim","data":"hi there"}"#), ServerFrame::Interim("hi there".into()));
        assert_eq!(parse_server_frame(r#"{"type":"TranscriptText","data":"x"}"#), ServerFrame::Interim("x".into()));
        assert_eq!(parse_server_frame(r#"{"type":"TranscriptEndpoint"}"#), ServerFrame::Endpoint);
        assert_eq!(parse_server_frame(r#"{"type":"TranscriptError","error_code":"rate"}"#), ServerFrame::Error("rate".into()));
        assert_eq!(parse_server_frame(r#"{"type":"error","code":1}"#), ServerFrame::Error("unstructured error frame (keys: type, code)".into()));
        assert_eq!(parse_server_frame("nope"), ServerFrame::Ignored);
        assert_eq!(pcm_level(&[]), 0.0);
        let quiet = 500i16.to_le_bytes();
        assert!((pcm_level(&[quiet[0], quiet[1], quiet[0], quiet[1]]) - 0.5).abs() < 1e-6);
        let loud = i16::MIN.to_le_bytes();
        assert_eq!(pcm_level(&[loud[0], loud[1]]), 1.0);
    }

    #[test]
    fn hold_starts_on_the_fifth_repeat_and_releases_200ms_after_the_last() {
        let mut voice = enabled(VoiceMode::Hold);
        assert_eq!(voice.key(0, VoiceKey::Talk, true, true, true), (false, vec![]));
        assert_eq!(voice.key(30, VoiceKey::Talk, true, true, true), (false, vec![]));
        assert!(voice.warming_up());
        assert_eq!(voice.key(60, VoiceKey::Talk, true, true, true), (true, vec![]));
        assert_eq!(voice.key(90, VoiceKey::Talk, true, true, true), (true, vec![]));
        assert_eq!(voice.key(120, VoiceKey::Talk, true, true, true), (true, vec![VoiceAction::Anchor { strip: 2 }, VoiceAction::Start]));
        assert_eq!(voice.state(), VoiceState::Recording);
        assert!(!voice.warming_up());
        voice.key(150, VoiceKey::Talk, true, true, true);
        assert!(voice.tick(349, true).is_empty());
        assert_eq!(voice.tick(350, true), vec![VoiceAction::Finish]);
        assert_eq!(voice.state(), VoiceState::Processing);
        voice.event(360, SessionEvent::Transcript { text: "fix the bug".into(), is_final: true });
        assert_eq!(
            voice.event(400, SessionEvent::Finalized),
            vec![VoiceAction::Transcript { text: "fix the bug".into(), kept: false }, VoiceAction::Interim(String::new())]
        );
        voice.key(1_000, VoiceKey::Talk, true, true, true);
        voice.key(1_030, VoiceKey::Talk, true, true, true);
        voice.tick(1_200, true);
        assert_eq!(voice.key(1_300, VoiceKey::Talk, true, true, true), (false, vec![]));
    }

    #[test]
    fn hold_without_repeats_finishes_after_the_fallback() {
        let mut voice = enabled(VoiceMode::Hold);
        assert_eq!(voice.key(0, VoiceKey::Talk, false, true, true), (true, vec![VoiceAction::Anchor { strip: 0 }, VoiceAction::Start]));
        assert!(voice.tick(2_000, true).is_empty());
        assert!(voice.tick(2_199, true).is_empty());
        assert_eq!(voice.tick(2_200, true), vec![VoiceAction::Finish]);
        let actions = voice.event(2_300, SessionEvent::Finalized);
        assert_eq!(actions.len(), 2);
        assert!(matches!(&actions[0], VoiceAction::Error(text) if text.starts_with("No audio detected from microphone.")));
    }

    #[test]
    fn tap_mode_toggles_and_stops_by_itself() {
        let mut voice = enabled(VoiceMode::Tap);
        assert_eq!(voice.key(0, VoiceKey::Talk, true, false, true), (false, vec![]));
        voice.key(5_000, VoiceKey::Other, true, false, true);
        assert_eq!(voice.key(10_000, VoiceKey::Talk, true, true, true), (true, vec![VoiceAction::Anchor { strip: 0 }, VoiceAction::Start]));
        voice.event(10_100, SessionEvent::Ready);
        voice.event(10_200, SessionEvent::Transcript { text: "run the tests now".into(), is_final: true });
        voice.tick(10_400, true);
        assert_eq!(voice.key(11_000, VoiceKey::Talk, true, false, true), (true, vec![VoiceAction::Finish]));
        assert_eq!(voice.event(11_100, SessionEvent::Finalized)[0], VoiceAction::Transcript { text: "run the tests now".into(), kept: false });
        voice.tick(11_200, true);
        assert_eq!(voice.key(11_500, VoiceKey::Talk, true, true, true), (true, vec![]));
        voice.tick(11_700, true);
        assert_eq!(voice.key(12_400, VoiceKey::Talk, true, true, true), (true, vec![]));
        assert_eq!(voice.tick(12_520, true), vec![VoiceAction::Anchor { strip: 0 }, VoiceAction::Start]);
        voice.event(12_600, SessionEvent::Ready);
        voice.event(13_000, SessionEvent::Transcript { text: "hello".into(), is_final: true });
        assert!(voice.tick(72_999, true).is_empty());
        assert_eq!(voice.tick(73_000, true), vec![VoiceAction::Finish]);
        assert_eq!(
            voice.event(73_100, SessionEvent::Finalized),
            vec![
                VoiceAction::Transcript { text: "hello".into(), kept: true },
                VoiceAction::Notice("dictation stopped after 1m with no new words"),
                VoiceAction::Interim(String::new()),
            ]
        );
        voice.tick(80_000, true);
        voice.key(80_000, VoiceKey::Talk, true, true, true);
        voice.event(80_100, SessionEvent::Ready);
        assert_eq!(voice.event(81_000, SessionEvent::StreamClosed), vec![VoiceAction::Finish]);
        assert_eq!(
            voice.event(81_100, SessionEvent::Finalized),
            vec![VoiceAction::Notice("dictation stopped: lost the connection"), VoiceAction::Interim(String::new())]
        );
    }

    #[test]
    fn escape_cancels_and_interim_words_build_on_final_ones() {
        let mut voice = enabled(VoiceMode::Tap);
        voice.key(5_000, VoiceKey::Talk, true, true, true);
        assert_eq!(voice.event(5_100, SessionEvent::Transcript { text: "one".into(), is_final: true }), vec![VoiceAction::Interim("one".into())]);
        assert_eq!(voice.event(5_200, SessionEvent::Transcript { text: " two ".into(), is_final: false }), vec![VoiceAction::Interim("one two".into())]);
        assert_eq!(
            voice.key(5_300, VoiceKey::Cancel, false, false, true),
            (true, vec![VoiceAction::Interim(String::new()), VoiceAction::Cancel, VoiceAction::ResetAnchor])
        );
        assert_eq!(voice.state(), VoiceState::Idle);
        assert_eq!(voice.key(5_400, VoiceKey::Cancel, false, false, true), (false, vec![]));
    }

    #[test]
    fn stream_errors_retry_once_then_trip_the_breaker() {
        let mut voice = enabled(VoiceMode::Tap);
        voice.key(5_000, VoiceKey::Talk, true, true, true);
        assert!(voice.event(5_050, SessionEvent::StreamError { message: "boom".into(), fatal: false }).is_empty());
        assert_eq!(voice.tick(5_300, true), vec![VoiceAction::Reconnect]);
        assert_eq!(
            voice.event(5_400, SessionEvent::StreamError { message: "boom".into(), fatal: false }),
            vec![VoiceAction::Error("Voice stream error: boom".into()), VoiceAction::Interim(String::new()), VoiceAction::Cancel]
        );
        for at in [6_000, 7_000] {
            voice.tick(at, true);
            voice.key(at, VoiceKey::Talk, true, true, true);
            voice.event(at + 10, SessionEvent::StreamError { message: "boom".into(), fatal: true });
        }
        voice.tick(9_000, true);
        let (_, actions) = voice.key(9_000, VoiceKey::Talk, true, true, true);
        assert_eq!(voice.state(), VoiceState::Idle);
        assert!(matches!(&actions[1], VoiceAction::Error(text) if text.starts_with("Voice input is failing repeatedly")));
        voice.tick(15_100, true);
        voice.key(15_100, VoiceKey::Other, true, true, true);
        assert!(voice.key(17_200, VoiceKey::Talk, true, true, true).1.contains(&VoiceAction::Start));
    }

    #[test]
    fn a_double_tap_sends_a_hold_dictation_but_a_held_key_does_not() {
        let mut voice = enabled(VoiceMode::Hold);
        voice.awaiting_double_tap = true;
        assert_eq!(voice.key(0, VoiceKey::Talk, true, false, true), (false, vec![]));
        assert_eq!(voice.key(200, VoiceKey::Talk, true, false, true), (true, vec![]));
        assert_eq!(voice.tick(320, false), vec![VoiceAction::Submit]);
        assert!(!voice.awaiting_double_tap);
        voice.tick(1_000, false);
        voice.awaiting_double_tap = true;
        voice.key(1_000, VoiceKey::Talk, true, false, true);
        voice.key(1_030, VoiceKey::Talk, true, false, true);
        voice.key(1_060, VoiceKey::Talk, true, false, true);
        assert!(!voice.awaiting_double_tap);
        assert!(voice.tick(1_200, false).is_empty());
    }

    #[tokio::test]
    async fn stream_round_trip_over_loopback() {
        use base64::Engine as _;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = oneshot::channel();
        let (audio_tx, audio_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut head = String::new();
            let mut key = String::new();
            loop {
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Sec-WebSocket-Key: ") {
                    key = value.trim().to_string();
                }
                head.push_str(&line);
            }
            let _ = request_tx.send(head);
            let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
            let accept = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
            let reply = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
            socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
            let mut audio_tx = Some(audio_tx);
            let send = |text: &str| {
                let mut frame = vec![0x81, text.len() as u8];
                frame.extend_from_slice(text.as_bytes());
                frame
            };
            loop {
                let mut head = [0u8; 2];
                if socket.read_exact(&mut head).await.is_err() {
                    break;
                }
                let mut mask = [0u8; 4];
                socket.read_exact(&mut mask).await.unwrap();
                let mut payload = vec![0u8; usize::from(head[1] & 0x7f)];
                socket.read_exact(&mut payload).await.unwrap();
                payload.iter_mut().enumerate().for_each(|(index, byte)| *byte ^= mask[index % 4]);
                match head[0] & 0x0f {
                    0x2 => {
                        if let Some(tx) = audio_tx.take() {
                            let _ = tx.send(payload);
                        }
                        socket.get_mut().write_all(&send(r#"{"type":"TranscriptInterim","data":"hello voice"}"#)).await.unwrap();
                    }
                    0x1 if payload == CLOSE_STREAM.as_bytes() => {
                        socket.get_mut().write_all(&send(r#"{"type":"TranscriptEndpoint"}"#)).await.unwrap();
                    }
                    0x8 => break,
                    _ => {}
                }
            }
        });
        let (stream, mut events) = VoiceStream::connect(StreamOptions {
            base_api_url: format!("http://{address}"),
            token: Some("test-token".into()),
            language: "en".into(),
            keyterms: vec!["MCP".into()],
        });
        let wait = Duration::from_secs(5);
        assert_eq!(tokio::time::timeout(wait, events.recv()).await.unwrap(), Some(StreamEvent::Ready));
        let head = request_rx.await.unwrap();
        assert!(head.starts_with("GET /api/ws/speech_to_text/voice_stream?encoding=linear16&"));
        assert!(head.contains("Authorization: Bearer test-token\r\n"));
        assert!(head.contains("x-config-keyterms: MCP\r\n"));
        stream.send(vec![1, 2, 3, 4]);
        assert_eq!(audio_rx.await.unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(
            tokio::time::timeout(wait, events.recv()).await.unwrap(),
            Some(StreamEvent::Transcript { text: "hello voice".into(), is_final: false })
        );
        assert_eq!(tokio::time::timeout(wait, stream.finalize()).await.unwrap(), "post_closestream_endpoint");
        assert_eq!(
            tokio::time::timeout(wait, events.recv()).await.unwrap(),
            Some(StreamEvent::Transcript { text: "hello voice".into(), is_final: true })
        );
        stream.close();
        assert_eq!(tokio::time::timeout(wait, events.recv()).await.unwrap(), Some(StreamEvent::Closed));
        server.abort();
    }
}
