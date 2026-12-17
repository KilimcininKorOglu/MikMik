use super::super::*;

impl App {
    pub(in crate::tui) fn commit_dialog(&mut self, session_only: bool) {
        use serde_json::json;
        // A form's Enter steps its focused field and keeps the form open.
        if self.panel.as_ref().and_then(|state| state.dialog.as_ref()).is_some_and(|dialog| matches!(dialog.spec, panel::DialogSpec::Form { .. })) {
            self.form_step(0);
            return;
        }
        let disabled_pick = self.panel.as_ref().and_then(|state| state.dialog.as_ref()).is_some_and(|dialog| {
            matches!(&dialog.spec, panel::DialogSpec::Model { disabled, .. } if disabled.get(dialog.sel).copied().unwrap_or(false))
        });
        if disabled_pick {
            return;
        }
        if self.panel.as_ref().is_some_and(|state| state.from_key) {
            model_picker_key::pick(self, session_only);
            return;
        }
        let credits_pick = self.panel.as_ref().and_then(|state| state.dialog.as_ref()).and_then(|dialog| match dialog.spec {
            panel::DialogSpec::Model { .. } => {
                let alias = dialog.spec.choice(dialog.sel).map(|choice| choice.id.clone()).unwrap_or_default();
                Some(if alias.is_empty() {
                    agent::default_model()
                } else {
                    agent::family_default(&alias).unwrap_or_else(|| crate::agent::resolve_model_alias(&alias))
                })
            }
            _ => None,
        });
        if let Some(model) = credits_pick {
            if misc_panels::consent_dialog::intercept_pick(self, &model, session_only) {
                return;
            }
        }
        // `ST` before the pick applies: the picker's source for `/model`,
        // the command's for `/config`'s row.
        let mut switch_messages = Vec::new();
        if self.panel.as_ref().and_then(|state| state.dialog.as_ref()).is_some_and(|dialog| matches!(dialog.spec, panel::DialogSpec::Model { .. })) {
            match model_switch_ui::check_pick(self, session_only) {
                Some(messages) => switch_messages = messages,
                None => return,
            }
        }
        let Some(state) = self.panel.as_mut() else {
            return;
        };
        let standalone = state.standalone;
        let Some(dialog) = state.dialog.take() else {
            return;
        };
        state.focus = panel::Focus::List;
        let mut model_result = None;
        let selected = dialog
            .spec
            .choice(dialog.sel)
            .map(|choice| choice.id.clone())
            .unwrap_or_default();
        let before = self.row_value(&dialog.id);
        if matches!(dialog.spec, panel::DialogSpec::Model { .. }) && selected.is_empty() {
            if let Some(refusal) = crate::model::access::default_refusal(&agent::default_model(), crate::model::access::Moment::Switch) {
                self.panel = None;
                self.push_system(refusal);
                return;
            }
        }
        let cwd = self.cwd.clone();
        let mut result: Option<panel::ResultLine> = None;
        let mut plugin_notice = false;
        let save = (|| -> Result<()> {
        match &dialog.spec {
            panel::DialogSpec::Info { .. } | panel::DialogSpec::Form { .. } => {}
            panel::DialogSpec::Language { .. } if plugin_option_rows::owns(&cwd, &dialog.id) => {
                plugin_option_rows::save(&cwd, &dialog.id, dialog.input.trim())?;
            }
            panel::DialogSpec::Language { .. } => {
                let value = dialog.input.trim().to_string();
                save_user_setting(&["language"], (!value.is_empty()).then(|| json!(value)))?;
            }
            panel::DialogSpec::Pick { .. } | panel::DialogSpec::Style { .. } => match dialog.id.as_ref() {
                "switchModelsOnFlag" => {
                    save_user_setting(&["switchModelsOnFlag"], Some(json!(selected != "false")))?;
                }
                "timeFormat" => {
                    save_user_setting(&["timeFormat"], Some(json!(selected)))?;
                }
                "computerUseMode" => {
                    crate::mcp::policy::computer_use::save_mode(&self.panel_global, &selected)?;
                }
                "unattendedServing" => unattended_consent::save(selected == "accepted")?,
                id if plugin_option_rows::owns(&cwd, id) => plugin_option_rows::save(&cwd, id, &selected)?,
                "crossSessionInbound" => {
                    let stored = (selected != "default").then(|| json!(selected));
                    save_user_setting(&["crossSessionInbound"], stored)?;
                    let _ = config::load_settings(&cwd, None, None, false);
                }
                "alwaysDeliverInSession" => {
                    apply_always_deliver_choice(&selected);
                }
                "remoteMessageReceipts" => {
                    let stored = remote_message_receipts_stored_value(&selected);
                    save_user_setting(&["remoteMessageReceipts"], stored)?;
                    let _ = config::load_settings(&cwd, None, None, false);
                }
                "showExternalIncludesDialog" => {
                    config::answer_external_includes(&cwd, selected == "true");
                }
                "autoUpdatesChannel" if matches!(selected.as_str(), "latest" | "stable") => {
                    save_global_setting(&["autoUpdates"], Some(json!(true)))?;
                    config::transact_user_settings(|object| {
                        config::set_path_in(object, &["autoUpdatesChannel"], Some(json!(selected)));
                        config::set_path_in(object, &["minimumVersion"], None);
                        Ok(())
                    })?;
                }
                "autoUpdatesChannel" => {
                    config::transact_user_settings(|object| {
                        config::set_path_in(object, &["autoUpdatesChannel"], Some(json!("stable")));
                        if selected == "stay" {
                            config::set_path_in(object, &["minimumVersion"], Some(json!(crate::config::VERSION)));
                        }
                        Ok(())
                    })?;
                }
                "autoCompactWindow" => {
                    let label = crate::prompt::model_display_name(&self.model);
                    let current = self.compact_window().map(|window| window.current).unwrap_or_default();
                    let note = if selected == current {
                        format!("Auto-compact window for {label} unchanged")
                    } else {
                        crate::autocompact_command::apply(&selected, &self.model)
                    };
                    if let Some(state) = self.panel.as_mut() {
                        state.note(&label, note, selected == current);
                    }
                }
                "outputStyle" => {
                    let previous = self
                        .panel_local
                        .get("outputStyle")
                        .and_then(Value::as_str)
                        .or_else(|| self.panel_project.get("outputStyle").and_then(Value::as_str))
                        .or_else(|| self.panel_user.get("outputStyle").and_then(Value::as_str))
                        .unwrap_or("default")
                        .to_string();
                    save_local_setting(&cwd, &["outputStyle"], Some(json!(selected)))?;
                    self.output_style = Some(selected.clone());
                    if previous != selected && !self.rt.bare {
                        self.pending_output_style = Some(selected.clone());
                    }
                }
                "pluginInstructionFiles" => {
                    save_user_setting(
                        &["pluginConfigs", "cc-plugin-agents-md@builtin", "options", "instructionFiles"],
                        Some(json!(selected)),
                    )?;
                    plugin_notice = true;
                }
                _ => {}
            },
            panel::DialogSpec::Theme { .. } => {
                save_user_setting(&["theme"], Some(json!(selected)))?;
                self.theme_name = selected.clone();
                self.theme = crate::tui::markdown::Theme::for_name(&selected);
            }
            panel::DialogSpec::Model { effort, .. } => {
                let alias = selected.clone();
                let resolved = if alias.is_empty() {
                    agent::default_model()
                } else {
                    agent::family_default(&alias)
                        .unwrap_or_else(|| crate::agent::resolve_model_alias(&alias))
                };
                let stored = if alias.is_empty() {
                    None
                } else {
                    Some(json!(alias))
                };
                if !session_only || dialog.effort_changed {
                    let base = resolved.trim_end_matches("[1m]");
                    config::transact_user_settings(|object| {
                        if !session_only {
                            config::set_path_in(object, &["model"], stored);
                        }
                        if dialog.effort_changed {
                            config::set_path_in(object, &["modelSettings", base, "effortLevel"], Some(json!(effort)));
                        }
                        Ok(())
                    })?;
                }
                self.note_switch_source((!alias.is_empty()).then_some(alias.as_str()), &resolved, if standalone { "picker" } else { "command" });
                let fast_suffix = self.adopt_model(&alias, &resolved, dialog.effort_changed);
                if standalone {
                    let mut display = crate::prompt::model_display_name(&resolved);
                    if alias.is_empty() {
                        display.push_str(" (default)");
                    }
                    let scope = if session_only { " for this session only" } else { model_picker_key::SAVED };
                    let mut parts = vec![("Set model to ".into(), false), (display, true), (scope.into(), false)];
                    if !fast_suffix.is_empty() {
                        parts.push((fast_suffix.into(), false));
                    }
                    parts.extend(pin_parts((!alias.is_empty()).then_some(alias.as_str()), !session_only));
                    if !switch_messages.is_empty() {
                        let lines: Vec<String> = switch_messages.iter().map(|message| crate::model_switch::hook_text(message)).collect();
                        parts.push((format!(" {}", lines.join("\n")), false));
                    }
                    model_result = Some(parts);
                }
                if dialog.effort_changed {
                    self.effort = Some(effort.clone());
                    *self.rt.effort.lock().unwrap() = effort.clone();
                }
                if !standalone {
                    let label = if alias.is_empty() { "Default" } else { alias.as_str() };
                    let notes: String = switch_messages.iter().map(|message| format!(" \u{b7} {}", crate::model_switch::hook_text(message))).collect();
                    let shown = format!("({resolved})");
                    let mut parts = vec![("Set model to ", false), (label, true), (" ", false), (shown.as_str(), true)];
                    if !notes.is_empty() {
                        parts.push((notes.as_str(), false));
                    }
                    result = Some(panel::ResultLine::new(parts));
                }
            }
        }
        Ok(())
        })();
        if let Err(error) = save {
            self.reload_panel_config();
            let id = dialog.id.clone();
            if let Some(state) = self.panel.as_mut() {
                state.dialog = Some(dialog);
            }
            self.push_notice(format!("Could not save {id}: {error}"));
            return;
        }
        if plugin_notice {
            let notice = "cc-plugin-agents-md: options changed — reloaded (10 hooks: session.start, prompt.context, command.run, session.compact, prompt.submit, turn.start, turn.complete, agent.spawn, tool.call, prompt.mention)".to_string();
            let at = self
                .items
                .iter()
                .rposition(|item| matches!(item, UiItem::User(_)))
                .unwrap_or(self.items.len());
            self.items.insert(at, UiItem::PluginNotice(notice));
        }
        self.reload_panel_config();
        if dialog.id == "model" {
            let stored = self.panel_user.get("model").and_then(Value::as_str);
            let saved = if selected.is_empty() { stored.is_none() } else { stored == Some(selected.as_str()) };
            if let (true, Some(result), Some(state)) = (saved, result, self.panel.as_mut()) {
                state.record_result(result);
            }
        } else if !matches!(dialog.spec, panel::DialogSpec::Info { .. }) {
            self.journal(&dialog.id, before);
        }
        self.refresh_config_results();
        if let Some(parts) = model_result {
            self.panel = None;
            self.hint_at = Instant::now();
            self.record_model_result(&parts);
            self.items.push(UiItem::ModelResult(parts));
        }
    }

