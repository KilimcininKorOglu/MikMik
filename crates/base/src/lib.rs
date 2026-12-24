//! The parts that need nothing else of MikMik: the platform calls, the session
//! environment, the parsers and the small helpers. The core library
//! (`mikmik_core`) is above this crate and re-exports every module.

// The tests of a crate above this one link this library with `test-support`,
// which turns on its test helpers but none of its tests.
#![cfg_attr(feature = "test-support", allow(dead_code, unused_imports, unused_macros))]

#[path = "../../../src/argv.rs"]
pub mod argv;
#[path = "../../../src/boring_pem.rs"]
pub mod boring_pem;
#[path = "../../../src/demo_mode.rs"]
pub mod demo_mode;
#[path = "../../../src/early_input.rs"]
pub mod early_input;
#[path = "../../../src/env_registry.rs"]
pub mod env_registry;
#[path = "../../../src/fs_wake.rs"]
pub mod fs_wake;
#[path = "../../../src/git_remote.rs"]
pub mod git_remote;
#[path = "../../../src/host_notes.rs"]
pub mod host_notes;
#[path = "../../../src/http_service/mod.rs"]
pub mod http_service;
#[path = "../../../src/launchd.rs"]
pub mod launchd;
#[path = "../../../src/memory_text.rs"]
pub mod memory_text;
#[path = "../../../src/node_path.rs"]
pub mod node_path;
#[path = "../../../src/pkcs8_decrypt.rs"]
pub mod pkcs8_decrypt;
#[path = "../../../src/platform.rs"]
pub mod platform;
#[path = "../../../src/plugin_containment.rs"]
pub mod plugin_containment;
#[path = "../../../src/qr.rs"]
pub mod qr;
#[path = "../../../src/redact_secrets.rs"]
pub mod redact_secrets;
#[path = "../../../src/runtime_env.rs"]
pub mod runtime_env;
#[path = "../../../src/schema_check.rs"]
pub mod schema_check;
#[path = "../../../src/schema_lint.rs"]
pub mod schema_lint;
#[path = "../../../src/slashmenu.rs"]
pub mod slashmenu;
#[path = "../../../src/suggestion.rs"]
pub mod suggestion;
#[path = "../../../src/tool_defer.rs"]
pub mod tool_defer;
#[path = "../../../src/tz_aliases.rs"]
pub mod tz_aliases;
#[path = "../../../src/unicode_norm.rs"]
pub mod unicode_norm;
#[path = "../../../src/util.rs"]
pub mod util;
#[path = "../../../src/workflow_metadata.rs"]
pub mod workflow_metadata;
#[path = "../../../src/workflow_parse/mod.rs"]
pub mod workflow_parse;
