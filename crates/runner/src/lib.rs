//! `mikmik self-hosted-runner` and `mikmik self-hosted-agent-proxy`: a machine
//! of one's own that runs cloud sessions.
#![cfg_attr(not(unix), allow(unused_imports))]

#[macro_use]
extern crate mikmik_core;

use mikmik_core::{
    api, bash_guards, bridge, bundled_assets, claudeai_plugins, config, daemon_client, env_registry, hosted_session, js_text,
    managed_settings, mcp_login, onboarding, platform, runtime_env, sandbox, startup_guards, temp_root, tips, unicode_norm, util, ws,
};

#[path = "../../../src/runner/mod.rs"]
pub mod runner;
