//! `mikmik plugin eval` and `mikmik code-review eval`.

#[macro_use]
extern crate mikmik_core;

use mikmik_core::{
    agent, agent_hooks, agent_import, api, argv, argv_fast, config, console, early_input, editor_permissions, env_registry, fable_consent,
    flags, image_input, js_text, managed_settings, mcp, mcp_login, memory_stamp, model, node_path, oauth, org_state, platform, plugin_list,
    plugin_market, plugin_validate, policy_helpers, policy_limits, prompt, requested_model_id, runtime_env, skills, suggest_similar,
    temp_root, terminal_io, tips, tools, tui, unicode_norm, util, wif,
};

#[path = "../../../src/code_review_eval/mod.rs"]
pub mod code_review_eval;
#[path = "../../../src/plugin_eval/mod.rs"]
pub mod plugin_eval;
