//! `fableplan` plans with Fable and executes with Opus, `fablesonnet` plans with
//! Fable and executes with Sonnet. A user who declines the credits that Fable
//! costs gets the execution model in plan mode, and is not asked again.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::compact_tests::{messages_api, session_runtime};
use super::fallback_tests::turn;
use super::{for_main, plan_family, resolve, set_setting, setting};
use crate::fable_consent::{self, Choice};
use crate::permissions::Mode;
use crate::tools::Runtime;

/// The setting, the family that plans and the family that executes.
const FABLE_PAIRS: [(&str, &str, &str); 2] = [("fableplan", "fable", "opus"), ("fablesonnet", "fable", "sonnet")];

/// Starts with an empty configuration directory that holds these files.
fn configured(name: &str, files: &[(&str, Value)]) -> std::path::PathBuf {
    let dir = crate::util::test_kit::scratch(name);
    for (file, content) in files {
        std::fs::write(dir.join(file), content.to_string()).unwrap();
    }
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
    dir
}

#[test]
fn a_fable_pair_plans_with_fable_and_executes_with_its_second_family() {
    if !crate::runtime_env::alone("plan_model::pair_tests::a_fable_pair_plans_with_fable_and_executes_with_its_second_family") {
        return;
    }
    crate::model::newest_tests::install_newer_models();
    for (name, plan, run) in FABLE_PAIRS {
        for (typed, window) in [(name.to_string(), ""), (format!("{name}[1m]"), "[1m]"), (name.to_ascii_uppercase(), "")] {
            set_setting(Some(&typed));
            let execution = crate::requested_model_id(&typed);
            assert_eq!(execution, format!("claude-{run}-9{window}"), "{typed} executes");
            assert_eq!(resolve(Mode::Default, &execution), execution, "{typed} executes");
            assert_eq!(resolve(Mode::Plan, &execution), format!("claude-{plan}-9{window}"), "{typed} plans");
        }
    }
}

#[tokio::test]
async fn a_long_conversation_does_not_change_the_plan_model_of_a_fable_pair() {
    if !crate::runtime_env::alone("plan_model::pair_tests::a_long_conversation_does_not_change_the_plan_model_of_a_fable_pair") {
        return;
    }
    let dir = configured("pair-long", &[]);
    let rt = Runtime::for_test_session(&dir);
    let mut session = crate::session::Session::create(&dir, "claude-opus-5-5", None, None).unwrap();
    session.record.last_usage_tokens = 900_000;
    *rt.session.lock().unwrap() = Some(session);
    for (name, _, run) in FABLE_PAIRS {
        set_setting(Some(name));
        let execution = crate::model::family_default(run);
        rt.policy.lock().unwrap().mode = Mode::Plan;
        assert!(for_main(&rt, &execution).starts_with("claude-fable"), "{name} plans with {}", for_main(&rt, &execution));
        rt.policy.lock().unwrap().mode = Mode::Default;
        assert_eq!(for_main(&rt, &execution), execution, "{name} executes");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_organization_without_fable_plans_with_the_execution_model() {
    if !crate::runtime_env::alone("plan_model::pair_tests::an_organization_without_fable_plans_with_the_execution_model") {
        return;
    }
    let dir = configured("pair-ban", &[("settings.json", json!({"availableModels": ["opus", "sonnet"]}))]);
    crate::config::load_settings(&dir, None, Some("user"), false);
    for (name, _, run) in FABLE_PAIRS {
        set_setting(Some(name));
        let execution = crate::model::family_default(run);
        assert_eq!(resolve(Mode::Plan, &execution), execution, "{name}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fable_pair_is_picked_and_saved_like_every_other_model() {
    if !crate::runtime_env::alone("plan_model::pair_tests::a_fable_pair_is_picked_and_saved_like_every_other_model") {
        return;
    }
    let dir = configured("pair-save", &[]);
    let rt = Runtime::for_test(&dir);
    for (name, _, _) in FABLE_PAIRS {
        set_setting(None);
        let answer = crate::localcmd::resolve("config", &format!("model={name}"), "claude-haiku-5-5", false, &rt).unwrap().text;
        assert_eq!(setting().as_deref(), Some(name), "{answer}");
        let saved: Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(saved["model"], name, "{answer}");

        set_setting(None);
        let answer = crate::localcmd::resolve("model", name, "claude-haiku-5-5", false, &rt).unwrap().text;
        assert_eq!(setting().as_deref(), Some(name), "{answer}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_fable_pair_is_shown_with_both_families() {
    let shown = |name: &str| crate::model_switch::display_name(Some(name), "");
    assert_eq!(shown("fableplan"), "Fable in plan mode, else Opus");
    assert_eq!(shown("fablesonnet"), "Fable in plan mode, else Sonnet");
    assert_eq!(shown("opusplan"), "Opus in plan mode, else Sonnet");
}

/// Answers every consent question with the next choice, and keeps the model
/// that each question offers instead.
fn answer_questions(choices: Vec<Choice>) -> Arc<Mutex<Vec<Option<String>>>> {
    let offered: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let log = offered.clone();
    let mut questions = fable_consent::serve();
    tokio::spawn(async move {
        for choice in choices {
            let Some(question) = questions.recv().await else { return };
            log.lock().unwrap().push(question.fallback);
            assert!(question.reply.send(choice).is_ok(), "the turn waits for the answer");
        }
    });
    offered
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_fable_plans_with_the_execution_model_and_is_not_asked_again() {
    if !crate::runtime_env::alone("plan_model::pair_tests::a_declined_fable_plans_with_the_execution_model_and_is_not_asked_again") {
        return;
    }
    let saved = json!({"model": "fablesonnet"});
    let dir = configured("pair-decline", &[("settings.json", saved.clone()), (".claude.json", json!({"cachedExtraUsageDisabledReason": null}))]);
    crate::runtime_env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "test-token");
    let sonnet = crate::model::family_default("sonnet");
    set_setting(Some("fablesonnet"));
    let fable = resolve(Mode::Plan, &sonnet);
    let refused = crate::quota_state::Limits { error_code: Some("credits_required".into()), ..Default::default() };
    fable_consent::note_refusal(&fable, &refused, Some("overage_not_provisioned"), "");
    assert!(fable_consent::needs_prompt(&fable), "Fable needs a consent here");

    let offered = answer_questions(vec![Choice::SwitchDefault, Choice::Consent]);
    let (url, seen) = messages_api(None).await;
    let rt = session_runtime(&url, &dir, Mode::Plan, &sonnet);
    let first = turn(&rt, &seen, &[]).await;
    assert_eq!(first, [sonnet.clone()], "the execution model plans");
    assert_eq!(*offered.lock().unwrap(), [Some(sonnet.clone())], "the question offers the execution model");
    assert_eq!(plan_family("fablesonnet"), None, "/status names no plan model");
    assert_eq!(turn(&rt, &seen, &[]).await, [sonnet.clone()]);
    assert_eq!(offered.lock().unwrap().len(), 1, "the session asks once");

    assert_eq!(*rt.model.lock().unwrap(), sonnet, "the execution model stays");
    assert_eq!(fable_consent::take_switch(), None, "the session keeps its model");
    assert_eq!(setting().as_deref(), Some("fablesonnet"));
    let settings: Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings, saved, "the saved model stays");

    set_setting(Some("fablesonnet"));
    assert_eq!(turn(&rt, &seen, &[]).await, [fable], "a new choice asks again, and Fable plans after a consent");
    assert_eq!(offered.lock().unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}
