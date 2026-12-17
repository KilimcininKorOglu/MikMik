use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use super::markdown::{ansi_color, Theme};
use super::{panel, App, UiItem};

mod account;
mod auto_mode;
mod advisor;
mod chrome;
mod cloud;
pub(super) mod consent_dialog;
pub(super) mod copy;
mod drafts;
pub(super) mod export;
mod feedback;
pub(super) mod ide;
pub(super) mod ide_install;
mod link_command;
pub(super) mod links;
mod mobile;
mod plugin;
mod plugin_args;
pub(super) mod purchase;
mod remote_env;
mod session_url;
mod tasks;
mod teleport;
mod web_setup;

pub(crate) use plugin::{listing_cost, skill_stats, Owner};
pub(super) use auto_mode::{notice_lines, request_lines};

pub(super) enum MiscPanel {
    Account(account::Dialog),
    Consent(consent_dialog::Dialog),
    AutoMode(auto_mode::Dialog),
    Advisor(advisor::Advisor),
    Chrome(chrome::Chrome),
    Copy(copy::Picker),
    Export(export::Export),
    Ide(ide::IdePicker),
    Tasks(tasks::Tasks, bool),
    Plugin(plugin::Plugin),
    RemoteEnv(remote_env::RemoteEnv),
    SessionUrl(session_url::SessionUrl),
    Fast(super::fast_mode_ui::Dialog),
    Thinking(super::thinking_toggle::Dialog),
    ModelSwitch(super::model_switch_ui::Dialog),
    WebSetup(web_setup::Dialog),
    Teleport(teleport::Teleport),
    RateLimitOptions(super::rate_limit_options::Dialog),
    ProTrialExpired(super::pro_trial::Dialog),
    LinkCommand(link_command::Confirm),
    Goal,
    Mobile(mobile::Dialog),
    Plan(super::plan_command::Dialog),
    Skills(super::skills_panel::Dialog),
    Sandbox(super::sandbox_panel::Dialog),
    Powerup(super::powerup_panel::Dialog),
    FeedbackDrafts(drafts::Panel),
    Feedback(feedback::Dialog),
    Cmd(super::cmd_panels::CmdPanel),
    TuiFeedback(super::tui_switch::OptOut),
    ScrollSpeed(super::scroll_speed::Dialog),
    InstallGithubApp(Box<super::install_github_app::Wizard>),
    DesignLogin(Box<super::design_login::Screen>),
    Btw(super::btw_panel::Panel),
    Diff(super::diff_dialog::Dialog),
    Artifacts(super::artifacts_browser::Dialog),
}

impl MiscPanel {
    fn frame_owner(&self) -> Option<&'static str> {
        Some(match self {
            MiscPanel::Account(_) => "account",
            MiscPanel::AutoMode(_) => "auto-mode",
            MiscPanel::Advisor(_) => "advisor",
            MiscPanel::Chrome(_) => "chrome",
            MiscPanel::Consent(_) => "consent",
            MiscPanel::Copy(_) => "copy",
            MiscPanel::Export(_) => "export",
            MiscPanel::Ide(_) => "ide",
            MiscPanel::Mobile(_) => "mobile",
            MiscPanel::RemoteEnv(_) => "remote-env",
            MiscPanel::Feedback(_) => "feedback",
            _ => return None,
        })
    }
}

struct Close {
    result: Option<String>,
    drop_echo: bool,
}

