//! A model that the catalog lists and this build does not know takes over the
//! name of its family. The rows have the shape of the published ones, which
//! state neither a default output size nor every capability.

use super::*;
use crate::agent::{resolve_model_alias, tier_default_model};
use crate::model_catalog::published::{self, Catalog};
use crate::permissions::Mode;
use crate::plan_model;
use serde_json::{json, Value};

const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

fn newer_row(id: &str, family: &str, name: &str) -> Value {
    json!({
        "id": id, "name": name, "description": "From the catalog", "section": "main", "offered_on": ["first_party", "bedrock"],
        "runtime": {
            "family": family, "max_input_tokens": 500_000, "max_output_tokens": 64_000,
            "effort_levels": ["low", "medium", "high"], "default_effort": "high",
            "capabilities": ["adaptive_thinking", "-context_management"]
        }
    })
}

/// Starts to use a list with these rows that names version 9 for each family.
pub(super) fn install_rows(rows: &[Value]) {
    let config = json!({
        "id": "cc", "models": rows,
        "provider_alias_targets": {
            "opus": {"default": "claude-opus-9"}, "sonnet": {"default": "claude-sonnet-9"},
            "haiku": {"default": "claude-haiku-9"}, "fable": {"default": "claude-fable-9"}
        }
    });
    published::install(Some(Catalog { surface: "cc".into(), config: serde_json::from_value(config).unwrap(), state: None }), false);
}

pub(crate) fn install_newer_models() {
    install_rows(&[
        newer_row("claude-opus-9", "opus", "Opus 9"),
        newer_row("claude-sonnet-9", "sonnet", "Sonnet 9"),
        newer_row("claude-haiku-9", "haiku", "Haiku 9"),
        newer_row("claude-fable-9", "fable", "Fable 9"),
    ]);
}

fn compiled(family: &str) -> String {
    family_alias(family).unwrap().to_string()
}

#[test]
fn a_newer_model_in_the_list_takes_over_the_name_of_its_family() {
    if !crate::runtime_env::alone("model::newest_tests::a_newer_model_in_the_list_takes_over_the_name_of_its_family") {
        return;
    }
    plan_model::set_setting(Some("opusplan"));
    for family in FAMILIES {
        assert_eq!(resolve_model_alias(family), compiled(family), "without a list");
    }
    assert_eq!(plan_model::resolve(Mode::Plan, "claude-sonnet-5-5"), compiled("opus"), "without a list");

    install_newer_models();
    for family in FAMILIES {
        assert_eq!(resolve_model_alias(family), format!("claude-{family}-9"));
        assert_eq!(resolve_model_alias(&format!("{family}[1m]")), format!("claude-{family}-9[1m]"));
        assert_eq!(family_default(family), format!("claude-{family}-9"));
    }
    assert_eq!(resolve_model_alias("opusplan"), "claude-sonnet-9", "opusplan executes with Sonnet");
    assert_eq!(plan_model::resolve(Mode::Plan, "claude-sonnet-9"), "claude-opus-9", "opusplan plans with Opus");
    assert!(tier_default_model().starts_with("claude-opus-9"), "the default is {}", tier_default_model());
    assert_eq!(resolve_model_alias("claude-opus-5"), "claude-opus-5", "a full model id stays");

    crate::runtime_env::set_var("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-5");
    assert_eq!(plan_model::resolve(Mode::Plan, "claude-sonnet-9"), "claude-opus-5", "the variable of the user wins");
}

#[test]
fn a_row_that_this_build_must_not_run_never_takes_over_a_name() {
    if !crate::runtime_env::alone("model::newest_tests::a_row_that_this_build_must_not_run_never_takes_over_a_name") {
        return;
    }
    install_newer_models();
    assert_eq!(resolve_model_alias("opus"), "claude-opus-9", "the unchanged row is accepted");

    let refused = [
        ("disabled", "/disabled", json!(true)),
        ("deprecated", "/section", json!("deprecated")),
        ("confidential", "/confidential", json!(true)),
        ("for a newer build", "/min_claude_code_version", json!("99.0.0")),
        ("for no released build", "/min_claude_code_version", Value::Null),
        ("without a name", "/name", json!(" ")),
        ("not on the Claude API", "/offered_on", json!(["bedrock"])),
        ("another family", "/runtime/family", json!("sonnet")),
        ("a window that is too small", "/runtime/max_input_tokens", json!(10)),
        ("a window that is too large", "/runtime/max_input_tokens", json!(1e12)),
        ("no output size", "/runtime/max_output_tokens", Value::Null),
        ("a default above the ceiling", "/runtime/default_output_tokens", json!(128_000)),
        ("a wrong effort level", "/runtime/default_effort", json!("extreme")),
        ("another id on the API", "/provider_ids", json!({"first_party": "claude-other-9"})),
    ];
    for (why, path, value) in refused {
        let mut row = newer_row("claude-opus-9", "opus", "Opus 9");
        let (parent, key) = path.rsplit_once('/').unwrap();
        row.pointer_mut(parent).unwrap()[key] = value;
        install_rows(&[row]);
        assert_eq!(resolve_model_alias("opus"), compiled("opus"), "{why}");
    }
    for id in ["claude-opus-9-fast", "claude-opus-9-latest", "claude-opus-9-20270101", "claude-9-opus", "gpt-9"] {
        install_rows(&[newer_row(id, "opus", "Opus 9")]);
        assert_eq!(resolve_model_alias("opus"), compiled("opus"), "{id}");
    }
}

