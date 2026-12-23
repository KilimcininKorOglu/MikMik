//! The compiled models against the official tables of 2026-12-23: the models
//! overview, the pricing page, and the model configuration, fast mode and
//! Amazon Bedrock pages of the Claude Code documentation.

use super::*;
use crate::agent::resolve_model_alias;
use crate::model_catalog::{alias_default, by_id, catalog_provider};
use crate::onboarding::provider::bedrock_tiers;

const OPUS: &str = "claude-opus-5-6";
const SONNET: &str = "claude-sonnet-5-6";

#[test]
fn each_name_runs_the_model_of_the_official_table() {
    if !crate::runtime_env::alone("model::release_tests::each_name_runs_the_model_of_the_official_table") {
        return;
    }
    crate::runtime_env::set_var("AWS_REGION", "us-east-1");
    let table = [
        (None, OPUS, SONNET, "claude-haiku-5-5"),
        (Some("CLAUDE_CODE_USE_ANTHROPIC_AWS"), OPUS, SONNET, "claude-haiku-4-5"),
        (Some("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD"), OPUS, SONNET, "claude-haiku-4-5"),
        (Some("CLAUDE_CODE_USE_BEDROCK"), OPUS, SONNET, "claude-haiku-4-5"),
        (Some("CLAUDE_CODE_USE_VERTEX"), OPUS, SONNET, "claude-haiku-4-5"),
        (Some("CLAUDE_CODE_USE_FOUNDRY"), OPUS, SONNET, "claude-haiku-4-5"),
        // Mantle serves no 5.6 model.
        (Some("CLAUDE_CODE_USE_MANTLE"), "claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-4-5"),
    ];
    for (switch, opus, sonnet, haiku) in table {
        if let Some(name) = switch {
            crate::runtime_env::set_var(name, "1");
        }
        for (family, expected) in [("opus", opus), ("sonnet", sonnet), ("haiku", haiku), ("fable", "claude-fable-5-2")] {
            assert_eq!(resolve_model_alias(family), expected, "{switch:?}");
            assert_eq!(alias_default(family, catalog_provider(crate::tips::provider())), Some(expected), "{switch:?}");
        }
        if let Some(name) = switch {
            crate::runtime_env::remove_var(name);
        }
    }
}

/// "With an EU or Asia Pacific prefix: Opus 5.5 and Sonnet 4.5 each stay the
/// default until your account lists the 5.6 version under a regional prefix."
#[test]
fn a_bedrock_default_does_not_leave_the_region_of_the_account() {
    if !crate::runtime_env::alone("model::release_tests::a_bedrock_default_does_not_leave_the_region_of_the_account") {
        return;
    }
    let start = |listed: &[&str], region: &str| {
        let listed: Vec<String> = listed.iter().map(|id| id.to_string()).collect();
        let [(sonnet, _), (opus, _), ..] = bedrock_tiers(&listed, region);
        (sonnet, opus)
    };
    let pair = |sonnet: &str, opus: &str| (sonnet.to_string(), opus.to_string());
    let older = pair("eu.anthropic.claude-sonnet-4-5-20250929-v1:0", "eu.anthropic.claude-opus-5-5");
    assert_eq!(start(&[], "eu-west-1"), older, "nothing is listed");
    assert_eq!(start(&["global.anthropic.claude-opus-5-6", "global.anthropic.claude-sonnet-5-6"], "eu-west-1"), older, "only the global profile is listed");
    assert_eq!(
        start(&["eu.anthropic.claude-opus-5-6", "eu.anthropic.claude-sonnet-5-6"], "eu-west-1"),
        pair("eu.anthropic.claude-sonnet-5-6", "eu.anthropic.claude-opus-5-6")
    );
    assert_eq!(
        start(&["au.anthropic.claude-opus-5-6"], "ap-southeast-2"),
        pair("apac.anthropic.claude-sonnet-4-5-20250929-v1:0", "au.anthropic.claude-opus-5-6")
    );
    assert_eq!(start(&[], "us-east-1"), pair("us.anthropic.claude-sonnet-5-6", "us.anthropic.claude-opus-5-6"));

    crate::runtime_env::set_var("CLAUDE_CODE_USE_BEDROCK", "1");
    crate::runtime_env::set_var("AWS_REGION", "eu-west-1");
    assert_eq!((resolve_model_alias("sonnet"), resolve_model_alias("opus")), pair("claude-sonnet-4-5", "claude-opus-5-5"));
    crate::runtime_env::set_var("ANTHROPIC_BEDROCK_REGION_PREFIX", "global");
    assert_eq!((resolve_model_alias("sonnet"), resolve_model_alias("opus")), pair(SONNET, OPUS), "the person asked for the global profile");
}

