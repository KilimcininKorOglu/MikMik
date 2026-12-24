//! `mikmik relay`: the server of a person's own for `/remote-control`. The
//! rules that a session shares with it are in `src/bridge/relay_rules.rs`.

#[macro_use]
extern crate mikmik_core;

use mikmik_core::{bridge, config, env_registry, http_service, platform, transcript, util};
#[cfg(test)]
use mikmik_core::{runtime_env, tools};

#[path = "../../../src/relay/mod.rs"]
pub mod relay;