#[test]
fn a_newer_model_keeps_its_own_values_and_takes_the_rest_from_its_family() {
    if !crate::runtime_env::alone("model::newest_tests::a_newer_model_keeps_its_own_values_and_takes_the_rest_from_its_family") {
        return;
    }
    install_newer_models();
    let (newer, older) = ("claude-opus-9", compiled("opus"));

    assert_eq!(crate::config::context_window(newer), 500_000);
    assert_eq!(output_limits(newer).1, 64_000);
    assert_eq!(default_effort(newer), "high");
    assert_eq!(has_capability(newer, "context_management"), Some(false), "the row says no");

    for capability in ["lean_prompt", "refusal_fallback", "rejects_disabled_thinking", "mid_conv_tool_change"] {
        assert_eq!(has_capability(newer, capability), has_capability(&older, capability), "{capability}");
    }
    assert!(supports_auto_mode(newer));
    assert_eq!(crate::advisor::rank(newer), crate::advisor::rank(&older));

    assert_eq!(crate::prompt::model_display_name(newer), "Opus 9");
    assert_eq!(display("opus").as_deref(), Some("Opus 9"));
    assert_eq!(knowledge_cutoff_text(newer), None, "the date of the older model would be false");
}

#[test]
fn a_client_without_a_chosen_model_uses_the_newest_sonnet() {
    if !crate::runtime_env::alone("model::newest_tests::a_client_without_a_chosen_model_uses_the_newest_sonnet") {
        return;
    }
    crate::runtime_env::remove_var("ANTHROPIC_MODEL");
    crate::runtime_env::set_var("ANTHROPIC_API_KEY", "test-key");
    install_newer_models();
    let client = crate::api::ApiClient::from_settings(&crate::config::Settings::default(), None, false).unwrap();
    assert_eq!(client.model(), "claude-sonnet-9");
}

#[test]
fn an_image_for_a_newer_model_keeps_the_token_limit_of_its_family() {
    if !crate::runtime_env::alone("model::newest_tests::an_image_for_a_newer_model_keeps_the_token_limit_of_its_family") {
        return;
    }
    install_newer_models();
    for family in FAMILIES {
        let newer = crate::image_input::limits_for(&format!("claude-{family}-9"));
        assert_eq!(newer, crate::image_input::limits_for(&compiled(family)), "{family}");
        assert!(newer.max_image_tokens.is_some(), "{family}");
    }
}

#[test]
fn a_newer_model_gets_the_system_prompt_of_its_family() {
    if !crate::runtime_env::alone("model::newest_tests::a_newer_model_gets_the_system_prompt_of_its_family") {
        return;
    }
    install_newer_models();
    for family in FAMILIES {
        let newer = crate::prompt::harness_source(&format!("claude-{family}-9"));
        assert!(newer == crate::prompt::harness_source(&compiled(family)), "{family}");
    }
}

/// The API refuses the check of auto mode on the newest Sonnet and Opus.
#[test]
fn a_newer_model_never_becomes_the_classifier_of_auto_mode() {
    if !crate::runtime_env::alone("model::newest_tests::a_newer_model_never_becomes_the_classifier_of_auto_mode") {
        return;
    }
    install_newer_models();
    for newer in ["claude-sonnet-9", "claude-opus-9"] {
        assert_eq!(crate::classifier::vetted(Some(newer), "env"), None, "{newer}");
        crate::runtime_env::set_var("ANTHROPIC_DEFAULT_SONNET_MODEL", newer);
        let chosen = crate::classifier::probe_model("claude-opus-9").unwrap();
        assert_eq!(chosen.trim_end_matches("[1m]"), "claude-sonnet-5", "{newer}");
    }
}

#[test]
fn fast_mode_of_a_newer_model_costs_what_its_family_costs() {
    if !crate::runtime_env::alone("model::newest_tests::fast_mode_of_a_newer_model_costs_what_its_family_costs") {
        return;
    }
    install_newer_models();
    let older = crate::fast_mode::tier_rates(&compiled("opus"));
    assert!(older.is_some());
    assert_eq!(crate::fast_mode::tier_rates("claude-opus-9"), older);
}

#[test]
fn fast_mode_stays_with_a_model_that_offers_it() {
    if !crate::runtime_env::alone("model::newest_tests::fast_mode_stays_with_a_model_that_offers_it") {
        return;
    }
    install_newer_models();
    assert!(!crate::fast_mode::model_supports("claude-opus-9"));
    assert_eq!(crate::fast_mode::model_display(), "Opus 5.5", "the newest Opus that has fast mode");

    let mut row = newer_row("claude-opus-9", "opus", "Opus 9");
    row["fast_mode"] = json!({"type": "toggle", "name": "Fast mode"});
    install_rows(&[row]);
    assert!(crate::fast_mode::model_supports("claude-opus-9"));
    assert_eq!(crate::fast_mode::model_display(), "Opus 9");
}