impl App {
    pub(super) fn misc_command(&mut self, name: &str, args: &str) -> bool {
        match name {
            "/advisor" if crate::commands::open_gated_commands().any(|command| command.name == "/advisor") => {
                let arg = args.trim().to_lowercase();
                if arg.is_empty() {
                    let current = crate::config::advisor_model().map(serde_json::Value::String);
                    self.misc_panel = Some(MiscPanel::Advisor(advisor::Advisor::new(current.as_ref()).for_main(&self.model)));
                    return true;
                }
                let choice = if arg == "unset" { "off".to_string() } else { arg };
                let id = crate::advisor::model_id(&choice);
                let validation = if choice == "off" {
                    Ok(())
                } else {
                    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(
                        crate::model::access::validate_advisor(&self.rt.api, &id)
                    ))
                };
                let text = if let Err(error) = validation {
                    format!("Can't use that advisor model: {error}")
                } else if choice != "off" && !crate::advisor::valid(&id) {
                    if crate::advisor::consent_pending(&id) {
                        crate::advisor::setup_text(&id, false)
                    } else {
                        let options = crate::advisor::offered().into_iter().chain(["off"]).collect::<Vec<_>>().join(", ");
                        format!("{choice} can't be used as an advisor. Options: {options}")
                    }
                } else {
                    let session = self.rt.api.request_scope().ok().map(|scope| scope.session_id().to_string());
                    let cwd = &self.cwd;
                    let save = |value: Option<serde_json::Value>| advisor::save(cwd, value);
                    crate::advisor::set(&choice, &self.model, Some(&save), false, session.as_deref())
                };
                self.items.push(UiItem::DialogResult(text));
                self.effort_announced = None;
            }
            "/skill-doctor" if crate::commands::open_gated_commands().any(|command| command.name == "/skill-doctor") => {
                self.misc_panel = Some(MiscPanel::Plugin(plugin::Plugin::skill_doctor(&self.cwd, &self.model)));
            }
            "/auto-mode-setup" if crate::commands::open_gated_commands().any(|command| command.name == "/auto-mode-setup") => {
                auto_mode::command(self, args);
            }
            "/fast" => super::fast_mode_ui::open(self, args),
            "/output-style" => {
                let (text, switched) = crate::localcmd::output_style_command(&self.cwd, args, self.rt.bare);
                if let Some(style) = switched {
                    self.output_style = Some(style.clone());
                    if !self.rt.bare {
                        self.pending_output_style = Some(style);
                    }
                }
                self.items.push(UiItem::CommandResult(text));
            }
            "/agents" => self.items.push(UiItem::DialogResult(crate::localcmd::agents_text())),
            "/copy" => copy::run(self, args),
            "/export" => {
                if !args.trim().is_empty() {
                    let path = export::target(args, &self.cwd);
                    let text = self.export_text();
                    let result = match export::save(&path, &text, false) {
                        Ok(()) => format!("Conversation exported to {}", path.display()),
                        Err(export::SaveError::Exists(_)) => format!("Couldn't export conversation: {}", export::ALREADY_EXISTS),
                        Err(export::SaveError::Other(message)) => format!("Couldn't export conversation: {message}"),
                    };
                    self.items.push(UiItem::CommandResult(result));
                } else {
                    let first = self.items.iter().find_map(|item| match item {
                        UiItem::User(text) if !text.starts_with('/') => Some(text.to_string()),
                        _ => None,
                    });
                    self.misc_panel = Some(MiscPanel::Export(export::Export::new(first.as_deref())));
                }
            }
            "/ide" if args.trim() == "open" => match ide::IdePicker::open(self.cwd.clone(), self.rt.worktree_session().map(|session| session.worktree_path)) {
                Ok(picker) => self.misc_panel = Some(MiscPanel::Ide(picker)),
                Err(text) => self.items.push(UiItem::CommandResult(text)),
            },
            "/ide" => self.misc_panel = Some(MiscPanel::Ide(ide::IdePicker::new(self.cwd.clone()))),
            "/chrome" if crate::commands::open_gated_commands().any(|command| command.name == "/chrome") => {
                self.misc_panel = Some(MiscPanel::Chrome(chrome::Chrome::new()));
            }
            "/remote-env" if crate::oauth::load().is_some() => {
                self.misc_panel = Some(MiscPanel::RemoteEnv(remote_env::RemoteEnv::new(self.cwd.clone())));
            }
            "/teleport" | "/tp" if crate::commands::open_gated_commands().any(|command| command.name == "/teleport") => {
                self.misc_panel = Some(MiscPanel::Teleport(teleport::Teleport::new(self.cwd.clone())));
            }
            "/web-setup" if crate::commands::open_gated_commands().any(|command| command.name == "/web-setup") => {
                web_setup::open(self);
            }
            "/session" | "/remote" if self.remote_attached() => {
                let url = self.remote.as_ref().map(|viewer| viewer.url.clone()).unwrap_or_default();
                self.misc_panel = Some(MiscPanel::SessionUrl(session_url::SessionUrl::new(url)));
            }
            "/tasks" | "/bashes" => self.open_task_picker(false),
            "/plugin" | "/plugins" | "/marketplace" => match link_command::gate(self.launch_warning.submitted_link(), args) {
                link_command::Gate::Run(from_link) => self.open_plugin_panel(args, from_link),
                link_command::Gate::Refuse(note) => self.items.push(UiItem::CommandResult(note.into())),
                link_command::Gate::Confirm(dialog) => self.misc_panel = Some(MiscPanel::LinkCommand(dialog)),
            },
            "/rate-limit-options" if super::rate_limit_options::available() => super::rate_limit_options::open(self),
            "/pro-trial-expired" => super::pro_trial::open(self),
            "/radio" if crate::commands::builtin_running("cc-plugin-promos") => {
                let opened = links::open_url(links::RADIO_URL);
                self.items.push(UiItem::DialogResult(links::radio_text(opened).to_string()));
            }
            "/diff" if !super::diff_pane::available() && !self.fullscreen => {
                self.misc_panel = Some(MiscPanel::Diff(super::diff_dialog::Dialog::open(self.cwd.clone(), &self.items)));
            }
            "/mobile" | "/ios" | "/android" => {
                self.misc_panel = Some(MiscPanel::Mobile(mobile::Dialog::new()));
            }
            "/skills" => {
                self.misc_panel = Some(MiscPanel::Skills(super::skills_panel::Dialog::new(&self.cwd, &self.model)));
            }
            "/sandbox" => match super::sandbox_panel::command(args) {
                Some(text) => self.items.push(UiItem::StyledResult(text, true)),
                None => self.misc_panel = Some(MiscPanel::Sandbox(super::sandbox_panel::Dialog::new())),
            },
            "/powerup" => {
                self.misc_panel = Some(MiscPanel::Powerup(super::powerup_panel::Dialog::new()));
            }
            "/feedback" | "/bug" | "/share" => {
                let mode = crate::feedback::gate::select(name);
                if name == "/feedback" && args.trim().is_empty()
                    && crate::feedback::gate::drafts_enabled(&self.cwd, &mode)
                {
                    self.misc_panel = Some(MiscPanel::FeedbackDrafts(drafts::Panel::open(self)));
                } else {
                    match mode {
                        crate::feedback::gate::Mode::Disabled { reason } => self.items.push(UiItem::CommandResult(reason)),
                        crate::feedback::gate::Mode::Bundle { whole_transcript, .. } => {
                            self.misc_panel = Some(MiscPanel::Feedback(feedback::Dialog::new(args, true, whole_transcript)));
                        }
                        crate::feedback::gate::Mode::Post => {
                            self.misc_panel = Some(MiscPanel::Feedback(feedback::Dialog::new(args, false, false)));
                        }
                    }
                }
            }
            "/install-slack-app" if crate::commands::open_gated_commands().any(|command| command.name == "/install-slack-app") => {
                cloud::install_slack(self);
            }
            "/install-github-app" if crate::commands::open_gated_commands().any(|command| command.name == "/install-github-app") => {
                match super::install_github_app::open(&self.cwd, self.rt.api.api_key()) {
                    super::install_github_app::Opened::System(text) => self.push_system(text),
                    super::install_github_app::Opened::Wizard(wizard) => self.misc_panel = Some(MiscPanel::InstallGithubApp(wizard)),
                }
            }
            "/voice" if crate::commands::open_gated_commands().any(|command| command.name == "/voice") => {
                cloud::voice(self, args);
            }
            "/brief" if crate::commands::open_gated_commands().any(|command| command.name == "/brief") => {
                cloud::brief(self);
            }
            "/daemon" => cloud::daemon(self),
            "/autofix-pr" if crate::commands::open_gated_commands().any(|command| command.name == "/autofix-pr") => {
                cloud::autofix_pr(self);
            }
            "/cloud-plugins" if crate::commands::open_gated_commands().any(|command| command.name == "/cloud-plugins") => {
                cloud::cloud_plugins(self);
            }
            "/artifacts" if crate::commands::open_gated_commands().any(|command| command.name == "/artifacts") => {
                self.misc_panel = Some(MiscPanel::Artifacts(super::artifacts_browser::Dialog::open(std::sync::Arc::clone(&self.rt))));
            }
            "/ultraplan" if crate::commands::open_gated_commands().any(|command| command.name == "/ultraplan") => {
                cloud::ultraplan(self, args);
            }
            "/scroll-speed" if crate::commands::open_gated_commands().any(|command| command.name == "/scroll-speed") => {
                let dialog = super::scroll_speed::Dialog::open(self.messages.len(), crate::terminal_setup::wheel_sensitivity());
                self.misc_panel = Some(MiscPanel::ScrollSpeed(dialog));
            }
            name if account::available(name) => account::open(self, name),
            _ => return false,
        }
        self.repin();
        true
    }

    fn open_plugin_panel(&mut self, args: &str, from_link: bool) {
        let composer = self.typed_plugin_line.as_deref().filter(|_| !self.remote_attached() && crate::teams::teammate_of(&self.rt).is_none());
        match plugin_args::open(args, from_link, composer, &self.cwd, &self.model) {
            plugin::Opened::Panel(mut panel) => {
                panel.start_directory_load();
                // While the panel is open the classic transcript shows the
                // command under its `plugins` alias.
                if let Some(UiItem::User(echo)) = self.items.last_mut() {
                    if echo == "/plugin" {
                        *echo = "/plugins".into();
                    }
                }
                self.misc_panel = Some(MiscPanel::Plugin(panel));
            }
            plugin::Opened::Done { result, reload } => {
                self.misc_panel = None;
                self.plugin_finished(result, reload);
            }
        }
    }

    fn plugin_finished(&mut self, result: Option<String>, reload: bool) {
        if let Some(text) = result {
            self.items.push(UiItem::CommandResult(text));
        }
        if reload {
            self.items.push(UiItem::User("/reload-plugins".into()));
            self.items.push(UiItem::CommandResult(crate::localcmd::reload_plugins_text(&self.cwd, "", false)));
        }
    }

    fn artifacts_answered(&mut self, outcome: super::artifacts_browser::Outcome) {
        if let Some(MiscPanel::Artifacts(dialog)) = self.misc_panel.as_mut() {
            for note in dialog.take_meta() {
                self.context_pending.push_meta(crate::api::ContentBlock::text(note));
            }
        }
        if let super::artifacts_browser::Outcome::Close(text) = outcome {
            self.misc_panel = None;
            self.push_system(text);
        }
    }

    pub(super) fn misc_key(&mut self, key: KeyEvent) {
        if let Some(owner) = self.misc_panel.as_ref().and_then(MiscPanel::frame_owner) {
            match super::dialog_guide::press(&key, owner) {
                Some(false) => return,
                Some(true) => return self.misc_key(KeyEvent::from(KeyCode::Esc)),
                None => {}
            }
        }
        if matches!(self.misc_panel, Some(MiscPanel::Account(_))) {
            account::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Consent(_))) {
            consent_dialog::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::AutoMode(_))) {
            auto_mode::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Fast(_))) {
            super::fast_mode_ui::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Thinking(_))) {
            super::thinking_toggle::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::ModelSwitch(_))) {
            super::model_switch_ui::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::WebSetup(_))) {
            web_setup::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Teleport(_))) {
            teleport::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::RateLimitOptions(_))) {
            if let Some(upgrade) = super::rate_limit_options::key(self, key) {
                account::open_for_menu(self, upgrade);
            }
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::ProTrialExpired(_))) {
            if let Some(upgrade) = super::pro_trial::key(self, key) {
                account::open_for_trial(self, upgrade);
            }
            return;
        }
        if let Some(MiscPanel::LinkCommand(dialog)) = &self.misc_panel {
            match dialog.key(key) {
                None => return,
                Some(true) => {
                    let args = dialog.args().to_string();
                    self.open_plugin_panel(&args, true);
                }
                Some(false) => {
                    self.misc_panel = None;
                    self.items.push(UiItem::CommandResult(link_command::CANCELLED.into()));
                }
            }
            self.repin();
            return;
        }
        let mobile_close = match self.misc_panel.as_ref() {
            Some(MiscPanel::Mobile(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(close) = mobile_close {
            if close {
                self.misc_panel = None;
                self.repin();
            }
            return;
        }
        let diff_close = match self.misc_panel.as_mut() {
            Some(MiscPanel::Diff(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(outcome) = diff_close {
            if let super::diff_dialog::Outcome::Close(_) = outcome {
                self.misc_panel = None;
                self.repin();
            }
            return;
        }
        let artifacts_key = match self.misc_panel.as_mut() {
            Some(MiscPanel::Artifacts(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(outcome) = artifacts_key {
            self.artifacts_answered(outcome);
            return;
        }
        if let Some(MiscPanel::Skills(dialog)) = self.misc_panel.as_mut() {
            if let Some(text) = dialog.key(key) {
                self.misc_panel = None;
                self.push_system(text);
                self.repin();
            }
            return;
        }
        let sandbox_close = match self.misc_panel.as_mut() {
            Some(MiscPanel::Sandbox(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(close) = sandbox_close {
            // `None`: the dialog stays open (a tab switched, a row moved).
            if let Some(text) = close {
                self.misc_panel = None;
                if !text.is_empty() {
                    self.items.push(UiItem::CommandResult(text));
                }
            }
            self.repin();
            return;
        }
        let powerup_key = match self.misc_panel.as_mut() {
            Some(MiscPanel::Powerup(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(closed) = powerup_key {
            // `None`: the dialog stays open (a lesson opened, a row moved).
            if let Some(text) = closed {
                self.misc_panel = None;
                self.items.push(UiItem::CommandResult(text.to_string()));
            }
            self.repin();
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Btw(_))) {
            self.btw_key(key);
            return;
        }
        let github_key = match self.misc_panel.as_mut() {
            Some(MiscPanel::InstallGithubApp(wizard)) => Some(wizard.key(key)),
            _ => None,
        };
        if let Some(outcome) = github_key {
            if let super::install_github_app::Outcome::Done(text) = outcome {
                self.misc_panel = None;
                self.items.push(UiItem::CommandResult(text));
            }
            self.repin();
            return;
        }
        let design_key = match self.misc_panel.as_mut() {
            Some(MiscPanel::DesignLogin(screen)) => Some(screen.key(key)),
            _ => None,
        };
        if let Some(outcome) = design_key {
            if let super::design_login::Outcome::Done(text) = outcome {
                self.design_login_done(text);
            }
            self.repin();
            return;
        }
        let scroll_speed_key = match self.misc_panel.as_mut() {
            Some(MiscPanel::ScrollSpeed(dialog)) => Some(dialog.key(key)),
            _ => None,
        };
        if let Some(outcome) = scroll_speed_key {
            if let super::scroll_speed::Outcome::Close(text) = outcome {
                self.misc_panel = None;
                super::memory_panel::record_local(self, "scroll-speed", &text);
                self.items.push(UiItem::DialogResult(text));
            }
            self.repin();
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::FeedbackDrafts(_))) {
            drafts::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::TuiFeedback(_))) {
            self.tui_feedback_key(key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Feedback(_))) {
            feedback::key(self, key);
            return;
        }
        if matches!(self.misc_panel, Some(MiscPanel::Plan(_))) {
            if key.code == KeyCode::Esc {
                self.misc_panel = None;
                self.repin();
            }
            return;
        }
        let mut reload_after = false;
        // A review's stop needs the whole session, so it runs once the panel is let go.
        let mut stop_review = None;
        // Enter on an MCP row of `/plugin`'s Installed tab.
        let mut open_mcp = None;
        // Enter on a subagent recorded earlier in the session that can be viewed.
        let mut view_recorded = None;
        let Some(open) = self.misc_panel.as_mut() else { return };
        let close = match open {
            MiscPanel::Account(_) | MiscPanel::Consent(_) | MiscPanel::AutoMode(_) | MiscPanel::Fast(_) | MiscPanel::Thinking(_) | MiscPanel::WebSetup(_)
            | MiscPanel::ModelSwitch(_)
            | MiscPanel::Teleport(_) | MiscPanel::RateLimitOptions(_) | MiscPanel::ProTrialExpired(_) | MiscPanel::LinkCommand(_)
            | MiscPanel::Mobile(_) | MiscPanel::Plan(_) | MiscPanel::Skills(_) | MiscPanel::Sandbox(_)
            | MiscPanel::Powerup(_) | MiscPanel::FeedbackDrafts(_) | MiscPanel::Feedback(_) | MiscPanel::Cmd(_)
            | MiscPanel::TuiFeedback(_) | MiscPanel::ScrollSpeed(_) | MiscPanel::InstallGithubApp(_) | MiscPanel::DesignLogin(_) | MiscPanel::Btw(_) | MiscPanel::Diff(_)
            | MiscPanel::Artifacts(_) => None,
            MiscPanel::Advisor(picker) => match picker.key(key) {
                advisor::Outcome::Stay => None,
                advisor::Outcome::Cancel => Some(Close { result: None, drop_echo: true }),
                advisor::Outcome::Choose(index) => {
                    let session = self.rt.api.request_scope().ok().map(|scope| scope.session_id().to_string());
                    let cwd = &self.cwd;
                    let save = |value: Option<serde_json::Value>| advisor::save(cwd, value);
                    let result = crate::advisor::set(advisor::Advisor::choice(index), &self.model, Some(&save), false, session.as_deref());
                    self.items.push(UiItem::DialogResult(result));
                    Some(Close { result: None, drop_echo: false })
                }
            },
            MiscPanel::Copy(picker) => match picker.key(key) {
                copy::Outcome::Stay => None,
                copy::Outcome::Cancel => Some(Close { result: Some("Copy cancelled".into()), drop_echo: false }),
                copy::Outcome::Choose { text, filename, args, always, write_only } => {
                    let result = copy::complete(self, &args, &text, &filename, always, write_only);
                    Some(Close { result: Some(result), drop_echo: false })
                }
            },
            MiscPanel::Export(dialog) => {
                let result = match dialog.key(key) {
                    export::Outcome::Stay => None,
                    export::Outcome::Cancel => Some("Export cancelled".to_string()),
                    export::Outcome::Copy => {
                        let text = self.export_text();
                        Some(match crate::terminal_io::clipboard::copy_and_report(&text) {
                            Ok(path) => crate::terminal_io::clipboard::export_result(path),
                            Err(error) => format!("Couldn't export conversation: {error}"),
                        })
                    }
                    export::Outcome::Save { name, overwrite } => {
                        let path = export::target(&name, &self.cwd);
                        let text = self.export_text();
                        match export::save(&path, &text, overwrite) {
                            Ok(()) => Some(format!("Conversation exported to {}", export::display_path(&path.display().to_string()))),
                            // The create-only save found the name taken: ask.
                            Err(export::SaveError::Exists(found)) => {
                                if let Some(MiscPanel::Export(dialog)) = self.misc_panel.as_mut() {
                                    dialog.confirm_overwrite(found.display().to_string());
                                }
                                None
                            }
                            Err(export::SaveError::Other(message)) => Some(format!("Couldn't export conversation: {message}")),
                        }
                    }
                };
                result.map(|text| {
                    self.items.push(UiItem::DialogResult(text));
                    Close { result: None, drop_echo: false }
                })
            }
            MiscPanel::Ide(picker) => match picker.key(key) {
                ide::Outcome::Stay => None,
                ide::Outcome::Close(text) => Some(Close { result: Some(text), drop_echo: false }),
                ide::Outcome::CloseStyled(text) => {
                    self.items.push(UiItem::StyledResult(text, false));
                    Some(Close { result: None, drop_echo: false })
                }
                ide::Outcome::System(text) => {
                    self.items.push(UiItem::System(text));
                    Some(Close { result: None, drop_echo: false })
                }
            },
            MiscPanel::Tasks(panel, footer) => match panel.key(key) {
                tasks::Outcome::Stay => None,
                tasks::Outcome::OpenWorkflow(id) => {
                    if !self.workflows.open_live(&self.rt, &id) {
                        panel.stopped(&id);
                    }
                    None
                }
                tasks::Outcome::StopWorkflow(id) => {
                    if crate::workflow::stop_by_user(&self.rt, &id).is_some() {
                        panel.stopped(&id);
                    }
                    None
                }
                tasks::Outcome::Stop(id) => {
                    crate::tools::bash::stop_background(&self.rt, &id);
                    match panel.stopped(&id) {
                        tasks::Outcome::Stay => None,
                        _ => Some(Close { result: None, drop_echo: !*footer }),
                    }
                }
                tasks::Outcome::StopMcp(id) => {
                    if crate::mcp::background::stop(&self.rt, &id).is_some() {
                        match panel.stopped(&id) {
                            tasks::Outcome::Stay => None,
                            _ => Some(Close { result: None, drop_echo: !*footer }),
                        }
                    } else {
                        None
                    }
                }
                tasks::Outcome::StopScheduled(id) => {
                    let removed = crate::tools::extras::cancel_wakeup(&id) || {
                        let mut jobs = self.rt.crons.lock().unwrap();
                        let before = jobs.len();
                        jobs.retain(|job| job.id != id);
                        if jobs.len() != before {
                            crate::bg_rv::in_flight_changed();
                        }
                        jobs.len() != before
                    };
                    if removed {
                        let label = panel.scheduled_label(&id).unwrap_or_default();
                        self.items.push(UiItem::SystemNotice(format!("Stopped scheduled task: {}", super::option_list::truncate(&label, 60))));
                        panel.stopped(&id);
                    }
                    None
                }
                tasks::Outcome::StopGoal => {
                    if let Some((cleared, _)) = crate::goal::clear() {
                        self.items.push(UiItem::SystemNotice(format!("Goal cleared: {}", super::option_list::truncate(&cleared, 60))));
                    }
                    panel.stopped("__goal__");
                    None
                }
                tasks::Outcome::StopReview(id) => {
                    stop_review = Some(id);
                    None
                }
                tasks::Outcome::StopFork(id) => {
                    let label = panel.fork_label(&id).unwrap_or_default();
                    let verb = if crate::bg::stop_job(&id).is_ok() { "Stopped fork" } else { "Couldn't stop fork" };
                    self.items.push(UiItem::SystemNotice(format!("{verb}: {}", super::option_list::truncate(&label, 60))));
                    panel.refresh_forks(tasks::session_forks(&crate::config::config_dir().join("jobs"), &self.session_id, self.lineage.earlier(&self.session_id)));
                    None
                }
                tasks::Outcome::StopSubtask(id) => {
                    if let Some(fork) = self.fork.as_ref().filter(|fork| fork.subtask && fork.agent_id == id) {
                        if let Some(handle) = &fork.handle {
                            if !handle.is_finished() {
                                fork.abort.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                    }
                    None
                }
                tasks::Outcome::ViewAgent { id, name } => match crate::tools::task::recorded_agent_conversation(&self.rt, &id) {
                    Some(conversation) => {
                        view_recorded = Some((id, name, conversation));
                        Some(Close { result: (!*footer).then(|| "Viewing agent".to_string()), drop_echo: false })
                    }
                    None => {
                        panel.refuse(&id);
                        None
                    }
                },
                tasks::Outcome::AnswerMcp => Some(Close { result: None, drop_echo: !*footer }),
                _ if *footer => Some(Close { result: None, drop_echo: false }),
                tasks::Outcome::Closed => Some(Close { result: None, drop_echo: true }),
                tasks::Outcome::Dismissed => Some(Close { result: None, drop_echo: true }),
            },
            MiscPanel::Plugin(plugin) => match plugin.key(key, self.key_burst) {
                plugin::Outcome::Stay => None,
                plugin::Outcome::OpenMcp(name) => {
                    open_mcp = Some(name);
                    None
                }
                plugin::Outcome::Close { result, reload } => {
                    reload_after = reload;
                    Some(Close { result, drop_echo: false })
                }
            },
            MiscPanel::RemoteEnv(dialog) => match dialog.key(key) {
                remote_env::Outcome::Stay => None,
                remote_env::Outcome::Close(result) => Some(Close { result, drop_echo: false }),
            },
            MiscPanel::Chrome(dialog) => match dialog.key(key) {
                chrome::Outcome::Stay => None,
                chrome::Outcome::Close(result) => Some(Close { result, drop_echo: false }),
            },
            MiscPanel::SessionUrl(dialog) => dialog.key(key).then_some(Close { result: None, drop_echo: false }),
            MiscPanel::Goal => (key.code == KeyCode::Esc).then_some(Close { result: None, drop_echo: true }),
        };
        if let Some((id, name, conversation)) = view_recorded {
            super::teams_view::view_recorded(self, &id, &name, conversation);
        }
        if let Some(id) = stop_review {
            if self.ur_stop(&id) {
                if let Some(MiscPanel::Tasks(panel, _)) = self.misc_panel.as_mut() {
                    panel.stopped(&id);
                }
            }
        }
        if let Some(name) = open_mcp {
            if let Some(index) = crate::mcp::ui_servers().iter().position(|server| server.name == name) {
                self.mcp_from_plugin = self.misc_panel.take();
                self.mcp_selection = Some(index);
                self.mcp_detail = true;
                self.mcp_action = 0;
                self.mcp_tools = false;
                self.mcp_tool_detail = false;
                self.panel_top = 0;
                self.panel_prefix = None;
                self.repin();
            }
            return;
        }
        let Some(close) = close else { return };
        let plugin = matches!(self.misc_panel, Some(MiscPanel::Plugin(_)));
        self.hint_at = std::time::Instant::now();
        self.misc_panel = None;
        if plugin {
            if let Some(UiItem::User(echo)) = self.items.last_mut() {
                if echo == "/plugins" {
                    *echo = "/plugin".into();
                }
            }
        }
        if close.drop_echo && matches!(self.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
            self.items.pop();
        }
        // A toggle applied on close reloads the plugins as its own turn.
        self.plugin_finished(close.result, reload_after);
        self.repin();
    }

    pub(super) fn service_ide(&mut self) {
        if let Some(MiscPanel::Ide(picker)) = self.misc_panel.as_mut() {
            if let Some(outcome) = picker.poll() {
                let welcome = picker.take_welcome();
                self.misc_panel = None;
                if let Some((ide, version)) = welcome {
                    self.raise_ide_onboarding(ide, version);
                }
                match outcome {
                    ide::Outcome::Close(text) => self.items.push(UiItem::CommandResult(text)),
                    ide::Outcome::CloseStyled(text) => self.items.push(UiItem::StyledResult(text, false)),
                    ide::Outcome::System(text) => self.items.push(UiItem::System(text)),
                    ide::Outcome::Stay => {}
                }
                self.repin();
            }
        }
        if let Some(MiscPanel::RemoteEnv(dialog)) = self.misc_panel.as_mut() {
            dialog.poll();
        }
        if let Some(MiscPanel::Chrome(dialog)) = self.misc_panel.as_mut() {
            if let Some(chrome::Outcome::Close(result)) = dialog.poll() {
                self.misc_panel = None;
                if let Some(text) = result {
                    self.items.push(UiItem::CommandResult(text));
                }
                self.repin();
            }
        }
        self.service_cmd_panel();
        auto_mode::service(self);
        super::fast_mode_ui::service(self);
        account::service(self);
        consent_dialog::service(self);
        web_setup::service(self);
        self.service_btw();
        let artifacts_answer = match self.misc_panel.as_mut() {
            Some(MiscPanel::Artifacts(dialog)) => Some(dialog.poll()),
            _ => None,
        };
        if let Some(outcome) = artifacts_answer {
            self.artifacts_answered(outcome);
        }
        if let Some(MiscPanel::InstallGithubApp(wizard)) = self.misc_panel.as_mut() {
            if let super::install_github_app::Outcome::Done(text) = wizard.service() {
                self.misc_panel = None;
                self.items.push(UiItem::CommandResult(text));
                self.repin();
            }
        }
        if let Some(MiscPanel::DesignLogin(screen)) = self.misc_panel.as_mut() {
            if let super::design_login::Outcome::Done(text) = screen.service() {
                self.design_login_done(text);
                self.repin();
            }
        }
        teleport::service(self);
        feedback::service(self);
        self.service_tui_feedback();
        drafts::service(self);
        for mention in crate::ide::take_mentions() {
            let before = self.input.cursor.checked_sub(1).and_then(|index| self.input.text.chars().nth(index));
            let text = crate::ide::mention_text(&mention, &self.cwd, before);
            self.input.insert_str(&text);
        }
    }

    pub(super) fn ide_accent(&self) -> Color {
        accents(&self.theme_name).0
    }

    pub(super) fn misc_lines(&self, width: usize, fullscreen: bool, height: usize) -> Vec<Line<'static>> {
        let Some(open) = &self.misc_panel else { return Vec::new() };
        let available = if fullscreen { height } else { height.saturating_sub(1) };
        if let MiscPanel::Copy(picker) = open {
            if available < 7 || width < 30 {
                return picker.compact_lines(width, available, &self.theme);
            }
        }
        // The footer's shell pill opens the dialog in the prompt's place,
        // drawn the classic way in either renderer; `/btw` has no frame.
        let framed = fullscreen && !matches!(open, MiscPanel::Tasks(_, true) | MiscPanel::Btw(_));
        let layout = width;
        let theme = &self.theme;
        let (ide, background) = accents(&self.theme_name);
        let lines = match open {
            MiscPanel::Account(dialog) => dialog.lines(layout, &self.theme_name, theme),
            MiscPanel::Consent(dialog) => dialog.lines(layout, &self.theme_name, theme),
            MiscPanel::AutoMode(dialog) => dialog.lines(layout, theme),
            MiscPanel::Advisor(picker) => picker.lines(layout, theme),
            MiscPanel::Chrome(dialog) => dialog.lines(layout, &self.theme_name, theme),
            MiscPanel::Copy(picker) => picker.lines(layout, available, theme),
            MiscPanel::Export(dialog) => dialog.lines(width, theme),
            MiscPanel::Ide(picker) => picker.lines(layout, ide, theme),
            MiscPanel::Tasks(panel, _) => panel.lines(width, width, background, theme, self.fork.as_ref()),
            MiscPanel::Plugin(plugin) => plugin.lines(layout, fullscreen, height, theme),
            MiscPanel::RemoteEnv(dialog) => dialog.lines(layout, theme.suggestion, theme),
            MiscPanel::SessionUrl(dialog) => dialog.lines(layout, ide, theme),
            MiscPanel::Fast(dialog) => super::fast_mode_ui::lines(dialog, layout, &self.theme_name, &self.model, theme),
            MiscPanel::Thinking(dialog) => super::thinking_toggle::lines(dialog, layout, &self.theme_name, theme),
            MiscPanel::ModelSwitch(dialog) => super::model_switch_ui::lines(dialog, layout, theme),
            MiscPanel::WebSetup(dialog) => dialog.lines(layout, theme),
            MiscPanel::Teleport(dialog) => dialog.lines(layout, theme),
            MiscPanel::RateLimitOptions(dialog) => dialog.lines(layout, theme),
            MiscPanel::ProTrialExpired(dialog) => dialog.lines(layout, theme),
            MiscPanel::LinkCommand(dialog) => dialog.lines(layout, theme),
            MiscPanel::Goal => super::goal_ui::panel_lines(self, layout),
            MiscPanel::Mobile(dialog) => dialog.lines(ide, theme),
            MiscPanel::Plan(dialog) => dialog.lines(layout, ide, theme),
            MiscPanel::Skills(dialog) => dialog.lines(layout, height, theme),
            MiscPanel::Diff(dialog) => dialog.lines(layout, ide, theme),
            MiscPanel::Artifacts(dialog) => {
                let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows as usize);
                dialog.lines(layout, rows, theme)
            }
            MiscPanel::Sandbox(dialog) => dialog.lines(if framed { width } else { layout }, ide, theme),
            MiscPanel::Powerup(dialog) => dialog.lines(layout, theme.accent, theme),
            MiscPanel::FeedbackDrafts(panel) => panel.lines(layout, height, fullscreen, theme),
            MiscPanel::Feedback(dialog) => dialog.lines(layout, theme),
            MiscPanel::Cmd(dialog) => self.cmd_panel_lines(dialog, layout, height),
            MiscPanel::TuiFeedback(dialog) => dialog.lines(width, theme),
            MiscPanel::InstallGithubApp(wizard) => wizard.lines(layout, theme),
            MiscPanel::DesignLogin(screen) => screen.lines(layout, theme, fullscreen),
            MiscPanel::Btw(panel) => {
                let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows as usize);
                panel.lines(width, rows, fullscreen, theme)
            }
            MiscPanel::ScrollSpeed(dialog) => {
                let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows as usize);
                dialog.lines(layout, rows, theme)
            }
        };
        if let MiscPanel::Advisor(picker) = open {
            let available = if fullscreen { height } else { height.saturating_sub(1) };
            if width < 25 || lines.len() + 1 > available {
                return picker.compact_lines(width, available, theme);
            }
        }
        if let MiscPanel::TuiFeedback(dialog) = open {
            let mut lines = lines;
            if framed && !dialog.switching() {
                if let Some(rule) = lines.first_mut() {
                    *rule = Line::from("\u{2594}".repeat(width));
                }
            }
            return lines;
        }
        if let (MiscPanel::Sandbox(_), true) = (open, framed) {
            let mut lines = lines;
            if let Some(rule) = lines.first_mut() {
                *rule = Line::from("\u{2594}".repeat(width));
            }
            return super::sandbox_panel::clip_to_screen(lines, width, height, theme);
        }
        if let (MiscPanel::Export(dialog), true) = (open, framed) {
            // `/export` keeps its classic margins under the `▔` rule, which
            // takes the dialog's own colour.
            let mut lines = lines;
            let style = dialog.rule_color(theme).map_or_else(Style::default, |color| Style::default().fg(color));
            if let Some(rule) = lines.first_mut() {
                *rule = Line::from(Span::styled("\u{2594}".repeat(width), style));
            }
            return lines;
        }
        if framed {
            panel::fullscreen_frame(lines, width, theme)
        } else {
            lines
        }
    }

    fn running_shell_count(&self) -> usize {
        self.rt.running_task_count("local_bash")
    }

    pub(super) fn footer_tasks_available(&self) -> bool {
        self.running_shell_count() > 0 || crate::mcp::background::task_count(&self.session_id) > 0
    }

    pub(super) fn shell_pill(&self) -> Option<(String, Style)> {
        let running = self.rt.running_tasks();
        let monitors = crate::goal_checkin::running_tasks(&self.rt);
        // An MCP task is in the runtime's list and the MCP registry both;
        // it counts once, from the registry, which knows its question.
        let mut tasks: Vec<super::agents_panel::PillTask> = running
            .iter()
            .filter(|task| task.task_type != crate::mcp::background::TASK_TYPE && !self.rt.observers.is_observer_agent(Some(&task.task_id)))
            .map(|task| super::agents_panel::PillTask {
                kind: &task.task_type,
                monitor: task.task_type == "local_bash" && monitors.iter().any(|view| view.id == task.task_id && view.label == "monitor"),
                ..Default::default()
            })
            .collect();
        for row in crate::mcp::background::task_rows(&self.session_id) {
            let open_question = row.questions.as_ref().is_some_and(|questions| questions.waiting());
            tasks.push(super::agents_panel::PillTask { kind: "mcp_task", open_question, ..Default::default() });
        }
        let scheduled = self.rt.crons.lock().unwrap().len() + usize::from(crate::tools::extras::pending_wakeup().is_some());
        let text = footer_pill(&tasks, scheduled)?;
        let mut style = Style::default().fg(accents(&self.theme_name).1);
        if self.shells_focused {
            style = style.add_modifier(Modifier::REVERSED);
        }
        Some((text, style))
    }

    pub(super) fn mcp_question_waiting(&self) -> bool {
        crate::mcp::background::task_rows(&self.session_id).iter()
            .any(|row| row.questions.as_ref().is_some_and(|questions| questions.waiting()))
    }

    pub(super) fn open_footer_tasks(&mut self) {
        self.shells_focused = false;
        self.open_task_picker(true);
    }

    fn open_task_picker(&mut self, footer: bool) {
        let workflows = self.rt.running_tasks().into_iter().filter(|task| task.task_type == "local_workflow").collect();
        let now_ms = crate::transcript::now_millis() as i64;
        let mut scheduled: Vec<tasks::Scheduled> = self.rt.crons.lock().unwrap().iter().map(|job| tasks::Scheduled::from_job(job, now_ms)).collect();
        if let Some((id, prompt, scheduled_for)) = crate::tools::extras::pending_wakeup() {
            scheduled.push(tasks::Scheduled::from_wakeup(id, &prompt, scheduled_for, now_ms));
        }
        let goal = crate::goal::active().map(|goal| tasks::Goal {
            condition: goal.condition,
            state: if self.streaming { tasks::GoalState::Active } else { tasks::GoalState::Waiting },
        });
        let running: Vec<String> = self.rt.running_tasks().into_iter().map(|task| task.task_id).collect();
        let history = crate::config::project_dir(&self.cwd).join(&self.session_id).join("subagents");
        let mut panel = tasks::Tasks::new(self.background_shells(), self.background_subtask(), self.background_mcp(), workflows)
            .with_session_rows(scheduled, goal, tasks::session_forks(&crate::config::config_dir().join("jobs"), &self.session_id, self.lineage.earlier(&self.session_id)))
            .with_reviews(self.ur_rows().into_iter().map(|(id, progress)| tasks::Review { id, progress }).collect())
            .with_history(&history, &running);
        panel.set_viewport(crossterm::terminal::size().map(|(_, rows)| rows as usize).unwrap_or(24), self.fullscreen);
        if let Some(id) = panel.initial_workflow().map(str::to_owned) {
            if self.workflows.open_live(&self.rt, &id) {
                return;
            }
            panel.stopped(&id);
        }
        self.misc_panel = Some(MiscPanel::Tasks(panel, footer));
    }

    fn background_mcp(&self) -> Vec<crate::mcp::background::TaskRow> {
        crate::mcp::background::task_rows(&self.session_id)
    }

    pub(super) fn observe_mcp_tasks(&mut self) {
        if matches!(self.misc_panel, Some(MiscPanel::Tasks(..))) {
            let rows = self.background_mcp();
            if let Some(MiscPanel::Tasks(panel, _)) = &mut self.misc_panel {
                panel.observe_mcp(rows);
            }
        }
    }

    pub(super) fn poll_session_forks(&mut self) {
        if let Some(MiscPanel::Tasks(panel, _)) = &mut self.misc_panel {
            if panel.forks_due() {
                panel.refresh_forks(tasks::session_forks(&crate::config::config_dir().join("jobs"), &self.session_id, self.lineage.earlier(&self.session_id)));
            }
        }
    }

    fn background_subtask(&self) -> Option<tasks::Subtask> {
        self.fork.as_ref().filter(|fork| fork.subtask).map(|fork| tasks::Subtask {
            id: fork.agent_id.clone(),
            label: fork.label.clone(),
            prompt: fork.prompt.clone(),
            started: fork.started,
            model: fork.rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone(),
            effort: Some(fork.rt.effort.lock().unwrap_or_else(|error| error.into_inner()).clone()).filter(|level| !level.is_empty()),
            agent_type: super::fork_progress::SUBTASK_AGENT_TYPE.to_string(),
            tokens: fork.progress.tokens(),
            tool_uses: fork.progress.tool_uses(),
        })
    }

    fn background_shells(&self) -> Vec<tasks::Shell> {
        let dir = self.rt.tasks_dir();
        let mut shells: Vec<(u64, tasks::Shell)> = self
            .rt
            .running_tasks()
            .into_iter()
            .filter(|task| task.task_type == "local_bash")
            .filter_map(|task| {
                self.items.iter().find_map(|item| match item {
                    UiItem::Tool { name, input, result_json: Some(result), running_at, blink_at, .. }
                        if name == "Bash"
                            && result.get("backgroundTaskId").and_then(serde_json::Value::as_str)
                                == Some(task.task_id.as_str()) =>
                    {
                        let started = crate::tools::bash::background_started(&task.task_id).unwrap_or(0);
                        Some((started, tasks::Shell {
                            id: task.task_id.clone(),
                            command: input.get("command").and_then(serde_json::Value::as_str)?.to_string(),
                            description: input.get("description").and_then(serde_json::Value::as_str).map(str::to_string),
                            started: running_at.unwrap_or(*blink_at),
                            output: dir.join(format!("{}.output", task.task_id)),
                        }))
                    }
                    _ => None,
                })
            })
            .collect();
        shells.sort_by(|a, b| b.0.cmp(&a.0));
        shells.into_iter().map(|(_, shell)| shell).collect()
    }

    fn export_text(&mut self) -> String {
        const WIDTH: u16 = 80;
        let echo = self.items.pop();
        let lines = self.chat_lines(WIDTH);
        let has_reply = self.items.iter().any(|item| matches!(item, UiItem::Assistant { .. }));
        if let Some(echo) = echo {
            self.items.push(echo);
        }
        let rows = render_rows(lines, WIDTH);
        let Some(start) = rows.iter().position(|row| row.contains("Dario Code v") || row.contains("Claude Code v")) else {
            return String::new();
        };
        let mut header: Vec<String> = rows[start..].iter().take(3).cloned().collect();
        let shown = crate::prompt::model_display_name(&self.model_display_id);
        let effort = match self.effort.as_deref() {
            Some(level) if level != "auto" => format!(" with {level} effort"),
            _ => String::new(),
        };
        let model = self.export_model(has_reply);
        if let Some(row) = header.get_mut(1) {
            *row = row.replacen(&format!("{shown}{effort}"), &crate::prompt::model_display_name(&model), 1);
        }
        let mut rest: Vec<String> = rows.into_iter().skip(start + header.len()).collect();
        while rest.last().is_some_and(String::is_empty) {
            rest.pop();
        }
        format!("{}\n{}", header.join("\n"), rest.join("\n"))
    }

    fn export_model(&self, has_reply: bool) -> String {
        let path = self.rt.session.lock().ok().and_then(|session| session.as_ref().map(|s| s.path.clone()));
        let recorded = path.and_then(|path| std::fs::read_to_string(path).ok()).and_then(|text| {
            text.lines().rev().find_map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).ok()?;
                if record.get("type")?.as_str()? != "assistant" {
                    return None;
                }
                let model = record.pointer("/message/model")?.as_str()?;
                (model != "<synthetic>").then(|| model.to_string())
            })
        });
        match recorded {
            Some(model) => model,
            None if has_reply => self.model.clone(),
            None => crate::agent::default_model(),
        }
    }
}

fn footer_pill(tasks: &[super::agents_panel::PillTask], scheduled: usize) -> Option<String> {
    let rowless: Vec<super::agents_panel::PillTask> = tasks
        .iter()
        .filter(|task| !matches!(task.kind, "local_agent" | "in_process_teammate" | "local_workflow"))
        .cloned()
        .collect();
    let waits_on_person = rowless
        .iter()
        .any(|task| task.open_question || task.kind == "remote_agent" && matches!(task.ultraplan, Some(Some(_))));
    if waits_on_person || rowless.iter().all(|task| task.artifact_monitor) {
        return super::agents_panel::pill_with(&rowless, &[], 0);
    }
    super::agents_panel::pill_with(tasks, &[], scheduled)
}

#[cfg(test)]
mod footer_pill_tests {
    use crate::tui::agents_panel::PillTask;

    #[test]
    fn the_footer_count_takes_in_scheduled_tasks_beside_running_ones() {
        let shell = PillTask { kind: "local_bash", ..Default::default() };
        let agent = PillTask { kind: "local_agent", ..Default::default() };
        let artifact = PillTask { kind: "monitor_ws", artifact_monitor: true, ..Default::default() };
        assert_eq!(super::footer_pill(&[shell.clone()], 0).as_deref(), Some("1 shell"));
        assert_eq!(super::footer_pill(&[shell, agent.clone()], 2).as_deref(), Some("4 background tasks"));
        assert_eq!(super::footer_pill(&[agent], 2), None);
        assert_eq!(super::footer_pill(&[artifact], 2).as_deref(), Some("1 Artifact comment monitor"));
    }

    #[test]
    fn a_task_waiting_on_a_person_keeps_scheduled_tasks_and_panel_rows_out_of_the_count() {
        let agent = PillTask { kind: "local_agent", ..Default::default() };
        let asking = PillTask { kind: "mcp_task", open_question: true, ..Default::default() };
        let calling = PillTask { kind: "mcp_task", ..Default::default() };
        let planning = PillTask { kind: "remote_agent", ultraplan: Some(Some("needs_input")), ..Default::default() };
        assert_eq!(super::footer_pill(&[agent.clone(), calling.clone()], 2).as_deref(), Some("4 background tasks"));
        assert_eq!(super::footer_pill(&[agent.clone(), asking, calling], 2).as_deref(), Some("2 MCP tasks"));
        let plan = super::footer_pill(&[agent, planning.clone()], 3);
        assert_eq!(plan, super::super::agents_panel::pill(&[planning]));
    }
}

pub(crate) fn auto_mode_setup_blocked(bare: bool) -> Option<&'static str> {
    const NOT_SIGNED_IN: &str = "Auto-mode setup needs a signed-in account to scan your environment, and this session isn\u{2019}t signed in. Run /login, then re-run /auto-mode-setup.";
    const LOGIN_EXPIRED: &str = "Auto-mode setup needs a signed-in account to scan your environment, and this session\u{2019}s login has expired and couldn\u{2019}t be renewed. Run /login to sign in again, then re-run /auto-mode-setup.";
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    if bare || crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some() || crate::tips::provider() != "firstParty" {
        return None;
    }
    if set("ANTHROPIC_AUTH_TOKEN")
        || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR")
        || set("CLAUDE_CODE_OAUTH_TOKEN")
        || crate::config::env_key_approved()
        || crate::config::settings_sources().iter().any(|(_, source)| source.get("apiKeyHelper").is_some_and(|helper| helper.is_string()))
    {
        return None;
    }
    let headers = crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default();
    if headers
        .lines()
        .any(|line| line.split_once(':').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("authorization")))
    {
        return None;
    }
    match crate::oauth::load() {
        Some(stored) if stored.scopes.iter().any(|scope| scope == "user:inference") => {
            let lapsed = stored.expires_at.is_some_and(|at| chrono::Utc::now().timestamp_millis() >= at);
            (lapsed && stored.refresh_token.is_none()).then_some(LOGIN_EXPIRED)
        }
        _ if crate::oauth::refresh_token_blank() => Some(LOGIN_EXPIRED),
        _ => Some(NOT_SIGNED_IN),
    }
}

fn accents(theme: &str) -> (Color, Color) {
    match crate::system_theme::resolve(theme) {
        "light-ansi" => (ansi_color("blueBright"), ansi_color("cyan")),
        "dark-ansi" => (ansi_color("blue"), ansi_color("cyanBright")),
        "light" | "light-daltonized" => (Color::Rgb(71, 130, 200), Color::Rgb(0, 153, 153)),
        _ => (Color::Rgb(71, 130, 200), Color::Rgb(0, 204, 204)),
    }
}

fn render_rows(lines: Vec<Line<'static>>, width: u16) -> Vec<String> {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::{Paragraph, Widget, Wrap};
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let height = paragraph.line_count(width).min(u16::MAX as usize) as u16;
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    paragraph.render(area, &mut buffer);
    (0..height)
        .map(|y| {
            let mut row = String::new();
            let mut keep = 0;
            let mut x = 0;
            while x < width {
                let cell = &buffer[(x, y)];
                let symbol = cell.symbol();
                row.push_str(symbol);
                if cell.bg != Color::Reset || !symbol.trim().is_empty() {
                    keep = row.len();
                }
                x = x.saturating_add(symbol.width().max(1) as u16);
            }
            row.truncate(keep);
            row
        })
        .collect()
}

pub(super) fn head(width: usize, title: &str, accent: Color) -> Vec<Line<'static>> {
    vec![
        Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(accent))),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(title.to_string(), Style::default().fg(accent).add_modifier(Modifier::BOLD)),
        ]),
    ]
}

