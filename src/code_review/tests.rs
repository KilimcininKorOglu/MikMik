use super::*;
use serde_json::Value;

fn golden(bytes: &[u8]) -> Value {
    use std::io::Read;
    let mut text = String::new();
    flate2::read::GzDecoder::new(bytes).read_to_string(&mut text).expect("golden gzip");
    serde_json::from_str(&text).expect("golden json")
}

fn cell_named(name: &str) -> Cell {
    match name {
        "bugs-low-v1" => Cell::Low,
        "bugs-conventions-v1" => Cell::High,
        "bugs-conventions-xhigh-v1" => Cell::Xhigh,
        "bugs-conventions-max-v1" => Cell::Max,
        "o5-bmin" => Cell::Minimal,
        _ => panic!("unknown cell {name}"),
    }
}

fn cap_of(value: &Value) -> Option<Cap> {
    match value {
        Value::Null => None,
        Value::String(text) if text == "all" => Some(Cap::All),
        Value::Number(number) => number.as_u64().map(Cap::Count),
        other => panic!("cap {other}"),
    }
}

fn first_difference(left: &str, right: &str) -> String {
    let at = left.bytes().zip(right.bytes()).position(|(a, b)| a != b).unwrap_or(left.len().min(right.len()));
    let from = at.saturating_sub(80);
    format!(
        "differs at byte {at}:\n  ours:  {:?}\n  bundle: {:?}",
        left.get(from..(at + 80).min(left.len())).unwrap_or(""),
        right.get(from..(at + 80).min(right.len())).unwrap_or("")
    )
}

#[test]
fn every_cell_renders_the_bundle_recipe_for_each_output_agent_and_cap() {
    let gold = golden(include_bytes!("golden/di.json.gz"));
    let texts = gold["texts"].as_array().unwrap();
    for case in gold["cases"].as_array().unwrap() {
        let cell = cell_named(case["cell"].as_str().unwrap());
        let tool = case["tool"].as_bool().unwrap();
        let agent = case["agent"].as_bool().unwrap();
        let cap = cap_of(&case["cap"]);
        let want = texts[case["text"].as_u64().unwrap() as usize].as_str().unwrap();
        let output = if tool { Output::Tool } else { Output::Json };
        let got = templates::recipe(cell, output, agent, cap);
        assert!(got == want, "di({cell:?}, tool={tool}, agent={agent}, cap={cap:?}) {}", first_difference(&got, want));
    }
}

#[test]
fn arguments_parse_as_the_bundle_parses_them() {
    let gold = golden(include_bytes!("golden/parse.json.gz"));
    for case in gold.as_array().unwrap() {
        let args = case["args"].as_str().unwrap();
        let want = &case["parsed"];
        let got = parse(args);
        assert_eq!(got.explicit, want["explicit"].as_str(), "explicit of {args:?}");
        assert_eq!(got.target, want["target"].as_str().unwrap(), "target of {args:?}");
        assert_eq!(got.comment, want["comment"].as_bool().unwrap(), "comment of {args:?}");
        assert_eq!(got.fix, want["fix"].as_bool().unwrap(), "fix of {args:?}");
        assert_eq!(got.post, want["post"].as_bool().unwrap(), "post of {args:?}");
        assert_eq!(got.ultra_fallback, want["ultraFallback"].as_bool().unwrap(), "ultra of {args:?}");
        assert_eq!(got.unrecognized_level.as_deref(), want["unrecognizedLevel"].as_str(), "unrecognized of {args:?}");
        assert_eq!(got.max_findings_ignored, want["maxFindingsIgnored"].as_bool().unwrap(), "ignored of {args:?}");
        let max = match &want["maxFindings"] {
            Value::Null => None,
            Value::String(text) if text == "all" => Some(MaxFindings::All),
            Value::String(text) if text == "default" => Some(MaxFindings::Default),
            Value::Number(number) => Some(MaxFindings::Count(number.as_u64().unwrap())),
            other => panic!("maxFindings {other}"),
        };
        assert_eq!(got.max_findings, max, "max of {args:?}");
    }
}

