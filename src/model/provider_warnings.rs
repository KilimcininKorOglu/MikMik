//! Startup warnings on Bedrock and Vertex: region settings that don't fit the
//! session's models, and `[1m]` on only some of the model settings.

/// One provider warning in the session header.
#[derive(Debug, PartialEq, Eq)]
pub struct Warning {
    pub key: String,
    pub text: String,
}

const SMALL_FAST_REGION: &str = "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION";
const VERTEX_DEFAULT_REGION: &str = "us-east5";
const PINS: [&str; 5] = [
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
];

/// What the warnings read.
pub(crate) struct Inputs<'a> {
    pub provider: &'a str,
    /// A trimmed, non-empty environment variable.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The model the session runs, as sent to the provider.
    pub session_model: &'a str,
    /// The `model` setting, when `ANTHROPIC_MODEL` is unset.
    pub model_setting: Option<&'a str>,
    /// Whether a setting's value comes from managed settings alone.
    pub managed: &'a dyn Fn(&str) -> bool,
    /// The `VERTEX_REGION_CLAUDE_*` variables that are set.
    pub vertex_vars: &'a [String],
    /// The region of the AWS shared config profile.
    pub shared_region: &'a dyn Fn() -> Option<String>,
}

/// The warnings for a session on `model`, an alias or a model id.
pub fn startup(model: &str) -> Vec<Warning> {
    let provider = crate::tips::provider();
    if !matches!(provider, "bedrock" | "vertex") {
        return Vec::new();
    }
    let session_model = crate::requested_model_id(model);
    let env = |name: &str| crate::runtime_env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    let model_setting = crate::config::merged_setting("model")
        .and_then(|value| value.as_str().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string))
        .filter(|value| super::same_model(value, &session_model));
    let managed = managed_names();
    let vertex_vars: Vec<String> = crate::runtime_env::vars()
        .filter(|(name, value)| name.starts_with("VERTEX_REGION_CLAUDE_") && !value.trim().is_empty())
        .map(|(name, _)| name)
        .collect();
    warnings(&Inputs {
        provider,
        env: &env,
        session_model: &session_model,
        model_setting: model_setting.as_deref(),
        managed: &|name: &str| managed.iter().any(|known| known == name),
        vertex_vars: &vertex_vars,
        shared_region: &crate::onboarding::provider::shared_config_region,
    })
}

/// Model settings that only managed settings give a value.
fn managed_names() -> Vec<String> {
    let sources = crate::config::setting_by_source("env");
    let mut names: Vec<String> = sources
        .iter()
        .filter(|(source, _)| source == "policySettings")
        .filter_map(|(_, env)| env.as_object())
        .flat_map(|env| env.keys().cloned())
        .filter(|name| sources.iter().all(|(source, env)| source == "policySettings" || env.get(name).is_none()))
        .collect();
    let model = crate::config::setting_by_source("model");
    if !model.is_empty() && model.iter().all(|(source, _)| source == "policySettings") {
        names.push("model".into());
    }
    names
}

pub(crate) fn warnings(inputs: &Inputs) -> Vec<Warning> {
    let mut out = match inputs.provider {
        "bedrock" if (inputs.env)("ANTHROPIC_BEDROCK_BASE_URL").is_none() => bedrock(inputs),
        "vertex" if (inputs.env)("ANTHROPIC_VERTEX_BASE_URL").is_none() => vertex(inputs),
        "bedrock" | "vertex" => Vec::new(),
        _ => return Vec::new(),
    };
    out.extend(partial_1m(inputs));
    out
}

fn warning(key: impl Into<String>, text: String) -> Warning {
    Warning { key: key.into(), text }
}

fn aws_region(inputs: &Inputs) -> String {
    (inputs.env)("AWS_REGION")
        .or_else(|| (inputs.env)("AWS_DEFAULT_REGION"))
        .or_else(|| (inputs.shared_region)())
        .unwrap_or_else(|| "us-east-1".into())
}