fn wrapped(out: &mut Vec<Line<'static>>, indent: &str, text: &str, cap: usize, style: Style) {
    for row in wrap(text, cap) {
        out.push(Line::from(vec![Span::raw(indent.to_string()), Span::styled(row, style)]));
    }
}

pub(super) fn hint(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![Span::raw("  "), Span::styled(text.to_string(), theme.dim_style())])
}

pub(super) fn guide(text: &str, escape: super::dialog_guide::Escape, theme: &Theme) -> Line<'static> {
    hint(&super::dialog_guide::guide(text.to_string(), escape), theme)
}

pub(super) fn result_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    result_lines_with(text, width, theme, false)
}

pub(super) fn result_lines_with(text: &str, width: usize, theme: &Theme, nbsp_gutter: bool) -> Vec<Line<'static>> {
    if (text == "session running" || text.starts_with("session running \u{b7} ")
        || text == "session waiting for a prompt" || text.starts_with("session waiting for a prompt \u{b7} "))
        && !text.contains('\n')
    {
        let fields: Vec<&str> = text.split(" \u{b7} ").collect();
        if matches!(fields.first(), Some(&"session running" | &"session waiting for a prompt")) {
            let id_at = fields.iter().rposition(|part| {
                part.len() == 8 && part.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
            let name_end = id_at.unwrap_or(fields.len());
            let mut state = fields[0];
            let mut name = (name_end > 1).then(|| fields[1..name_end].join(" \u{b7} "));
            let mut id = id_at.map(|index| fields[index]);
            let chips = id_at.map_or(&fields[fields.len()..], |index| &fields[index + 1..]);
            let cap = width.saturating_sub(5);
            let card_width = |state: &str, name: Option<&str>, id: Option<&str>| {
                state.width() + name.map_or(0, |name| 3 + name.width())
                    + id.map_or(0, |id| 3 + id.width())
                    + chips.iter().map(|chip| 3 + chip.width()).sum::<usize>()
            };
            if card_width(state, name.as_deref(), id) > cap && state == "session waiting for a prompt" {
                state = "session waiting";
            }
            if card_width(state, name.as_deref(), id) > cap && name.is_some() && id.is_some() {
                id = None;
            }
            if let Some(label) = name.as_mut() {
                let used = card_width(state, None, id);
                let room = cap.saturating_sub(used + 3);
                let room = if label.width() > 20 { room.max(20) } else { room };
                if room > 0 && label.width() > room {
                    *label = super::truncate_width(label, room);
                }
            }
            let said = crate::terminal_io::screen_reader::spoken;
            let mut spans = vec![note_gutter(true, theme).patch_style(said("fork:")), Span::styled(state.to_string(), theme.dim_style())];
            if let Some(label) = name.as_deref().or(id) {
                spans.push(Span::styled(" \u{b7} ", theme.dim_style()));
                let bold = Style::default().add_modifier(Modifier::BOLD);
                match label.split_once('\u{2442}') {
                    Some((before, after)) => spans.extend([
                        Span::styled(before.to_string(), bold),
                        Span::styled("\u{2442}", bold.patch(said("of"))),
                        Span::styled(after.to_string(), bold),
                    ]),
                    None => spans.push(Span::styled(label.to_string(), bold)),
                }
            }
            if name.is_some() {
                if let Some(id) = id {
                    spans.push(Span::styled(format!(" \u{b7} {id}"), theme.dim_style()));
                }
            }
            if !chips.is_empty() {
                spans.push(Span::styled(format!(" \u{b7} {}", chips.join(" \u{b7} ")), theme.dim_style()));
            }
            return vec![Line::from(spans)];
        }
    }
    let cap = width.saturating_sub(5).max(1);
    let mut out: Vec<Line<'static>> = Vec::new();
    for line in text.lines() {
        push_cell_rows(&mut out, &inline_cells(line, theme), cap, theme, nbsp_gutter);
    }
    out
}

fn inline_cells(line: &str, theme: &Theme) -> Vec<(char, Style)> {
    let code = Style::default().fg(theme.code);
    let chars: Vec<char> = line.chars().collect();
    let mut cells = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '`' {
            if let Some(close) = (index + 1..chars.len()).find(|&at| chars[at] == '`') {
                cells.extend(chars[index + 1..close].iter().map(|ch| (*ch, code)));
                index = close + 1;
                continue;
            }
        }
        cells.push((chars[index], Style::default()));
        index += 1;
    }
    cells
}

