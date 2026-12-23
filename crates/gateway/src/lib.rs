//! `mikmik gateway`: the server that gives an organization's developers one
//! address and one login for the model providers it configures.

#[macro_use]
extern crate mikmik_core;

use mikmik_core::{
    api, bundled_assets, chrome, config, console, env_registry, http_service, managed_settings, model, model_catalog, permissions, platform,
    runtime_env, skills,
};

#[path = "../../../src/gateway/mod.rs"]
pub mod gateway;