#[test]
fn the_5_6_models_have_the_values_of_the_official_tables() {
    if !crate::runtime_env::alone("model::release_tests::the_5_6_models_have_the_values_of_the_official_tables") {
        return;
    }
    for (model, name, price, writes) in [
        (OPUS, "Opus 5.6", (4.0, 20.0, 0.2, 5.0), (5.0, 8.0)),
        (SONNET, "Sonnet 5.6", (2.0, 10.0, 0.1, 2.5), (2.5, 4.0)),
    ] {
        assert_eq!(display(model).as_deref(), Some(name));
        assert_eq!(rates(model), price, "{model}");
        assert_eq!(cache_write_rates(model, 1_000), Some(writes), "{model}");
        assert_eq!(crate::config::context_window(model), 1_000_000, "{model}");
        assert_eq!(output_limits(model).1, 128_000, "{model}");
        assert_eq!(default_effort(model), "medium", "{model}");
        assert_eq!(knowledge_cutoff(model), Some("October 2026"), "{model}");
        assert_eq!(crate::image_input::limits_for(model).max_image_tokens, Some(4784), "{model}");
        for capability in ["effort", "xhigh_effort", "max_effort", "adaptive_thinking", "rejects_disabled_thinking", "refusal_fallback"] {
            assert_eq!(has_capability(model, capability), Some(true), "{model} {capability}");
        }
        let entry = by_id(model).unwrap();
        for provider in ["firstParty", "vertex", "foundry", "anthropicAws", "anthropicGoogleCloud"] {
            assert_eq!(entry.on(provider), Some(model), "{provider}");
        }
        assert_eq!(entry.on("bedrock"), Some(format!("us.anthropic.{model}").as_str()));
        assert_eq!(entry.on("mantle"), None);
        assert_eq!(crate::classifier::vetted(Some(model), "env"), None, "{model} refuses the check of auto mode");
    }
}

#[test]
fn fast_mode_follows_the_official_table() {
    if !crate::runtime_env::alone("model::release_tests::fast_mode_follows_the_official_table") {
        return;
    }
    use crate::fast_mode::{model_display, model_supports, price_text, promotion, tier_rates};
    for (model, offered) in [("claude-fable-5-2", true), ("claude-opus-5-5", true), ("claude-opus-5", true), (OPUS, false), ("claude-opus-4-8", false), (SONNET, false)] {
        assert_eq!(model_supports(model), offered, "{model}");
    }
    assert_eq!(model_display(), "Opus 5.5");
    let moved = promotion(OPUS).flatten().map(|model| canonical(&model));
    assert_eq!(moved.as_deref(), Some("claude-opus-5-5"), "/fast moves to a model that has it");
    assert_eq!(price_text("claude-fable-5-2"), "$16/$80 per Mtok");
    assert_eq!(price_text("claude-opus-5-5"), "$8/$40 per Mtok");
    assert_eq!(tier_rates("claude-fable-5-2"), Some((16.0, 80.0, 0.4, 20.0)));
    assert_eq!(tier_rates(OPUS), Some((8.0, 40.0, 0.4, 10.0)));

    crate::runtime_env::set_var("CLAUDE_CODE_USE_VERTEX", "1");
    for (model, offered) in [("claude-fable-5-2", true), (OPUS, true), ("claude-opus-5-5", false)] {
        assert_eq!(model_supports(model), offered, "{model} on Vertex");
    }
}