fn push_cell_rows(
    out: &mut Vec<Line<'static>>,
    cells: &[(char, Style)],
    cap: usize,
    theme: &Theme,
    nbsp_gutter: bool,
) {
    let plain: String = cells.iter().map(|(ch, _)| *ch).collect();
    // Rows are the line's characters in order, less the spaces wrapping
    // drops and plus a list row's indent; each takes the style of the
    // character it shows.
    let mut cursor = 0;
    for (index, (indent, row)) in note_rows(&plain, cap).into_iter().enumerate() {
        // A whitespace-only row wraps to two rows in the paragraph
        // renderer, so a blank line is drawn empty.
        if row.is_empty() && indent == 0 && !out.is_empty() {
            out.push(Line::default());
            continue;
        }
        let gutter = if nbsp_gutter && out.is_empty() && index == 0 {
            Span::styled("  \u{23bf} \u{a0}", theme.dim_style())
        } else {
            note_gutter(out.is_empty(), theme)
        };
        let hidden = crate::terminal_io::screen_reader::spoken(crate::terminal_io::screen_reader::HIDDEN);
        let mut spans = vec![gutter.patch_style(hidden)];
        if indent > 0 {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        let mut run = String::new();
        let mut run_style = Style::default();
        for ch in row.chars() {
            let mut style = Style::default();
            while let Some(&(cell, cell_style)) = cells.get(cursor) {
                cursor += 1;
                if cell == ch {
                    style = cell_style;
                    break;
                }
            }
            if style != run_style && !run.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut run), run_style));
            }
            run_style = style;
            run.push(ch);
        }
        if !run.is_empty() {
            spans.push(Span::styled(run, run_style));
        }
        out.push(Line::from(spans));
    }
}

