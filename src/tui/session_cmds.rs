use super::{App, UiItem};

const FORK_SIGN: &str = "\u{2442}";

pub(super) struct ForkSeed {
    pub(super) intent: String,
    pub(super) name: Option<String>,
    pub(super) detail: Option<String>,
}

fn fork_card(running: bool, name: Option<&str>, id: &str, chips: &[&str]) -> String {
    let state = if running { "session running" } else { "session waiting for a prompt" };
    let mut parts = vec![state.to_string()];
    if let Some(name) = name {
        let pieces: Vec<&str> = name.split(FORK_SIGN).map(str::trim).filter(|piece| !piece.is_empty()).collect();
        if let Some((first, rest)) = pieces.split_first() {
            parts.push(if rest.is_empty() { first.to_string() } else { format!("{first} {FORK_SIGN} {}", rest.join(" \u{b7} ")) });
        }
    }
    parts.push(id.to_string());
    parts.extend(chips.iter().map(|chip| chip.to_string()));
    parts.join(" \u{b7} ")
}

const STANDALONE_NOTE: &str =
    "Standalone Claude Design (claude.ai/design) closes by December 14, 2026. Claude Design now lives in Claude.";

impl App {
    pub(super) fn reload_plugins_command(&mut self, args: &str) {
        let text = crate::localcmd::reload_plugins_text(&self.cwd, args, false);
        crate::plugin_monitors::rearm();
        self.record_command_result("reload-plugins", args, &text);
        self.items.push(UiItem::DialogResult(text));
        self.repin();
    }

    pub(super) fn stickers_command(&mut self) {
        let colorless = crate::runtime_env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let note = "All claimed for now. Thanks for the love.";
        let text = if colorless {
            format!("Claude Code sticker pack\n{note}")
        } else {
            format!("Claude Code sticker pack\n\x1b[2m{note}\x1b[22m")
        };
        self.record_command_result("stickers", "", &text);
        self.items.push(UiItem::StyledResult(text, true));
        self.repin();
    }

    pub(super) async fn fork_command(&mut self, args: &str) -> bool {
        if !self.rt.session_persistence {
            let text = "Can't fork: this session isn't being saved, so the new session would have nothing to start from. Run the task here, or fork from a session that saves its transcript.";
            self.items.push(UiItem::DialogResult(text.into()));
            self.repin();
            return true;
        }
        let prompt = args.trim_matches(crate::session_title::js_space).to_string();
        let Some(seed) = self.fork_seed(&prompt) else {
            self.record_command_result("fork", args, "Nothing to fork yet. Send a message first.");
            self.items.push(UiItem::DialogResult("Nothing to fork yet. Send a message first.".into()));
            self.repin();
            return true;
        };
        let head: String = crate::session_title::clean(&prompt).chars().take(60).collect();
        let name = match (&seed.name, head.is_empty()) {
            (Some(name), true) => Some(format!("{name} {FORK_SIGN}")),
            (Some(name), false) => Some(format!("{name} {FORK_SIGN} {head}")),
            (None, false) => Some(format!("{FORK_SIGN} {head}")),
            (None, true) => None,
        };
        let saved = match self.rt.session.lock() {
            Ok(guard) => guard.as_ref().map(|session| (session.path.clone(), session.id.clone())),
            Err(_) => None,
        };
        let Some((transcript, source)) = saved else {
            return self.fork_failed(args, "Couldn't fork \u{2014} this session has no saved conversation.");
        };
        let boundary = std::fs::read_to_string(&transcript).ok().and_then(|text| {
            text.lines().rev().find_map(|line| {
                let row: serde_json::Value = serde_json::from_str(line).ok()?;
                matches!(row.get("type").and_then(|kind| kind.as_str()), Some("user" | "assistant"))
                    .then(|| row.get("timestamp").and_then(|stamp| stamp.as_str()).map(str::to_string))
                    .flatten()
            })
        });
        let flag_args = self.fork_flag_args();
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let handoff = crate::bg::Handoff {
            source_session_id: source,
            transcript,
            cwd: self.cwd.clone(),
            prompt: (!prompt.is_empty()).then(|| prompt.clone()),
            reply_on_resume: false,
            source_reply: seed.detail.clone(),
            flag_args,
            intent: seed.intent.clone(),
            name: name.clone(),
            cols,
            rows,
            adopt: None,
            keep_parent: true,
            fork_boundary_at: boundary,
            resume_at_leaf: None,
            extra_env: Vec::new(),
        };
        let worktree = self.rt.worktree_session();
        let started = tokio::task::spawn_blocking(move || {
            crate::bg::fork_plan(&handoff.cwd, worktree.as_ref())
                .map_err(crate::bg::HandoffError::Refused)
                .and_then(|plan| crate::bg::fork_session(&handoff, plan))
        })
        .await;
        let started = match started {
            Ok(result) => result,
            Err(error) => return self.fork_failed(args, &format!("Couldn't fork: {error}. This session is unaffected; try again.")),
        };
        match started {
            Ok(backgrounded) => {
                let roster = name.clone().filter(|name| !name.is_empty()).unwrap_or_else(|| {
                    if seed.intent.is_empty() { backgrounded.short.clone() } else { seed.intent.clone() }
                });
                let card = fork_card(!prompt.is_empty(), name.as_deref(), &backgrounded.short, &[]);
                let note = format!(
                    "The fork runs as its own separate session \u{2014} nothing it does arrives in this conversation, and it does not see what happens here after the fork point. If you need to coordinate with it, it appears in the ListAgents listing as '{roster}' (it may be renamed later) and SendMessage can message it there; it can message this session the same way."
                );
                let recorded = match self.rt.session.lock() {
                    Ok(mut guard) => guard.as_mut().map(|session| {
                        if super::background::agent_view_disabled() {
                            session.record_interactive_local("fork", args, &card)
                        } else {
                            session.record_interactive_local_report("fork", args, &card, &note)
                        }
                    }),
                    Err(_) => None,
                };
                if let Some(Err(error)) = recorded {
                    crate::skills::debug_log_line(&format!("Could not record /fork: {error}"));
                }
                self.items.push(UiItem::CommandResult(card));
                self.repin();
                true
            }
            Err(error) => self.fork_failed(args, error.message()),
        }
    }

