//! Plan mode follows the model setting that is in force: the one that the last
//! command chose, or none while a refusal holds the session on its fallback.

use super::{resolve, set_setting, setting};
use crate::permissions::Mode;
use crate::tools::Runtime;

fn run(rt: &Runtime, command: &str, args: &str) -> String {
    crate::localcmd::resolve(command, args, "claude-haiku-5-5", false, rt).expect("the command answers").text
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_switches_the_model_also_switches_the_plan_model() {
    if !crate::runtime_env::alone("plan_model::switch_tests::a_command_that_switches_the_model_also_switches_the_plan_model") {
        return;
    }
    let dir = crate::util::test_kit::scratch("plan-switch");
    crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
    let rt = Runtime::for_test(&dir);
    let sonnet = crate::model::family_default("sonnet");

    for (command, plan, plain) in [("config", "model=opusplan", "model=sonnet"), ("model", "opusplan", "sonnet")] {
        set_setting(None);
        let answer = run(&rt, command, plan);
        assert_eq!(setting().as_deref(), Some("opusplan"), "/{command}: {answer}");
        assert!(resolve(Mode::Plan, &sonnet).starts_with("claude-opus"), "/{command} {plan} plans with Opus");
        assert_eq!(resolve(Mode::Default, &sonnet), sonnet, "/{command} {plan} executes with Sonnet");

        let answer = run(&rt, command, plain);
        assert_eq!(setting().as_deref(), Some("sonnet"), "/{command}: {answer}");
        assert_eq!(resolve(Mode::Plan, &sonnet), sonnet, "/{command} {plain} ends the plan model");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_refusal_that_moves_the_session_moves_plan_mode_too() {
    if !crate::runtime_env::alone("plan_model::switch_tests::a_refusal_that_moves_the_session_moves_plan_mode_too") {
        return;
    }
    let sonnet = crate::model::family_default("sonnet");
    set_setting(Some("opusplan"));
    let planned = resolve(Mode::Plan, &sonnet);
    let fallback = "claude-opus-5";
    assert_ne!(planned, fallback);

    crate::refusal_fallback::latch_model(fallback, setting(), &planned, false);
    assert_eq!(resolve(Mode::Plan, fallback), fallback, "the refused model does not get the next plan turn");
    assert_eq!(setting().as_deref(), Some("opusplan"), "the choice of the user stays, for the way back");

    crate::refusal_fallback::unlatch_model();
    assert_eq!(resolve(Mode::Plan, &sonnet), planned, "/model brings the plan model back");
}