fn marker_width(line: &str) -> usize {
    if line.starts_with("- ") {
        return 2;
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    let rest = line.get(digits..).unwrap_or_default();
    if digits > 0 && (rest.starts_with(". ") || rest.starts_with(") ")) { digits + 2 } else { 0 }
}

fn note_rows(line: &str, cap: usize) -> Vec<(usize, String)> {
    let mut rows = wrap_ansi(line, cap, false);
    let marker = marker_width(line);
    if marker == 0 || rows.len() < 2 {
        return rows.into_iter().map(|row| (0, row)).collect();
    }
    let rest = rows.split_off(1).join("");
    rows.into_iter()
        .map(|row| (0, row))
        .chain(
            wrap_ansi(rest.trim_start(), cap.saturating_sub(marker).max(1), false)
                .into_iter()
                .map(|row| (marker, row)),
        )
        .collect()
}

fn note_gutter(first: bool, theme: &Theme) -> Span<'static> {
    if first {
        Span::styled("  \u{23bf}  ", theme.dim_style())
    } else {
        Span::raw("     ")
    }
}

pub(super) fn styled_result_lines(text: &str, width: usize, theme: &Theme, nbsp_gutter: bool) -> Vec<Line<'static>> {
    let cap = width.saturating_sub(5).max(1);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut pen = Style::default();
    for line in text.lines() {
        push_cell_rows(&mut out, &sgr_cells(line, &mut pen, theme), cap, theme, nbsp_gutter);
    }
    out
}