    pub(in crate::tui) fn activate_row(&mut self, index: usize, direction: i32) {
        let rows = self.settings_rows();
        let Some(row) = rows.get(index) else {
            return;
        };
        if row.disabled {
            return;
        }
        let before = super::raw_value(row);
        match &row.kind {
            panel::RowKind::Bool(value) => {
                if let Err(error) = self.apply_bool_setting(&row.id, !*value) {
                    self.push_notice(format!("Could not save {}: {error}", row.id));
                    return;
                }
                if row.id == "thinking" {
                    self.note_thinking_toggle(*value, !*value);
                }
                self.journal_as(&row.id, (!*value).to_string(), before);
            }
            panel::RowKind::Select {
                ids,
                index: current,
                ..
            } => {
                let len = ids.len();
                if len == 0 {
                    return;
                }
                let next = if direction < 0 {
                    (*current + len - 1) % len
                } else {
                    (*current + 1) % len
                };
                if let Some(option) = ids.get(next) {
                    if let Err(error) = self.apply_enum_setting(&row.id, option) {
                        self.push_notice(format!("Could not save {}: {error}", row.id));
                        return;
                    }
                    self.journal_as(&row.id, option.clone(), before);
                }
            }
            panel::RowKind::Link | panel::RowKind::LinkQuiet => {
                if direction < 0 {
                    return;
                }
                if row.id == super::MESSAGING {
                    if let Some(state) = self.panel.as_mut() {
                        state.messaging = true;
                        state.sel = 0;
                    }
                    return;
                }
                // A channel other than `latest` is a button that goes back to
                // `latest`, dropping the channel and any version floor.
                let channel = self.panel_user.get("autoUpdatesChannel").and_then(Value::as_str);
                if row.id == "autoUpdatesChannel"
                    && super::updater_off(&self.panel_global).is_none()
                    && channel.is_some_and(|channel| channel != "latest")
                {
                    if direction == 0 {
                        if let Err(error) = config::transact_user_settings(|object| {
                            config::set_path_in(object, &["autoUpdatesChannel"], None);
                            config::set_path_in(object, &["minimumVersion"], None);
                            Ok(())
                        }) {
                            self.push_notice(format!("Could not save autoUpdatesChannel: {error}"));
                            return;
                        }
                        self.reload_panel_config();
                        self.journal(&row.id, before);
                        self.refresh_config_results();
                    }
                    return;
                }
                let Some(dialog) = row.dialog.clone() else {
                    return;
                };
                // A picker whose saved value is none of its options opens on
                // the first row, with no check mark.
                let sel = if dialog.current() >= dialog.len() {
                    0
                } else {
                    dialog.current()
                };
                let input = if row.id == "language" {
                    self.panel_user
                        .get("language")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else if plugin_option_rows::owns(&self.cwd, &row.id) {
                    row.value.clone()
                } else {
                    String::new()
                };
                if let Some(state) = self.panel.as_mut() {
                    state.dialog = Some(panel::DialogState {
                        id: row.id.clone(),
                        spec: dialog,
                        sel,
                        input_cursor: input.len(),
                        input,
                        input_kill: String::new(),
                        effort_changed: false,
                        searching: false,
                        window: Default::default(),
                        more_models: false,
                        reader: Default::default(),
                    });
                }
                return;
            }
        }
        self.refresh_config_results();
    }

    pub(in crate::tui) fn form_step(&mut self, direction: i32) {
        let Some((id, sel)) = self.panel.as_ref().and_then(|state| state.dialog.as_ref()).map(|dialog| (dialog.id.clone(), dialog.sel)) else {
            return;
        };
        let fields = self.form_fields(&id);
        let Some(field) = fields.get(sel) else {
            return;
        };
        let before = super::raw_value(field);
        let applied = match &field.kind {
            panel::RowKind::Bool(value) => self.apply_bool_setting(&field.id, !*value).map(|()| (!*value).to_string()),
            panel::RowKind::Select { ids, index, .. } if !ids.is_empty() => {
                let len = ids.len();
                let next = if direction < 0 { (*index + len - 1) % len } else { (*index + 1) % len };
                let option = ids[next].clone();
                self.apply_enum_setting(&field.id, &option).map(|()| option)
            }
            _ => return,
        };
        match applied {
            Ok(asked) => self.journal_as(&field.id, asked, before),
            Err(error) => self.push_notice(format!("Could not save {}: {error}", field.id)),
        }
        let rows = self.form_fields(&id);
        if let Some(panel::DialogSpec::Form { rows: shown, .. }) = self.panel.as_mut().and_then(|state| state.dialog.as_mut()).map(|dialog| &mut dialog.spec) {
            *shown = rows;
        }
        self.refresh_config_results();
    }

    fn form_fields(&self, id: &str) -> Vec<panel::SettingRow> {
        match id {
            "notifChannel" => self.notification_fields(),
            "agentsView" => self.agents_view_fields(),
            _ => Vec::new(),
        }
    }

    fn note_thinking_toggle(&mut self, before: bool, now: bool) {
        let replied = self.items.iter().any(|item| matches!(item, UiItem::Assistant { .. }));
        if let Some(state) = self.panel.as_mut() {
            let initial = *state.thinking_initial.get_or_insert(before);
            if now == initial {
                state.thinking_warning = false;
            } else if replied {
                state.thinking_warning = true;
            }
        }
    }

    fn summary_rows(&self) -> Vec<panel::SettingRow> {
        let mut rows = self.setting_table();
        for mut field in self.agents_view_fields().into_iter().chain(self.notification_fields()) {
            if rows.iter().any(|row| row.id == field.id) {
                continue;
            }
            field.label = match field.id.as_ref() {
                "defaultToAgentsView" => "Open agents view by default".into(),
                "inputNeededNotifEnabled" => "Push when actions required".into(),
                "agentPushNotifEnabled" => "Push when Claude decides".into(),
                "notifChannel" => "Local notifications".into(),
                _ => field.label,
            };
            rows.push(field);
        }
        rows
    }

    fn row_value(&self, id: &str) -> String {
        self.summary_rows().iter().find(|row| row.id == id).map(super::raw_value).unwrap_or_default()
    }

    fn journal(&mut self, id: &str, before: String) {
        let asked = self.row_value(id);
        self.journal_as(id, asked, before);
    }

    fn journal_as(&mut self, id: &str, asked: String, before: String) {
        if let Some(state) = self.panel.as_mut() {
            state.changes.push(panel::Change { id: id.to_string().into(), asked, before });
        }
    }

    pub(in crate::tui) fn refresh_config_results(&mut self) {
        let rows = self.summary_rows();
        if let Some(state) = self.panel.as_mut() {
            state.results = super::summary(state.model_line.as_ref(), &state.changes, &rows, &state.notes);
        }
    }

    pub(in crate::tui) fn apply_bool_setting(&mut self, id: &str, value: bool) -> Result<()> {
        use serde_json::json;
        let stored = || (!value).then(|| json!(false));
        let result = match id {
            "autoCompact" => save_user_setting(&["autoCompactEnabled"], Some(json!(value))),
            "idleCompaction" => save_user_setting(&["idleCompaction"], Some(json!(value))),
            "autoContinueAtUsageLimit" => save_user_setting(&["autoContinueAtUsageLimit"], Some(json!(value))),
            "tips" => save_local_setting(&self.cwd, &["spinnerTipsEnabled"], Some(json!(value))),
            "reduceMotion" => save_local_setting(&self.cwd, &["prefersReducedMotion"], Some(json!(value))),
            "useAutoModeDuringPlan" => save_user_setting(&["useAutoModeDuringPlan"], Some(json!(value))),
            "gitignore" => save_global_setting(&["respectGitignore"], Some(json!(value))),
            "promptSuggestionEnabled" => save_user_setting(&["promptSuggestionEnabled"], stored()),
            "artifacts" => config::transact_user_settings(|object| {
                config::set_path_in(object, &["enableArtifact"], stored());
                config::set_path_in(object, &["disableArtifact"], None);
                Ok(())
            }),
            "inputNeededNotifEnabled" => save_user_setting(&["inputNeededNotifEnabled"], Some(json!(value))),
            "agentPushNotifEnabled" => save_user_setting(&["agentPushNotifEnabled"], Some(json!(value))),
            "thinking" => {
                crate::thinking::set_session_enabled(value);
                save_user_setting(&["alwaysThinkingEnabled"], stored())
            }
            "fast" => fast_mode_ui::config_toggle(self, value),
            "recap" => {
                self.away.setting = value;
                save_user_setting(&["awaySummaryEnabled"], stored())
            }
            "checkpoints" => save_user_setting(&["fileCheckpointingEnabled"], Some(json!(value))),
            "workflows" => config::transact_user_settings(|object| {
                config::set_path_in(object, &["disableWorkflows"], None);
                config::set_path_in(object, &["enableWorkflows"], stored());
                Ok(())
            }),
            "workflowKeywordTriggerEnabled" => save_user_setting(&["workflowKeywordTriggerEnabled"], stored()),
            "verbose" => set_runtime_verbose(&mut self.runtime_verbose, value, |value| {
                config::transact_user_settings(|object| {
                    update_verbose_setting(object, value);
                    Ok(())
                })
            }),
            "progressBar" => save_user_setting(&["terminalProgressBarEnabled"], Some(json!(value))),
            crate::sleep_inhibitor::SETTING => save_user_setting(&[crate::sleep_inhibitor::SETTING], Some(json!(value))),
            "showStatusInTerminalTab" => save_global_setting(&["showStatusInTerminalTab"], Some(json!(value))),
            "turnDuration" => save_user_setting(&["showTurnDuration"], Some(json!(value))),
            "precomputeCompactionEnabled" => save_user_setting(&["precomputeCompactionEnabled"], Some(json!(value))),
            "timestamps" => {
                self.show_message_timestamps = value;
                save_user_setting(&["showMessageTimestamps"], Some(json!(value)))
            }
            "copyFullResponse" => save_global_setting(&["copyFullResponse"], Some(json!(value))),
            "copyOnSelect" => save_global_setting(&["copyOnSelect"], Some(json!(value))),
            "autoScroll" => save_user_setting(&["autoScrollEnabled"], Some(json!(value))),
            "defaultToAgentsView" => save_global_setting(&["defaultToAgentsView"], Some(json!(value))),
            "leftArrowOpensAgents" => save_global_setting(&["leftArrowOpensAgents"], Some(json!(value))),
            "externalEditorContext" => save_global_setting(&["externalEditorContext"], Some(json!(value))),
            "prStatus" => save_global_setting(&["prStatusFooterEnabled"], Some(json!(value))),
            "autoConnectIde" => save_global_setting(&["autoConnectIde"], Some(json!(value))),
            "autoInstallIdeExtension" => save_global_setting(&["autoInstallIdeExtension"], Some(json!(value))),
            "chrome" => save_global_setting(&["claudeInChromeDefaultEnabled"], Some(json!(value))),
            "apiKey" => match crate::runtime_env::var("ANTHROPIC_API_KEY") {
                Ok(key) if !key.is_empty() => config::record_key_response_checked(&key, value),
                _ => Err(anyhow::anyhow!("No API key to update")),
            },
            id if plugin_option_rows::owns(&self.cwd, id) => plugin_option_rows::save(&self.cwd, id, if value { "true" } else { "false" }),
            _ => Err(anyhow::anyhow!("Unknown boolean setting: {id}")),
        };
        if result.is_ok() {
            let _ = config::load_settings(&self.cwd, None, None, false);
            if matches!(id, "inputNeededNotifEnabled" | "agentPushNotifEnabled") {
                crate::api::sync_notification_preferences_background();
            }
        }
        if result.is_ok() && id == "verbose" {
            sync_tool_expansion(&mut self.items, self.expand, self.runtime_verbose);
        }
        if result.is_ok() && id == "autoScroll" {
            self.follow_growth = value;
        }
        self.reload_panel_config();
        result
    }

    pub(in crate::tui) fn apply_enum_setting(&mut self, id: &str, option: &str) -> Result<()> {
        use serde_json::json;
        let result = match id {
            "editor" => save_user_setting(&["editorMode"], Some(json!(option))),
            "feedbackDrafts" => save_user_setting(&["feedbackDrafts"], Some(json!(option))),
            "diffTool" => save_global_setting(&["diffTool"], Some(json!(option))),
            "notifChannel" => save_user_setting(&["preferredNotifChannel"], Some(json!(option))),
            "defaultView" => {
                let stored = (option != "default").then(|| json!(option));
                save_local_setting(&self.cwd, &["defaultView"], stored).map(|()| {
                    let chat = option == "chat";
                    crate::tools::brief::set_opt_in(chat);
                    self.brief_only = chat;
                })
            }
            "permissionMode" => save_user_setting(&["permissions", "defaultMode"], Some(json!(option))),
            "worktreeBaseRef" => save_user_setting(&["worktree", "baseRef"], Some(json!(option))),
            "askUserQuestionTimeout" => save_user_setting(&["askUserQuestionTimeout"], Some(json!(option))),
            "dialogExpiry" => save_user_setting(&["dialogExpiry"], (option != "default").then(|| json!(option))),
            "teammateMode" => {
                crate::teams::clear_mode_override();
                save_user_setting(&["teammateMode"], Some(json!(option)))
            }
            "remoteControl" => rc_autostart::save_choice(option).map(|()| {
                let _ = config::load_settings(&self.cwd, None, None, false);
                self.rc_config_changed(option);
            }),
            "workflowSizeGuideline" => save_global_setting(&["workflowSizeGuideline"], Some(json!(option))),
            _ => Err(anyhow::anyhow!("Unknown setting: {id}")),
        };
        if result.is_ok() && id != "remoteControl" {
            let _ = config::load_settings(&self.cwd, None, None, false);
        }
        self.reload_panel_config();
        result
    }
}

fn parse_always_deliver_scope(selected: &str) -> Option<crate::peer::inbound::Scope> {
    match selected {
        "mine" | "from your sessions on this computer" => Some(crate::peer::inbound::Scope::Mine),
        "anyone" | "from anyone" => Some(crate::peer::inbound::Scope::Anyone),
        _ => None,
    }
}

fn apply_always_deliver_choice(selected: &str) {
    match parse_always_deliver_scope(selected) {
        Some(scope) => {
            let made_in = crate::peer::inbound::session_class();
            crate::peer::inbound::set_always_deliver(crate::peer::inbound::AlwaysDeliver { scope, made_in });
        }
        None => crate::peer::inbound::end_always_deliver(),
    }
}

fn remote_message_receipts_stored_value(selected: &str) -> Option<Value> {
    match selected {
        "always" | "off" => Some(serde_json::json!(selected)),
        _ => None,
    }
}

#[cfg(test)]
mod apply_p0_tests {
    use super::*;
    use crate::peer::inbound::Scope;

    #[test]
    fn always_deliver_choice_maps_ids_and_labels_to_inbound_scope() {
        assert_eq!(parse_always_deliver_scope("off"), None);
        assert_eq!(parse_always_deliver_scope("mine"), Some(Scope::Mine));
        assert_eq!(
            parse_always_deliver_scope("from your sessions on this computer"),
            Some(Scope::Mine)
        );
        assert_eq!(parse_always_deliver_scope("anyone"), Some(Scope::Anyone));
        assert_eq!(parse_always_deliver_scope("from anyone"), Some(Scope::Anyone));
    }

    #[test]
    fn remote_message_receipts_clears_key_on_default_on() {
        assert_eq!(remote_message_receipts_stored_value("on"), None);
        assert_eq!(
            remote_message_receipts_stored_value("always"),
            Some(serde_json::json!("always"))
        );
        assert_eq!(
            remote_message_receipts_stored_value("off"),
            Some(serde_json::json!("off"))
        );
    }
}