/// "New sessions start on Opus 5.5 at fast mode pricing until you select Opus
/// 5.6. This applies when your account's default model or your saved `opus`
/// alias would start you on Opus 5.6."
#[test]
fn with_fast_mode_on_a_session_starts_on_an_opus_that_has_it() {
    if !crate::runtime_env::alone("model::release_tests::with_fast_mode_on_a_session_starts_on_an_opus_that_has_it") {
        return;
    }
    let dir = crate::util::test_kit::scratch("fast-start");
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
    std::fs::write(dir.join(".claude.json"), r#"{"penguinModeOrgEnabled":true}"#).unwrap();
    let start = |model: &str, requested: Option<&str>| crate::fast_mode::starting_model(model.to_string(), requested, false);
    assert_eq!(start(OPUS, None), OPUS, "fast mode is off");

    std::fs::write(dir.join("settings.json"), r#"{"fastMode":true}"#).unwrap();
    crate::config::load_settings(&dir, None, None, false);
    assert_eq!(start("claude-opus-5-6[1m]", None), "claude-opus-5-5[1m]", "the default of the account");
    assert_eq!(start(OPUS, Some("opus")), "claude-opus-5-5");
    assert_eq!(start("claude-opus-5-6[1m]", Some("opus[1m]")), "claude-opus-5-5[1m]");
    assert_eq!(start(OPUS, Some(OPUS)), OPUS, "a full model id stays");
    assert_eq!(start(SONNET, None), SONNET, "another family stays");
    assert_eq!(start("claude-opus-5-5", None), "claude-opus-5-5");
    crate::runtime_env::set_var("ANTHROPIC_DEFAULT_OPUS_MODEL", OPUS);
    assert_eq!(start(OPUS, Some("opus")), OPUS, "the person pinned this version");
    std::fs::remove_dir_all(dir).unwrap();
}

/// "Claude Code doesn't rewrite Amazon Bedrock inference profile IDs or ARNs
/// you configure yourself; Anthropic-format model IDs resolve through the same
/// mapping as the `/model` picker."
#[test]
fn a_cloud_request_names_the_version_that_was_asked_for() {
    if !crate::runtime_env::alone("model::release_tests::a_cloud_request_names_the_version_that_was_asked_for") {
        return;
    }
    use crate::api::lane::{Bedrock, BedrockAuth, Foundry, FoundryAuth, Lane, Vertex};
    let bedrock = |region: &str| Lane::Bedrock(Bedrock { region: region.into(), base_url: String::new(), auth: BedrockAuth::Skip }, None);
    let us = bedrock("us-east-1");
    for (asked, sent) in [
        (OPUS, "us.anthropic.claude-opus-5-6"),
        (SONNET, "us.anthropic.claude-sonnet-5-6"),
        ("claude-opus-5-5", "us.anthropic.claude-opus-5-5"),
        ("claude-sonnet-5-5", "us.anthropic.claude-sonnet-5-5"),
        ("claude-opus-4-8[1m]", "us.anthropic.claude-opus-4-8"),
        ("claude-sonnet-4-5", "us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
        ("global.anthropic.claude-opus-5-5", "global.anthropic.claude-opus-5-5"),
        ("arn:aws:bedrock:us-east-1:1:inference-profile/eu.anthropic.claude-opus-5-5", "arn:aws:bedrock:us-east-1:1:inference-profile/eu.anthropic.claude-opus-5-5"),
        ("my-deployment", "my-deployment"),
    ] {
        assert_eq!(us.wire_model(asked), sent, "{asked}");
    }
    assert_eq!(bedrock("eu-west-1").wire_model(OPUS), "eu.anthropic.claude-opus-5-6", "a version that is asked for by its id");

    let vertex = Lane::Vertex(Vertex { region: "global".into(), base_url: String::new(), project: None, token: None }, None);
    for (asked, sent) in [
        (OPUS, OPUS),
        ("claude-sonnet-5-5", "claude-sonnet-5-5"),
        ("claude-opus-4-1", "claude-opus-4-1@20250805"),
        ("claude-sonnet-4-5@20991231", "claude-sonnet-4-5@20991231"),
    ] {
        assert_eq!(vertex.wire_model(asked), sent, "{asked}");
    }

    let foundry = Lane::Foundry(Foundry { base_url: String::new(), auth: FoundryAuth::Organization }, None);
    for asked in [OPUS, SONNET, "claude-opus-5-5", "claude-sonnet-5-5"] {
        assert_eq!(foundry.wire_model(asked), asked);
    }
}

/// "When unset, `VERTEX_REGION_CLAUDE_5_5_OPUS` applies, unless it's global and
/// you set `CLOUD_ML_REGION`."
#[test]
fn a_vertex_region_of_5_5_also_holds_for_5_6() {
    if !crate::runtime_env::alone("model::release_tests::a_vertex_region_of_5_5_also_holds_for_5_6") {
        return;
    }
    use crate::api::lane::vertex_region_for;
    use crate::runtime_env::{remove_var, set_var};
    for (model, own, older) in [
        (OPUS, "VERTEX_REGION_CLAUDE_5_6_OPUS", "VERTEX_REGION_CLAUDE_5_5_OPUS"),
        (SONNET, "VERTEX_REGION_CLAUDE_5_6_SONNET", "VERTEX_REGION_CLAUDE_5_5_SONNET"),
    ] {
        remove_var("CLOUD_ML_REGION");
        set_var(older, "europe-west1");
        assert_eq!(vertex_region_for(model), "europe-west1");
        set_var(older, "global");
        assert_eq!(vertex_region_for(model), "global");
        set_var("CLOUD_ML_REGION", "us-central1");
        assert_eq!(vertex_region_for(model), "us-central1");
        set_var(own, "asia-east1");
        assert_eq!(vertex_region_for(model), "asia-east1");
        set_var(own, "not a region");
        assert_eq!(vertex_region_for(model), "us-central1");
    }
}

#[test]
fn each_flagged_request_moves_to_the_model_of_the_official_table() {
    if !crate::runtime_env::alone("model::release_tests::each_flagged_request_moves_to_the_model_of_the_official_table") {
        return;
    }
    use crate::refusal_fallback::{Next, Refusal, Turn};
    for (from, category, to) in [
        (OPUS, "cyber", "claude-opus-4-8"),
        (OPUS, "bio", "claude-opus-5"),
        (OPUS, "cryptanalysis", "claude-opus-5-5"),
        (OPUS, "frontier_llm", "claude-opus-5-5"),
        (SONNET, "cyber", "claude-sonnet-5"),
        (SONNET, "bio", "claude-sonnet-5-5"),
        (SONNET, "cryptanalysis", "claude-sonnet-5-5"),
        (SONNET, "frontier_llm", "claude-sonnet-5"),
    ] {
        let details = serde_json::json!({"category": category});
        let mut turn = Turn::default();
        let armed = turn.arm(from, true, false);
        let Next::Fallback { model, .. } = turn.next(from, armed.as_deref(), &Refusal { details: Some(&details), request_id: None }) else {
            panic!("{from} has no fallback for {category}");
        };
        assert_eq!(canonical(&model), to, "{from} {category}");
    }
}

#[test]
fn an_advisor_ranks_at_or_above_the_main_model() {
    if !crate::runtime_env::alone("model::release_tests::an_advisor_ranks_at_or_above_the_main_model") {
        return;
    }
    let candidates = ["claude-fable-5", "claude-opus-4-8", "claude-opus-5", "claude-opus-5-5", OPUS, "claude-sonnet-5", "claude-sonnet-5-5", SONNET];
    for (main, accepted) in [
        (SONNET, vec!["claude-fable-5", "claude-opus-5", "claude-opus-5-5", OPUS, SONNET]),
        ("claude-sonnet-5-5", vec!["claude-fable-5", "claude-opus-5", "claude-opus-5-5", OPUS, "claude-sonnet-5-5", SONNET]),
        (OPUS, vec!["claude-fable-5", "claude-opus-5", "claude-opus-5-5", OPUS]),
        ("claude-opus-4-8", vec!["claude-fable-5", "claude-opus-4-8", "claude-opus-5", "claude-opus-5-5", OPUS, "claude-sonnet-5-5", SONNET]),
    ] {
        assert!(crate::advisor::supports(main), "{main}");
        let found: Vec<&str> = candidates.into_iter().filter(|advisor| crate::advisor::capable(main, advisor)).collect();
        assert_eq!(found, accepted, "{main}");
    }
}

#[test]
fn every_system_prompt_names_the_newest_models() {
    if !crate::runtime_env::alone("model::release_tests::every_system_prompt_names_the_newest_models") {
        return;
    }
    let newest = "Fable 5.2: 'claude-fable-5-2', Opus 5.6: 'claude-opus-5-6', Sonnet 5.6: 'claude-sonnet-5-6', Haiku 5.5: 'claude-haiku-5-5'";
    for model in ["claude-haiku-4-5", "claude-haiku-5-5", "claude-opus-4-8", "claude-opus-5", OPUS, SONNET, "claude-fable-5", "claude-fable-5-1", "claude-fable-5-2", "claude-mythos-5", "claude-mythos-5-1", "claude-mythos-5-2"] {
        assert!(crate::prompt::harness_source(model).contains(newest), "{model}");
    }
}