fn sgr_cells(line: &str, pen: &mut Style, theme: &Theme) -> Vec<(char, Style)> {
    let mut cells = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            if ch == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
            }
            cells.push((ch, if ch == ' ' { Style::default() } else { *pen }));
            continue;
        }
        if chars.next_if_eq(&'[').is_none() {
            chars.next();
            continue;
        }
        let mut params = String::new();
        let mut last = None;
        for next in chars.by_ref() {
            if ('@'..='~').contains(&next) {
                last = Some(next);
                break;
            }
            params.push(next);
        }
        if last == Some('m') {
            apply_sgr(pen, &params, theme);
        }
    }
    cells
}

fn apply_sgr(pen: &mut Style, params: &str, theme: &Theme) {
    const BASIC: [Color; 8] =
        [Color::Black, Color::Red, Color::Green, Color::Yellow, Color::Blue, Color::Magenta, Color::Cyan, Color::Gray];
    const BRIGHT: [Color; 8] = [
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
    ];
    let codes: Vec<u16> = params.split(';').map(|code| code.parse().unwrap_or(0)).collect();
    let byte = |index: usize| codes.get(index).and_then(|code| u8::try_from(*code).ok());
    let mut index = 0;
    while index < codes.len() {
        match codes[index] {
            0 => *pen = Style::default(),
            1 => *pen = pen.add_modifier(Modifier::BOLD),
            2 => *pen = pen.add_modifier(Modifier::DIM),
            3 => *pen = pen.add_modifier(Modifier::ITALIC),
            4 => *pen = pen.add_modifier(Modifier::UNDERLINED),
            22 => *pen = pen.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *pen = pen.remove_modifier(Modifier::ITALIC),
            24 => *pen = pen.remove_modifier(Modifier::UNDERLINED),
            code @ 30..=37 => pen.fg = Some(BASIC[usize::from(code - 30)]),
            code @ 90..=97 => pen.fg = Some(BRIGHT[usize::from(code - 90)]),
            39 => pen.fg = None,
            38 => match codes.get(index + 1) {
                Some(5) => {
                    if let Some(value) = byte(index + 2) {
                        pen.fg = Some(Color::Indexed(value));
                    }
                    index += 2;
                }
                Some(2) => {
                    if let (Some(r), Some(g), Some(b)) = (byte(index + 2), byte(index + 3), byte(index + 4)) {
                        pen.fg = Some(theme.tokens.rgb((r, g, b)));
                    }
                    index += 4;
                }
                _ => {}
            },
            _ => {}
        }
        index += 1;
    }
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_ansi(text, width, true)
}