fn bedrock(inputs: &Inputs) -> Vec<Warning> {
    if crate::env_registry::parse_bool((inputs.env)("CLAUDE_CODE_SKIP_BEDROCK_AUTH").as_deref()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let region = aws_region(inputs);
    let small_region = (inputs.env)(SMALL_FAST_REGION);
    if small_region.as_deref().is_some_and(|value| crate::api::lane::region_shaped(value).is_none()) {
        out.push(warning(
            format!("region:{SMALL_FAST_REGION}"),
            format!("{SMALL_FAST_REGION} isn't a valid region name · using {region} instead · correct it and restart"),
        ));
    }
    let mut checked = None;
    for name in ["ANTHROPIC_DEFAULT_HAIKU_MODEL", "ANTHROPIC_SMALL_FAST_MODEL"] {
        if name == "ANTHROPIC_SMALL_FAST_MODEL" && small_region.is_some() {
            continue;
        }
        let Some(id) = (inputs.env)(name) else { continue };
        if checked.as_ref() != Some(&id) && mismatched(&id, &region) {
            out.push(warning(format!("region:{name}"), format!("AWS region {region} can't run {id} · requests to that model fail · change its prefix or AWS_REGION and restart")));
            checked = Some(id);
        }
    }
    out
}

pub(super) fn mismatched(id: &str, region: &str) -> bool {
    !id.starts_with("arn:") && super::served::bedrock_profile_prefix(id).is_some_and(|prefix| !prefix_fits(prefix, region))
}

fn prefix_fits(prefix: &str, region: &str) -> bool {
    match prefix {
        "global" => true,
        "us-gov" => region.starts_with("us-gov-"),
        "us" => region.starts_with("us-") && !region.starts_with("us-gov-"),
        "eu" => region.starts_with("eu-"),
        "apac" => region.starts_with("ap-"),
        "jp" => matches!(region, "ap-northeast-1" | "ap-northeast-3"),
        "au" => matches!(region, "ap-southeast-2" | "ap-southeast-4"),
        _ => true,
    }
}

fn vertex(inputs: &Inputs) -> Vec<Warning> {
    let mut out = Vec::new();
    let shaped = |name: &str| (inputs.env)(name).map(|value| crate::api::lane::region_shaped(&value));
    let fallback = match shaped("CLOUD_ML_REGION") {
        Some(Some(region)) => region,
        Some(None) => {
            out.push(warning(
                "region:CLOUD_ML_REGION",
                format!("CLOUD_ML_REGION isn't a valid region name \u{b7} using {VERTEX_DEFAULT_REGION} instead \u{b7} correct it and restart"),
            ));
            VERTEX_DEFAULT_REGION.into()
        }
        None => VERTEX_DEFAULT_REGION.into(),
    };
    let models = std::iter::once(inputs.session_model.to_string()).chain(PINS.iter().filter_map(|name| (inputs.env)(name)));
    let mut invalid: Vec<&str> = Vec::new();
    for model in models {
        let var = crate::api::lane::vertex_region_var(&crate::model::canonical(&model));
        if var == "CLOUD_ML_REGION" || invalid.contains(&var) {
            continue;
        }
        if shaped(var) == Some(None) {
            invalid.push(var);
            out.push(warning(format!("region:{var}"), format!("{var} isn't a valid region name \u{b7} using {fallback} instead \u{b7} correct it and restart")));
        }
    }
    out.extend(unset_vertex_region(inputs, &shaped, &fallback));
    out
}

/// The warning for a session model without a region of its own, when every other
/// model has the same region.
fn unset_vertex_region(inputs: &Inputs, shaped: &dyn Fn(&str) -> Option<Option<String>>, fallback: &str) -> Option<Warning> {
    let session = crate::model::canonical(inputs.session_model);
    let var = crate::api::lane::vertex_region_var(&session);
    let set = crate::api::lane::vertex_region_set(&session, &|name| shaped(name).flatten()).is_some();
    if set || shaped("CLOUD_ML_REGION").is_some() || shaped(var).is_some() {
        return None;
    }
    let mut regions = inputs.vertex_vars.iter().filter_map(|name| shaped(name).flatten());
    let other = regions.next().filter(|other| other != fallback && regions.all(|region| region == *other))?;
    let shown = crate::model_catalog::by_id(inputs.session_model).and_then(|entry| entry.vertex).unwrap_or(inputs.session_model);
    Some(warning(format!("region:{var}"), format!("No Vertex region is set for {shown} · it runs in {fallback}, not {other} · set CLOUD_ML_REGION")))
}

fn has_1m(value: &str) -> bool {
    value.to_ascii_lowercase().ends_with("[1m]")
}

/// `[1m]` on some model settings and not on others, among the settings that
/// name a model where the tag selects the 1M context window.
fn partial_1m(inputs: &Inputs) -> Vec<Warning> {
    if crate::config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") == Some(true) {
        return Vec::new();
    }
    let main = match (inputs.env)("ANTHROPIC_MODEL") {
        Some(value) => Some(("ANTHROPIC_MODEL", value)),
        None => inputs.model_setting.map(|value| ("model", value.to_string())),
    };
    let settings: Vec<(&str, String)> = main
        .into_iter()
        .chain(["ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_SONNET_MODEL"].into_iter().filter_map(|name| (inputs.env)(name).map(|value| (name, value))))
        .filter(|(_, value)| matches!(crate::model_catalog::key_for_spelling(value), Some("opus46" | "sonnet46")))
        .collect();
    let (with, without): (Vec<_>, Vec<_>) = settings.iter().partition(|(_, value)| has_1m(value));
    let Some((present, _)) = with.into_iter().find(|(_, tagged)| without.iter().any(|(_, bare)| super::same_model(tagged, bare))) else {
        return Vec::new();
    };
    let missing: Vec<&str> = without.iter().map(|(name, _)| *name).collect();
    let add = if missing.iter().all(|name| (inputs.managed)(*name)) { "an admin can add it in managed settings" } else { "add it if you want 1M" };
    vec![warning(
        format!("missing-1m:{}", missing.join(",")),
        format!("[1m] is in {present} but not in {} · context is 200k tokens where it's missing · {add}", missing.join(" or ")),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_shared_region() -> Option<String> {
        None
    }

    fn run(provider: &str, session_model: &str, env: &[(&str, &str)], managed: &[&str]) -> Vec<Warning> {
        let get = |name: &str| env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
        let vertex_vars: Vec<String> = env.iter().filter(|(key, _)| key.starts_with("VERTEX_REGION_CLAUDE_")).map(|(key, _)| key.to_string()).collect();
        let is_managed = |name: &str| managed.contains(&name);
        warnings(&Inputs {
            provider,
            env: &get,
            session_model,
            model_setting: None,
            managed: &is_managed,
            vertex_vars: &vertex_vars,
            shared_region: &no_shared_region,
        })
    }

    fn texts(warnings: &[Warning]) -> Vec<&str> {
        warnings.iter().map(|warning| warning.text.as_str()).collect()
    }

    #[test]
    fn custom_endpoints_skip_region_checks_but_keep_context_warnings() {
        for (provider, url, region) in [
            ("bedrock", "ANTHROPIC_BEDROCK_BASE_URL", SMALL_FAST_REGION),
            ("vertex", "ANTHROPIC_VERTEX_BASE_URL", "CLOUD_ML_REGION"),
        ] {
            let env = [(url, "http://localhost"), (region, "not a region"), ("ANTHROPIC_MODEL", "claude-opus-4-6[1m]"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-6")];
            let result = run(provider, "claude-haiku-4-5", &env, &[]);
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].key, "missing-1m:ANTHROPIC_DEFAULT_OPUS_MODEL");
        }
    }

    #[test]
    fn a_bedrock_profile_for_another_geography_warns_with_the_region_it_runs_in() {
        let env = [("AWS_REGION", "us-east-1"), ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "apac.anthropic.claude-haiku-4-5-20251001-v1:0")];
        assert_eq!(
            texts(&run("bedrock", "eu.anthropic.claude-opus-5-5", &env, &[])),
            [
                "AWS region us-east-1 can't run apac.anthropic.claude-haiku-4-5-20251001-v1:0 · requests to that model fail · change its prefix or AWS_REGION and restart",
            ]
        );
    }

    #[test]
    fn fitting_global_and_arn_ids_do_not_warn() {
        let env = [("AWS_REGION", "ap-northeast-1"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "jp.anthropic.claude-opus-5-5"), ("ANTHROPIC_DEFAULT_SONNET_MODEL", "global.anthropic.claude-sonnet-5-5")];
        assert!(run("bedrock", "apac.anthropic.claude-sonnet-5-5", &env, &[]).is_empty());
        assert!(run("bedrock", "arn:aws:bedrock:eu-west-1:1:inference-profile/eu.anthropic.claude-opus-5-5", &[("AWS_REGION", "us-east-1")], &[]).is_empty());
        assert!(mismatched("us.anthropic.claude-opus-5-5", "us-gov-west-1"));
        assert!(run("bedrock", "haiku", &[("ANTHROPIC_DEFAULT_HAIKU_MODEL", "eu.anthropic.claude-haiku-5-5"), ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1")], &[]).is_empty());
    }

    #[test]
    fn an_invalid_small_fast_region_falls_back_to_the_main_region() {
        let env = [("AWS_DEFAULT_REGION", "eu-central-1"), ("ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION", "eu central"), ("ANTHROPIC_SMALL_FAST_MODEL", "eu.anthropic.claude-haiku-4-5-20251001-v1:0")];
        assert_eq!(
            run("bedrock", "eu.anthropic.claude-opus-5-5", &env, &[]),
            [Warning {
                key: "region:ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION".into(),
                text: "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION isn't a valid region name \u{b7} using eu-central-1 instead \u{b7} correct it and restart".into(),
            }]
        );
        let skipped = [env[0], env[1], env[2], ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1")];
        assert!(run("bedrock", "haiku", &skipped, &[]).is_empty());
        let elsewhere = [("AWS_REGION", "eu-west-1"), ("ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION", "us-west-2"), ("ANTHROPIC_SMALL_FAST_MODEL", "eu.anthropic.claude-haiku-4-5-20251001-v1:0")];
        assert!(run("bedrock", "eu.anthropic.claude-opus-5-5", &elsewhere, &[]).is_empty());
    }

    #[test]
    fn vertex_warns_about_invalid_regions_and_a_model_with_no_region_of_its_own() {
        let env = [("VERTEX_REGION_CLAUDE_4_5_SONNET", "europe-west1"), ("CLOUD_ML_REGION", "not a region")];
        assert_eq!(
            texts(&run("vertex", "claude-sonnet-5-5", &env, &[])),
            [
                "CLOUD_ML_REGION isn't a valid region name \u{b7} using us-east5 instead \u{b7} correct it and restart",
            ]
        );
        assert_eq!(
            texts(&run("vertex", "claude-haiku-4-5", &env[..1], &[])),
            ["No Vertex region is set for claude-haiku-4-5@20251001 · it runs in us-east5, not europe-west1 · set CLOUD_ML_REGION"]
        );
        assert!(run("vertex", "claude-haiku-4-5", &[env[0], ("VERTEX_REGION_CLAUDE_4_6_OPUS", "us-central1")], &[]).is_empty());
        let invalid = [("VERTEX_REGION_CLAUDE_5_5_SONNET", "europe west1"), ("CLOUD_ML_REGION", "global")];
        assert_eq!(
            texts(&run("vertex", "claude-sonnet-5-5", &invalid, &[])),
            ["VERTEX_REGION_CLAUDE_5_5_SONNET isn't a valid region name \u{b7} using global instead \u{b7} correct it and restart"]
        );
        assert!(run("vertex", "claude-sonnet-5-5", &[("VERTEX_REGION_CLAUDE_5_5_SONNET", "europe-west1")], &[]).is_empty());
        assert!(run("vertex", "claude-sonnet-5-5", &[], &[]).is_empty());
    }

    #[test]
    fn one_m_on_only_some_model_settings_warns_and_names_where_it_is() {
        let env = [("ANTHROPIC_MODEL", "us.anthropic.claude-sonnet-4-6"), ("ANTHROPIC_DEFAULT_SONNET_MODEL", "us.anthropic.claude-sonnet-4-6[1m]"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "us.anthropic.claude-opus-4-6")];
        assert!(run("bedrock", "haiku", &env[1..], &[]).is_empty());
        let found = run("bedrock", "haiku", &env, &[]);
        assert_eq!(
            found,
            [Warning {
                key: "missing-1m:ANTHROPIC_MODEL,ANTHROPIC_DEFAULT_OPUS_MODEL".into(),
                text: "[1m] is in ANTHROPIC_DEFAULT_SONNET_MODEL but not in ANTHROPIC_MODEL or ANTHROPIC_DEFAULT_OPUS_MODEL · context is 200k tokens where it's missing · add it if you want 1M".into(),
            }]
        );
        let managed = run("vertex", "haiku", &[("ANTHROPIC_MODEL", "claude-opus-4-6[1m]"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-6")], &["ANTHROPIC_DEFAULT_OPUS_MODEL"]);
        assert!(managed[0].text.ends_with(" \u{b7} an admin can add it in managed settings"), "{managed:?}");
    }

    #[test]
    fn one_m_is_not_asked_of_models_where_the_tag_does_nothing() {
        let env = [("ANTHROPIC_DEFAULT_SONNET_MODEL", "claude-sonnet-4-6[1m]"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-5-5")];
        assert!(run("vertex", "claude-opus-5-5", &env, &[]).is_empty());
        assert!(run("foundry", "claude-opus-4-6", &[("ANTHROPIC_DEFAULT_SONNET_MODEL", "claude-sonnet-4-6[1m]"), ("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-6")], &[]).is_empty());
    }
}