fn session_of(ctx: &Value) -> Session {
    let text = |key: &str| ctx[key].as_str().map(str::to_string);
    let env = |key: &str| ctx["env"][key].as_str().map(str::to_string);
    let tools: Vec<&str> = ctx["tools"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    let facts = RouteFacts {
        preload: false,
        subagent: ctx["subagent"].as_bool().unwrap(),
        print_format: text("printFormat"),
        report_findings_tool: tools.contains(&templates::REPORT_FINDINGS),
        report_findings_env: env("CLAUDE_CODE_REPORT_FINDINGS").is_some(),
        client_platform: text("clientPlatform"),
        entrypoint: env("CLAUDE_CODE_ENTRYPOINT"),
        remote: env("CLAUDE_CODE_REMOTE").is_some(),
        environment_kind: env("CLAUDE_CODE_ENVIRONMENT_KIND"),
        gate: ctx["gates"]["tengu_purring_micali"].as_bool().unwrap_or(true),
    };
    let config = &ctx["config"];
    let last_effort = config["codeReviewLastEffort"].as_str().and_then(level);
    let last_max_findings = match &config["codeReviewLastMaxFindings"] {
        Value::String(text) if text == "all" => Some(Cap::All),
        Value::Number(number) => number.as_u64().filter(|count| *count > 0).map(Cap::Count),
        _ => None,
    };
    let session_effort: Option<&'static str> = ctx["sessionEffort"].as_str().and_then(level);
    let no_effort = ctx["noEffort"].as_bool().unwrap();
    let tip = text("tip");
    let reason = text("ultraReason");
    let repo = ctx["repo"].as_object().map(|repo| Repo {
        host: repo["host"].as_str().unwrap().into(),
        owner: repo["owner"].as_str().unwrap().into(),
        name: repo["name"].as_str().unwrap().into(),
    });
    Session {
        model: ctx["model"].as_str().unwrap().to_string(),
        filter_grades: ctx["gates"]["tengu_vast_fog"].as_bool().unwrap_or(false),
        preload: false,
        subagent: facts.subagent,
        route: route(&facts),
        agent_tool: tools.contains(&"Agent"),
        non_interactive: !ctx["interactive"].as_bool().unwrap(),
        coordinator: ctx["coordinator"].as_bool().unwrap(),
        last_effort,
        last_max_findings,
        ultra: Ultra {
            available: ctx["ultraAvailable"].as_bool().unwrap(),
            rolled_out: ctx["ultraRolledOut"].as_bool().unwrap(),
            command: ctx["ultraCommand"].as_bool().unwrap(),
        },
        repo,
        fit: Box::new(move |turn| if no_effort { None } else { turn.or(session_effort) }),
        review_md: Box::new(|_, _| None),
        prose_tip: Box::new(move || tip.clone()),
        ultra_reason: Box::new(move || reason.clone()),
    }
}

fn review_text(gold: &Value, case: &Value) -> String {
    let index = case["text"].as_u64().unwrap() as usize;
    [case["prefix"].as_str().unwrap(), gold["texts"][index].as_str().unwrap(), case["suffix"].as_str().unwrap()].concat()
}

#[test]
fn reviews_render_the_bundle_prompt_effort_context_and_notice_for_every_level_and_flag() {
    let gold = golden(include_bytes!("golden/di.json.gz"));
    for case in gold["reviews"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let args = case["args"].as_str().unwrap();
        let mut session = session_of(&case["ctx"]);
        let expected = review_text(&gold, case);
        let got = render(args, &session);
        assert!(got == expected, "{name} ({args:?}) {}", first_difference(&got, &expected));
        assert_eq!(effort(args, &session), case["effort"].as_str(), "{name}: effort");
        assert_eq!(forks(&session), case["context"] == "fork", "{name}: context");
        if case["ctx"]["interactive"].as_bool().unwrap() {
            let parsed = parse(args);
            if let Some(explicit) = parsed.explicit {
                session.last_effort = Some(explicit);
            }
            if let Some(typed) = parsed.max_findings {
                session.last_max_findings = match typed {
                    MaxFindings::Count(count) => Some(Cap::Count(count)),
                    MaxFindings::All => Some(Cap::All),
                    MaxFindings::Default => None,
                };
            }
            assert_eq!(reuse_notice(args, &session).as_deref(), case["notice"].as_str(), "{name}: notice");
        }
    }
}

#[test]
fn a_typed_review_forks_at_its_cell_effort_unless_report_findings_keeps_it_inline() {
    let gold = golden(include_bytes!("golden/di.json.gz"));
    let case = gold["reviews"].as_array().unwrap().iter().find(|case| case["name"] == "sonnet5-low-fork").unwrap();
    let session = session_of(&case["ctx"]);
    let branch = launch("low feature-branch", &session);
    assert!(branch.prompt.contains("git diff <remote>/HEAD...<sha>"));
    assert!(branch.prompt.contains("git fetch --unshallow <remote> <target> <default branch>"));
    assert!(!launch("low 123", &session).prompt.contains("git fetch --unshallow"));
    let commit = launch("low 0123456789abcdef", &session);
    assert!(commit.prompt.contains("git show <sha>:<path>"));
    assert!(commit.prompt.contains("git grep -n <pattern> <sha> -- <path>"));
    let review = launch("low", &session);
    assert!(review.fork);
    assert_eq!(review.effort, Some("low"));
    assert_eq!(review.prompt, review_text(&gold, case));
    let case = gold["reviews"].as_array().unwrap().iter().find(|case| case["name"] == "sonnet5-low-spawn").unwrap();
    let inline = launch("low", &session_of(&case["ctx"]));
    assert!(!inline.fork);
    assert!(inline.prompt.contains("ReportFindings call"));
}

#[test]
fn a_review_on_opus_5_6_follows_the_rules_for_opus_5_5_or_later() {
    let gold = golden(include_bytes!("golden/di.json.gz"));
    let case = gold["reviews"].as_array().unwrap().iter().find(|case| case["name"] == "sonnet5-low-fork").unwrap();
    let review = |model: &str, filter_grades: bool, args: &str| {
        let session = Session { model: model.into(), filter_grades, ..session_of(&case["ctx"]) };
        render(args, &session)
    };
    for (filter_grades, args) in [(false, "medium"), (false, "high"), (true, "low"), (true, "xhigh")] {
        let newest = review("claude-opus-5-6", filter_grades, args);
        assert_eq!(newest, review("claude-opus-5-5", filter_grades, args), "{args}");
        assert_ne!(newest, review("claude-opus-5", filter_grades, args), "{args}");
    }
}

#[test]
fn remotes_name_their_repository_and_forge() {
    let repo = Repo::parse("git@github.com:acme/app.git").unwrap();
    assert_eq!((repo.host.as_str(), repo.owner.as_str(), repo.name.as_str()), ("github.com", "acme", "app"));
    let repo = Repo::parse("https://gitlab.example.com:8443/group/proj.git").unwrap();
    assert_eq!((repo.host.as_str(), repo.name.as_str()), ("gitlab.example.com:8443", "proj"));
    let deep = Repo::parse("git@gitlab.com:group/sub/proj.git").unwrap();
    assert_eq!((deep.owner.as_str(), deep.name.as_str()), ("group/sub", "proj"));
    assert_eq!(forge("www.GitHub.com."), "github");
    assert_eq!(forge("gitlab.com:22"), "gitlab");
    assert_eq!(forge("ssh.bitbucket.org"), "bitbucket");
}

#[test]
fn branch_reviews_fetch_missing_history_instead_of_comparing_unrelated_tips() {
    let cases = golden(include_bytes!("golden/di.json.gz"));
    let session = session_of(&cases["reviews"][0]["ctx"]);
    let branch = render("feature-branch", &session);
    assert!(branch.contains("git diff <remote>/HEAD...<sha>"));
    assert!(branch.contains("git fetch --unshallow <remote> <target> <default branch>"));
    assert!(!render("", &session).contains("git fetch --unshallow"));
}

#[test]
fn a_commit_review_reads_objects_in_place_without_changing_checkout() {
    let cases = golden(include_bytes!("golden/di.json.gz"));
    let session = session_of(&cases["reviews"][0]["ctx"]);
    let revision = render("e4c899f", &session);
    assert!(revision.contains("git show <sha>:<path>"));
    assert!(revision.contains("git grep -n <pattern> <sha> -- <path>"));
    assert!(!render("https://github.com/acme/app/pull/77", &session).contains("git show <sha>:<path>"));
}

#[test]
fn commands_typed_after_a_review_stay_its_target() {
    let cwd = std::env::temp_dir().join(format!("review-stacked-{}", uuid::Uuid::new_v4().simple()));
    let env = crate::skills::SlashEnv { cwd: &cwd, session_id: "test", model: "haiku", interactive: true, effort: "high" };
    assert!(!crate::skills::stackable("code-review", &env));
    assert!(!crate::skills::stackable("review", &env));
    assert_eq!(parse("/simplify /security-review src").target, "/simplify /security-review src");
    assert_eq!(parse("high /simplify src").target, "/simplify src");
}

#[test]
fn an_inline_review_runs_its_turn_at_its_own_level() {
    let gold = golden(include_bytes!("golden/di.json.gz"));
    let case = gold["reviews"].as_array().unwrap().iter().find(|case| case["name"] == "sonnet5-low-spawn").unwrap();
    let inline = launch("low", &session_of(&case["ctx"]));
    assert!(!inline.fork);
    assert_eq!(inline.effort, Some("low"));
}