pub(crate) fn wrap_ansi(text: &str, width: usize, trim: bool) -> Vec<String> {
    let mut rows = wrap_with_separators(text, width, trim);
    for row in rows.iter_mut().skip(1) {
        if row.starts_with(' ') {
            row.remove(0);
        }
    }
    if trim {
        for row in &mut rows {
            row.truncate(row.trim_end().len());
        }
    }
    rows
}

pub(super) fn wrap_with_separators(text: &str, width: usize, trim: bool) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut row_width = 0;
    for (index, word) in text.split(' ').enumerate() {
        if index != 0 && (!trim || row_width > 0) {
            if !trim && row_width >= width {
                rows.push(String::new());
                row_width = 0;
            }
            if let Some(row) = rows.last_mut() {
                row.push(' ');
            }
            row_width += 1;
        }
        let word_width = word.width();
        if word_width > width {
            let remaining = width.saturating_sub(row_width);
            let breaks_here = 1 + (word_width - remaining - 1) / width;
            let breaks_next = (word_width - 1) / width;
            if breaks_next < breaks_here {
                rows.push(String::new());
                row_width = 0;
            }
            for grapheme in bun_width::graphemes::graphemes(word) {
                let cells = bun_width::width(grapheme);
                if row_width > 0 && row_width + cells > width {
                    rows.push(String::new());
                    row_width = 0;
                }
                rows.last_mut().unwrap().push_str(grapheme);
                row_width += cells;
            }
            continue;
        }
        if row_width + word_width > width && row_width > 0 && word_width > 0 {
            rows.push(String::new());
            row_width = 0;
        }
        rows.last_mut().unwrap().push_str(word);
        row_width += word_width;
    }
    rows
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_word_uses_remaining_columns_without_splitting_graphemes() {
        assert_eq!(super::wrap_ansi("a abcdefg", 5, false), ["a abc", "defg"]);
        assert_eq!(super::wrap_ansi("a abcdefghi", 5, false), ["a ", "abcde", "fghi"]);
        assert_eq!(super::wrap_ansi("a\u{301}bc", 1, false), ["a\u{301}", "b", "c"]);
    }

    use super::{styled_result_lines, wrap, wrap_ansi};
    use ratatui::style::{Color, Modifier, Style};

    #[test]
    fn a_session_card_is_said_with_its_fork_labels() {
        use crate::terminal_io::screen_reader;
        let theme = crate::tui::markdown::Theme::for_name("dark");
        screen_reader::tag_labels(true);
        let lines = super::result_lines_with("session running \u{b7} fix \u{2442} write tests \u{b7} aaaa1111", 80, &theme, false);
        screen_reader::tag_labels(false);
        let area = ratatui::layout::Rect::new(0, 0, 80, 1);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(ratatui::widgets::Paragraph::new(lines), area, &mut buffer);
        assert_eq!(screen_reader::window_rows(&buffer), ["fork: session running \u{b7} fix of write tests \u{b7} aaaa1111"]);
    }

    #[test]
    fn long_word_fills_the_row_it_starts_on() {
        let path = format!("/{}", "a".repeat(82));
        let rows = wrap_ansi(&format!("Conversation exported to: {path}"), 75, false);
        assert_eq!(rows[0].len(), 75);
        assert!(rows[0].starts_with("Conversation exported to: /aaa"));
    }

    #[test]
    fn long_word_moves_down_when_it_would_break_less() {
        let path = format!("/{}", "a".repeat(86));
        let rows = wrap_ansi(&format!("Conversation exported to: {path}"), 55, false);
        assert_eq!(rows[0], "Conversation exported to: ");
        assert_eq!(rows[1].len(), 55);
    }

    #[test]
    fn a_full_row_costs_the_next_row_a_column_only_untrimmed() {
        assert_eq!(wrap_ansi("aa bb cc dd", 5, false), vec!["aa bb", "cc ", "dd"]);
        assert_eq!(wrap("aa bb cc dd", 5), vec!["aa bb", "cc dd"]);
    }

    #[test]
    fn mcp_notice_keeps_its_words_whole() {
        const NONE: &str = "No MCP servers configured. Run claude doctor if this is unexpected — it lists MCP config files that failed validation. Otherwise, run claude mcp --help or visit https://code.claude.com/docs/en/mcp to learn more.";
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let lines = super::result_lines(NONE, 100, &theme);
        let texts: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(texts.iter().any(|text| text.contains("to learn more.")), "{texts:?}");
    }

    #[test]
    fn result_note_renders_inline_code_without_backticks() {
        let theme = crate::tui::markdown::Theme::for_name_with_color_level("dark", 2);
        let text = "Note: the token is set, but new `claude` sessions keep using the old one.";
        let lines = super::result_lines(text, 100, &theme);
        let body: Vec<(String, Option<Color>)> = lines
            .iter()
            .flat_map(|line| line.spans.iter().skip(1))
            .map(|span| (span.content.to_string(), span.style.fg))
            .collect();
        let joined: String = body.iter().map(|(text, _)| text.as_str()).collect();
        assert!(!joined.contains('`'), "{joined:?}");
        assert!(joined.contains("new claude sessions"), "{joined:?}");
        let code = body.iter().find(|(text, _)| text == "claude").expect("the code span is its own run");
        assert_eq!(code.1, Some(Color::Indexed(153)));
        assert!(body.iter().any(|(text, style)| text.contains("new ") && *style == None));
    }

    #[test]
    fn an_unpaired_backtick_stays_literal() {
        let theme = crate::tui::markdown::Theme::for_name_with_color_level("dark", 2);
        let lines = super::result_lines("a ` b", 40, &theme);
        let joined: String = lines.iter().flat_map(|line| line.spans.iter().skip(1)).map(|span| span.content.as_ref()).collect();
        assert_eq!(joined, "a ` b");
    }

    #[test]
    fn a_styled_note_unescapes_backslashes_and_hangs_numbered_rows() {
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let lines = styled_result_lines("x (\\\\) y\n2. alpha beta gamma delta", 24, &theme, false);
        let first: String = lines[0].spans.iter().skip(1).map(|span| span.content.as_ref()).collect();
        assert_eq!(first, "x (\\) y");
        assert_eq!(lines[2].spans[0].content, "     ");
        assert_eq!(lines[2].spans[1].content, "   ");
        assert_eq!(lines[2].spans[2].content, "delta");
    }

    #[test]
    fn styled_note_keeps_each_pieces_style() {
        let theme = crate::tui::markdown::Theme::for_name("dark");
        let green = Style::default().fg(theme.tokens.rgb((78, 186, 101)));
        let text = "\x1b[38;2;78;186;101mConfigured Terminal.app settings:\x1b[39m\n\x1b[38;2;78;186;101m- Disabled the audible bell\x1b[39m\n\x1b[2mYou must restart Terminal.app for changes to take effect.\x1b[22m\n";
        let lines = styled_result_lines(text, 100, &theme, false);
        assert_eq!(lines.len(), 3);
        let joined: String = lines[0].spans.iter().skip(1).map(|span| span.content.as_ref()).collect();
        assert_eq!(joined, "Configured Terminal.app settings:");
        for span in lines[0].spans.iter().skip(1) {
            if span.content.as_ref() == " " {
                assert_eq!(span.style, Style::default());
            } else {
                assert_eq!(span.style, green);
            }
        }
        assert_eq!(lines[1].spans[0].content, "     ");
        assert_eq!(lines[1].spans[1].content, "-");
        assert_eq!(lines[1].spans[1].style, green);
        assert!(lines[2].spans[1].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(lines[2].spans[1].style.fg, None);
        let narrow = styled_result_lines("\x1b[2maa bb cc\x1b[22m", 10, &theme, false);
        assert_eq!(narrow.len(), 2);
        assert_eq!(narrow[1].spans[1].content, "cc");
        assert!(narrow[1].spans[1].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn routines_runs_the_schedule_skill() {
        let root = std::env::temp_dir().join(format!("routines-skill-{}", std::process::id()));
        let config = root.join("cfg");
        std::fs::create_dir_all(&config).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tui::misc_panels::tests::routines_child", "--ignored", "--test-threads=1"])
            .env("ROUTINES_SKILL_CHILD", "1")
            .env("HOME", &root)
            .env("CLAUDE_CONFIG_DIR", &config)
            .env("CLAUDE_CODE_OAUTH_TOKEN", "test-token")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env_remove("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .env_remove("CLAUDE_CODE_REMOTE")
            .env_remove("CLAUDE_CODE_USE_BEDROCK")
            .env_remove("CLAUDE_CODE_USE_VERTEX")
            .env_remove("CLAUDE_CODE_USE_FOUNDRY")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    #[ignore = "run by routines_runs_the_schedule_skill in its own process"]
    fn routines_child() {
        if crate::runtime_env::var_os("ROUTINES_SKILL_CHILD").is_none() {
            return;
        }
        let cwd = std::env::temp_dir();
        let env = crate::skills::SlashEnv { cwd: &cwd, session_id: "s", model: "claude-opus-4-5", interactive: true, effort: "" };
        let expand = |line: &str| match crate::skills::expand_slash_line(line, &env, false) {
            Some(crate::skills::SlashExpansion::Send { command, body, allowed_tools, .. }) => (command, body, allowed_tools),
            _ => panic!("{line} did not run a skill"),
        };
        let routines = expand("/routines every weekday at 9");
        assert_eq!(
            routines.0,
            "<command-message>schedule</command-message>\n<command-name>/schedule</command-name>\n<command-args>every weekday at 9</command-args>\n"
        );
        assert_eq!(
            routines.1,
            "We're having trouble connecting with your remote claude.ai account to set up a scheduled task. Please try /schedule again in a few minutes."
        );
        assert_eq!(routines.2, ["AskUserQuestion", "Bash(date *)"]);
        assert_eq!(expand("/schedule every weekday at 9"), routines);
    }
}
