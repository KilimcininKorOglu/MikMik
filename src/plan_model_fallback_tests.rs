//! A plan model that the account does not have hands the plan to the fallback
//! model. The execution model stays the one that the setting names.

use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::compact_tests::{conversation, messages_api, options, session_runtime};
use super::{resolve, set_setting};
use crate::permissions::Mode;
use crate::tools::Runtime;

fn wire(model: &str) -> String {
    model.trim_end_matches("[1m]").to_string()
}

/// Runs one turn on the model that the session rests on, as print mode and the
/// screen do, and gives the models that the API was asked for, in order. A
/// client that gets a 404 asks the same model once more without a stream, which
/// counts as one question here.
pub(super) async fn turn(rt: &Arc<Runtime>, seen: &Mutex<Vec<Value>>, fallbacks: &[String]) -> Vec<String> {
    let resting = rt.model.lock().unwrap().clone();
    let mut opts = options(&resting);
    opts.fallback_models = fallbacks.to_vec();
    let before = seen.lock().unwrap().len();
    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let scope = rt.api.request_scope().unwrap();
    crate::agent::run(rt.clone(), opts, conversation(), tx, scope).await.expect("the turn ran");
    let mut asked: Vec<String> = seen.lock().unwrap()[before..].iter().map(|body| body["model"].as_str().unwrap().to_string()).collect();
    asked.dedup();
    asked
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_model_that_fails_leaves_the_execution_model_alone() {
    if !crate::runtime_env::alone("plan_model::fallback_tests::a_plan_model_that_fails_leaves_the_execution_model_alone") {
        return;
    }
    let dir = crate::util::test_kit::scratch("plan-fallback");
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", dir.join("config"));
    let sonnet = crate::model::family_default("sonnet");
    let haiku = crate::model::family_default("haiku");
    set_setting(Some("opusplan"));
    let planned = wire(&resolve(Mode::Plan, &sonnet));
    let (url, seen) = messages_api(Some(planned.clone())).await;
    let rt = session_runtime(&url, &dir, Mode::Plan, &sonnet);
    let fallbacks = [haiku.clone()];

    assert_eq!(turn(&rt, &seen, &fallbacks).await, [planned.clone(), haiku.clone()], "the fallback plans");
    assert_eq!(*rt.model.lock().unwrap(), sonnet, "the execution model stays");
    assert_eq!(turn(&rt, &seen, &fallbacks).await, [planned, haiku], "the next plan turn asks the plan model again");

    rt.policy.lock().unwrap().mode = Mode::Default;
    assert_eq!(turn(&rt, &seen, &fallbacks).await, [sonnet], "the plan runs on the execution model");
    std::fs::remove_dir_all(dir).unwrap();
}