    fn fork_failed(&mut self, args: &str, why: &str) -> bool {
        self.record_command_result("fork", args, why);
        self.items.push(UiItem::DialogResult(why.to_string()));
        self.repin();
        true
    }

    pub(super) fn fork_flag_args(&self) -> Vec<String> {
        let mut flag_args = Vec::new();
        if let Some(model) = self.model_choice.clone().filter(|model| !model.is_empty()) {
            flag_args.extend(["--model".to_string(), model]);
        }
        {
            let policy = self.rt.policy.lock().unwrap();
            flag_args.extend(["--permission-mode".to_string(), policy.mode.as_str().to_string()]);
            for rule in policy.allow.iter().filter(|rule| rule.source == "session") {
                flag_args.extend(["--allowedTools".to_string(), rule.raw.clone()]);
            }
            for rule in policy.deny.iter().filter(|rule| rule.source == "session") {
                flag_args.extend(["--disallowedTools".to_string(), rule.raw.clone()]);
            }
        }
        flag_args.extend(self.background_flags.iter().cloned());
        flag_args
    }

    pub(super) fn fork_seed(&self, typed: &str) -> Option<ForkSeed> {
        let wrapped = |text: &str| {
            ["<command-message>", "<command-name>", "<local-command-", "<bash-input>", "<bash-stdout>", "<system-reminder>", "<task-notification>"]
                .iter()
                .any(|tag| text.starts_with(tag))
        };
        let mut intent = typed.to_string();
        let (mut real, mut detail) = (false, None);
        for message in self.messages.iter().rev() {
            if message.role == "assistant" && detail.is_none() {
                let text: String = message.text().split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    detail = Some(text.chars().take(120).collect::<String>());
                }
            }
            if message.role == "user" {
                let text = message
                    .content
                    .iter()
                    .rev()
                    .find_map(|block| match block {
                        crate::api::ContentBlock::Text { text, .. } if !text.trim().is_empty() && !text.trim_start().starts_with("<system-reminder>") => {
                            Some(text.trim().to_string())
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                if wrapped(&text) {
                    real |= text.starts_with("<command-message>");
                    continue;
                }
                real = true;
                if intent.is_empty() {
                    intent = text;
                }
            }
            if real && !intent.is_empty() && detail.is_some() {
                break;
            }
        }
        if !real && typed.is_empty() {
            return None;
        }
        if intent.is_empty() {
            intent = "(forked)".to_string();
        }
        let intent: String = intent.chars().take(200).collect();
        let name = self.session_titles.shown().map(str::to_string).filter(|name| !name.is_empty());
        Some(ForkSeed { intent, name, detail })
    }

    pub(super) async fn branch_command(&mut self, args: &str) {
        let kept = if super::session_load::heard().await { Some(self.conversation_rows()) } else { None };
        let mut said = None;
        let made = {
            let (app, said) = (&mut *self, &mut said);
            crate::mods::session_load(None, kept.as_deref(), &[], move || async move {
                let branched = app.branch_now(args);
                let made = match &branched {
                    Ok(_) => Ok(app.session_id.clone()),
                    Err(text) => Err(text.clone()),
                };
                *said = Some(branched);
                made
            })
            .await
        };
        match said {
            Some(Ok(text)) => {
                self.items.push(UiItem::User("/branch".into()));
                self.items.push(UiItem::CommandResult(text));
            }
            Some(Err(text)) => self.items.push(UiItem::DialogResult(text)),
            None => self.items.push(UiItem::System(format!("Not branched \u{b7} {}", made.err().unwrap_or_default()))),
        }
        self.repin();
    }

    pub(super) fn branch_now(&mut self, args: &str) -> Result<String, String> {
        let failed = |why: &str| format!("Couldn't branch the session: {why}");
        if self.messages.is_empty() {
            return Err(failed("nothing to branch yet. Send a message first"));
        }
        let original = self.session_id.clone();
        let source = crate::config::project_dir(&self.cwd).join(format!("{original}.jsonl"));
        let rows = match crate::session::fork_rows(&source, false) {
            Ok(copied) => copied.rows,
            Err(_) => return Err(failed("nothing to branch yet. Send a message first")),
        };
        if rows.is_empty() {
            return Err(failed("No messages to branch"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let mut text = String::new();
        for mut row in rows {
            if let Some(object) = row.as_object_mut() {
                let message = object.get("uuid").cloned();
                object.insert("sessionId".into(), serde_json::Value::String(id.clone()));
                if let Some(message) = message {
                    object.insert("forkedFrom".into(), serde_json::json!({"sessionId": original, "messageUuid": message}));
                }
            }
            text.push_str(&row.to_string());
            text.push('\n');
        }
        let target = crate::config::project_dir(&self.cwd).join(format!("{id}.jsonl"));
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::write(&target, text) {
            return Err(failed(&error.to_string()));
        }
        let typed = args.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if typed.is_empty() {
            let first = std::fs::read_to_string(&target)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|row| row.get("type").and_then(|kind| kind.as_str()) == Some("user") && row.get("isMeta") != Some(&serde_json::Value::Bool(true)))
                .find_map(|row| match row.pointer("/message/content") {
                    Some(serde_json::Value::String(text)) => Some(text.clone()),
                    Some(serde_json::Value::Array(blocks)) => blocks
                        .iter()
                        .find_map(|block| block.get("text").and_then(|text| text.as_str()).map(str::to_string)),
                    _ => None,
                })
                .unwrap_or_default();
            let words = first.split_whitespace().collect::<Vec<_>>().join(" ");
            let head: String = words.chars().take(100).collect();
            let head = head.trim_end().to_string();
            format!("{} (Branch)", if head.is_empty() { "Branched session".to_string() } else { head })
        } else {
            typed.clone()
        };
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&target) {
            use std::io::Write;
            let row = serde_json::json!({"type": "custom-title", "customTitle": title, "sessionId": id});
            let _ = writeln!(file, "{row}");
        }
        self.resume_session(&id).map_err(|why| failed(&why))?;
        self.session_titles.custom = Some(title.clone());
        self.session_titles.agent_name = Some(title.clone());
        self.title = Some(title.clone());
        let named = if typed.is_empty() { String::new() } else { format!(" \"{title}\"") };
        Ok(format!(
            "Branched session{named}. You're now in the new one ({id}). Back to the original: /resume {original}, or `claude -r {original}` in a new terminal."
        ))
    }

    pub(super) async fn design_consent_command(&mut self, grant: bool) {
        let text = if grant {
            match crate::tools::design_sync::grant_consent(&self.rt).await {
                Ok(()) => format!("Design agent access granted for your Claude Design projects. Use /design revoke to undo.\n{STANDALONE_NOTE}"),
                Err(error) => format!(
                    "Couldn't record Design agent access for your Claude Design projects \u{2014} {error}. Try again, or run /design-login to authorize Claude Design for this account."
                ),
            }
        } else {
            match crate::tools::design_sync::revoke_consent(&self.rt).await {
                Ok(()) => "Design agent access revoked for your Claude Design projects.".to_string(),
                Err(error) => format!(
                    "Couldn't revoke Design agent access for your Claude Design projects \u{2014} {error}. Try again, or run /design-login to authorize Claude Design for this account."
                ),
            }
        };
        self.record_command_result(if grant { "design-consent" } else { "design-revoke" }, "", &text);
        self.items.push(UiItem::DialogResult(text));
        self.repin();
    }
}

impl App {
    pub(super) fn desktop_command(&mut self) {
        if crate::policy_limits::tainted("hipaa") || crate::policy_limits::tainted("zdr") {
            self.items.push(UiItem::DialogResult("Your organization\u{2019}s policy keeps this session here.".into()));
            self.repin();
            return;
        }
        let missing = match crate::desktop_launch::installed() {
            crate::desktop_launch::Installed::Missing => Some("Claude Desktop isn't installed.".to_string()),
            crate::desktop_launch::Installed::TooOld(version) => Some(format!(
                "Claude Desktop needs an update (found v{version}, need v{}+).",
                crate::desktop_launch::MINIMUM_VERSION
            )),
            crate::desktop_launch::Installed::Ready => None,
        };
        if let Some(message) = missing {
            self.open_desktop_download(message);
            return;
        }
        if !self.rt.session_persistence {
            self.items.push(UiItem::DialogResult("Transcript saving is off, so this session stays here. Run /export to keep a copy.".into()));
            self.repin();
            return;
        }
        match crate::desktop_launch::open_session(&self.session_id) {
            Ok(()) => {
                self.open_desktop_opening();
                return;
            }
            Err(error) => self.items.push(UiItem::DialogResult(error)),
        }
        self.repin();
    }
}
