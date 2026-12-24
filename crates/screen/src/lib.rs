//! The screen: the interactive session, the onboarding, the agent view,
//! `mikmik setup-token` and `mikmik apply-project-settings`. The parts of it
//! that the core library uses too are in `src/tui/shared` and the `shared.rs`
//! files beside it.
#![cfg_attr(not(unix), allow(unused_imports))]

#[macro_use]
extern crate mikmik_core;

use mikmik_core::programs::Screen;
use mikmik_core::{
    account_commands, advisor, agent, agent_hooks, agent_import, agent_mentions, agent_summary, agents, agentview, ansi, api, argv,
    auto_mode_setup, auto_resume, autocompact_command, autonomous_loop, away_summary, bash_ast, bash_guards, bg, bg_env, bg_host, bg_rv,
    bg_service, bridge, builtin_agents, bundled_assets, channels, checkpoints, chrome, classifier, classifier_rules,
    claudeai_plugins, cloud, cloud_viewer, cmd_purge, cmd_update, code_mode, command_availability, commands, compact, config, config_guard,
    console, daemon_cli, daemon_client, deep_link, demo_mode, design_login, desktop_launch, diff_panel, early_input, editor_edits,
    editor_permissions, effort_command, elicitation, env_registry, error_ring, fable_consent, fast_mode, feedback, file_mentions, file_watch,
    flags, fleet_pr, gateway_signin, goal, goal_checkin, hook_fields, hooks, ide, image_input, image_store, instruction_refresh,
    instructions_loaded, interrupt_hook, js_text, jsdiff, keybindings, keychain, listing_watch, localcmd, lsp, main_agent, managed_settings,
    mcp, mcp_login, mcp_oauth, mcpb, memory_dream, memory_extract, memory_recall, message_display, mods, model, model_catalog, model_switch,
    nested_memory, node_path, notify, oauth, offer_store, official_marketplace, org_state, output, output_style, paste_store, peer,
    permissions, plan_model, platform, plugin_hooks, plugin_list, plugin_market, plugin_monitors, plugin_npm, plugin_tag, plugin_usage,
    plugin_validate, plugin_watch, policy_helpers, policy_limits, prompt, prompt_as_file, prompt_cache, prompt_suggestion,
    qr, quota_state, rate_limits, redact_secrets, refusal_fallback, registry_names, resume_mode, rewritten_text, runtime_env, sandbox,
    sandbox_cmd, scheduled_firing, scratchpad, sdk_control, send_now, session, session_owner, session_sidecars, session_state, session_title,
    settings_errors, skills, slashmenu, sleep_inhibitor, spend_tags, startup_fetch, startup_guards, stream_events, subagent_sanitize,
    suggestion, system_theme, teams, temp_root, terminal_io, terminal_setup, theme_custom, thinking, tips, tmux_probe, tool_list_lint,
    tool_pool, tools, transcript, turn_reminders, ultrareview, ultrathink, unicode_norm, updater, usage_credits, usage_limits, util, web_setup,
    workflow, workflow_metadata, worktree_launch, ws,
};
use mikmik_core::{
    agent_held_back_notice, mark_prompt_input_exit, note_resumed_session_start, plugin_agent_launch_notice, record_cost_state,
    record_section_attachments, relaunch_session_add_dirs_env, requested_model_id, run_expansion_hook, run_prompt_hook,
    run_prompt_hook_with_media, run_session_start, PromptHook,
};
#[cfg(test)]
use mikmik_relay::relay;

#[path = "../../../src/cd_rules.rs"]
pub mod cd_rules;
#[path = "../../../src/cmd_apply_settings.rs"]
pub mod cmd_apply_settings;
#[path = "../../../src/fleetview.rs"]
pub mod fleetview;
#[path = "../../../src/insights.rs"]
pub mod insights;
#[path = "../../../src/onboarding.rs"]
pub mod onboarding;
#[path = "../../../src/privacy_checkup.rs"]
pub mod privacy_checkup;
#[path = "../../../src/setup_token.rs"]
pub mod setup_token;
#[path = "../../../src/tui/mod.rs"]
pub mod tui;
#[path = "../../../src/voice.rs"]
pub mod voice;

/// The screen of the `claude` binary.
pub const SCREEN: Screen = Screen {
    run: |opts| Box::pin(tui::run(opts)),
    signal_cleanup: || Box::pin(tui::signal_cleanup()),
    teardown: tui::teardown_if_screen_up,
    exit_failsafe: tui::exit_hint::failsafe,
    agents_view_requested: tui::agents_view_requested,
    logout_failed: tui::login_dialog::logout_failed,
    config_error: tui::invalid_settings::config_error,
    consent_ask: |settings, baseline| Box::pin(tui::managed_consent::ask(settings, baseline)),
    consent_exit_rejected: tui::managed_consent::exit_rejected,
    consent_session_rejected: tui::managed_consent::session_rejected,
    take_hints: tui::ask_queue::take_hints,
    pr_backing_off: tui::pr_status::backing_off,
    pr_back_off_until: tui::pr_status::back_off_until,
    pr_note_bash: tui::pr_status::note_bash,
    terminal_answer: tui::term_query::handle,
    expect_background: tui::term_query::expect_background,
    owe_requestless_print: tui::owe_requestless_print,
    settle_requestless_print: tui::settle_requestless_print,
    fold_print_local_commands: tui::fold_print_local_commands,
    print_clear_context_only: tui::print_clear_context_only,
    skill_stats: tui::skill_stats,
    ensure_agents_workspace_trust: || Box::pin(onboarding::ensure_agents_workspace_trust()),
    set_launch_folders: onboarding::added_folders::set_launch,
    added_folder_refusal: onboarding::added_folders::bg_refusal,
    setup_token: || Box::pin(setup_token::run()),
    apply_project_settings: cmd_apply_settings::run,
    agent_view: fleetview::run,
    agent_view_current: fleetview::run_current,
    agent_view_selected: fleetview::run_selected,
    agent_view_handoff: fleetview::note_handoff,
    agent_view_origin: fleetview::origin_short,
};
