pub(crate) mod cases_file;
pub(crate) mod checkout;
pub(crate) mod child;
pub(crate) mod cli;
pub(crate) mod find;
pub(crate) mod format;
pub(crate) mod git;
pub(crate) mod judge;
pub(crate) mod place;
pub(crate) mod process;
pub(crate) mod reviewer;
pub(crate) mod rules;
pub(crate) mod run;
pub(crate) mod schema;
pub(crate) mod scores;
pub(crate) mod set_ops;
pub(crate) mod show;
pub(crate) mod signal;
pub(crate) mod store;
pub(crate) mod yaml_out;

use std::io::{IsTerminal, Read, Write};
use std::path::Path;

use serde_json::Value;

use place::{read_set_file, Place, SetFile};
use schema::{cases_unknown, config_unknown, read_cases, read_config, Case, Config, CASES_FILE, CONFIG_FILE};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fault {
    pub(crate) message: String,
    pub(crate) telemetry: Option<String>,
    pub(crate) class: Option<&'static str>,
}

impl Fault {
    pub(crate) fn new(message: impl Into<String>, telemetry: impl Into<String>) -> Fault {
        Fault { message: message.into(), telemetry: Some(telemetry.into()), class: None }
    }

    pub(crate) fn with_class(message: impl Into<String>, telemetry: impl Into<String>, class: &'static str) -> Fault {
        Fault { message: message.into(), telemetry: Some(telemetry.into()), class: Some(class) }
    }

    pub(crate) fn plain(message: impl Into<String>) -> Fault {
        Fault { message: message.into(), telemetry: None, class: None }
    }

    pub(crate) fn is_refusal(&self) -> bool {
        self.telemetry.is_some()
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    Done(String),
    Partly { code: &'static str, stdout: String },
    Refused { code: &'static str, message: String },
}

pub(crate) fn refused(code: &'static str, message: &str) -> Outcome {
    Outcome::Refused { code, message: format::ef(message) }
}

#[derive(Clone, Debug)]
pub(crate) struct Set {
    pub(crate) config: Config,
    pub(crate) cases: Vec<Case>,
    pub(crate) config_text: String,
    pub(crate) cases_text: String,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn read_set(place: &Place) -> Result<Set, Vec<String>> {
    let config_file = read_set_file(place, CONFIG_FILE);
    let cases_file = read_set_file(place, CASES_FILE);
    let config = match &config_file {
        SetFile::Text(text) => read_config(text),
        SetFile::Unread { error, .. } => Err(vec![error.clone()]),
    };
    let cases = match &cases_file {
        SetFile::Text(text) => read_cases(text, CASES_FILE),
        SetFile::Unread { error, .. } => Err(vec![error.clone()]),
    };
    match (config, cases, config_file, cases_file) {
        (Ok(config), Ok(cases), SetFile::Text(config_text), SetFile::Text(cases_text)) => {
            let notes = [(CONFIG_FILE, config_unknown(&config)), (CASES_FILE, cases_unknown(&cases_text, &cases))]
                .into_iter()
                .filter(|(_, keys)| !keys.is_empty())
                .map(|(file, keys)| format!("Ignored in {file}: {keys}. Check the spelling, or update Claude Code."))
                .collect();
            Ok(Set { config, cases, config_text, cases_text, notes })
        }
        (config, cases, _, _) => Err(config.err().into_iter().flatten().chain(cases.err().into_iter().flatten()).collect()),
    }
}

pub(crate) fn load_set(place: &Place) -> Result<Set, Outcome> {
    match read_set(place) {
        Ok(set) => Ok(set),
        Err(errors) => {
            let missing = [CONFIG_FILE, CASES_FILE].iter().all(|name| matches!(read_set_file(place, name), SetFile::Unread { missing: true, .. }));
            Err(if missing {
                refused(
                    "no_set",
                    &format!(
                        "No eval set in {}. /eval-builder builds one with you, and \"claude code-review eval init\" makes an empty one.",
                        place.eval_dir.display()
                    ),
                )
            } else {
                refused("bad_set", &errors.join("\n"))
            })
        }
    }
}

pub(crate) fn is_invocation(args: &[String]) -> bool {
    args.windows(2).any(|pair| pair[0] == "code-review" && pair[1] == "eval")
}

fn eval_on() -> bool {
    crate::config::growthbook_feature("tengu_melodic_tide") == Some(Value::Bool(true))
}

fn eval_model(requested: Option<&str>) -> String {
    let selected = requested.map(str::to_owned)
        .or_else(|| crate::runtime_env::var("ANTHROPIC_MODEL").ok())
        .or_else(|| {
            let sources = crate::config::settings_sources();
            if crate::model::access::use_org_instead_of_saved(&sources) {
                return None;
            }
            sources.iter().rev().find_map(|(_, settings)| settings.get("model")?.as_str().map(str::to_owned))
        });
    match selected.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() && !name.eq_ignore_ascii_case("default") => crate::requested_model_id(name),
        _ => crate::agent::default_model(),
    }
}

fn price_note(model: &str) -> &'static str {
    if crate::fable_consent::credits_family(model).is_some() {
        "With a Claude subscription, eval runs on this model count toward your plan's usage, or are billed to usage credits where your plan leaves it out. The dollar amounts are at API prices."
    } else {
        "With a Claude subscription, eval runs count toward your plan's usage, then toward usage credits if you have them on. The dollar amounts are what they would cost at API prices."
    }
}

pub(crate) fn cost_limit() -> f64 {
    match crate::config::growthbook_feature("tengu_smooth_pine").and_then(|value| value.as_f64()) {
        Some(limit) if limit.is_finite() && limit > 0.0 => limit,
        _ => 100.0,
    }
}

fn non_interactive() -> bool {
    let flagged = crate::argv::args()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| matches!(arg.as_str(), "-p" | "--print" | "--init-only") || arg.starts_with("--sdk-url"));
    flagged || !std::io::stdout().is_terminal()
}

fn workspace_trusted() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED")
        || std::env::current_dir().is_ok_and(|cwd| crate::config::project_trusted(&cwd))
        || non_interactive()
}

fn own_credential() -> bool {
    if !crate::mcp_login::first_party_provider() || crate::oauth::load().is_some_and(|stored| !stored.access_token.is_empty()) {
        return false;
    }
    let helper = crate::config::settings_sources().iter().any(|(_, source)| source.get("apiKeyHelper").is_some_and(Value::is_string));
    if helper {
        return false;
    }
    crate::config::env_key_approved()
        || crate::oauth::stored_api_key().is_some()
        || crate::runtime_env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|token| !token.is_empty())
}

fn repo_trusted(repo: &Path) -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED") {
        return true;
    }
    crate::config::persisted_project_trust(repo)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Gate {
    pub(crate) vouched: bool,
    pub(crate) on: bool,
}

pub(crate) fn gated(
    mode: &str,
    cwd: &Path,
    eval_dir: Option<&str>,
    gate: Gate,
    trusted: &dyn Fn(&Path) -> bool,
    handler: &mut dyn FnMut(&Place) -> Result<Outcome, Fault>,
) -> Outcome {
    if !gate.on {
        return refused(
            "not_on",
            if gate.vouched {
                "This eval is in beta, and isn't on for this account. If you have access, sign in to that account, with telemetry on, and not through Bedrock, Vertex, or Foundry."
            } else {
                "Claude Code can't check this account in a folder you haven't trusted. Start claude here once, accept the trust question, then run this again."
            },
        );
    }
    let place = match place::locate(cwd, eval_dir) {
        Ok(place) => place,
        Err(error) => return refused("bad_place", &error),
    };
    if mode == "run" && !trusted(&place.repo_dir) {
        return refused(
            "untrusted",
            &format!(
                "Reviews run Claude Code on this repo's files, and you have not trusted its top folder yet. Start claude in {} once and accept the trust question, then run this again. Nothing was started.",
                place.repo_dir.display()
            ),
        );
    }
    match handler(&place) {
        Ok(outcome) => outcome,
        Err(fault) => {
            crate::skills::debug_log_at("ERROR", &fault.message);
            refused("crashed", &fault.message)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ending {
    pub(crate) stdout: Option<String>,
    pub(crate) stderr: Option<String>,
    pub(crate) code: i32,
}

pub(crate) fn ending(outcome: Outcome, interrupted: i32) -> Ending {
    if interrupted != 0 {
        return match outcome {
            Outcome::Refused { message, .. } => Ending { stdout: None, stderr: Some(message), code: interrupted },
            Outcome::Done(stdout) | Outcome::Partly { stdout, .. } => Ending { stdout: Some(stdout), stderr: None, code: interrupted },
        };
    }
    match outcome {
        Outcome::Done(stdout) => Ending { stdout: Some(stdout), stderr: None, code: 0 },
        Outcome::Partly { stdout, .. } => Ending { stdout: Some(stdout), stderr: None, code: 2 },
        Outcome::Refused { message, .. } => Ending { stdout: None, stderr: Some(message), code: 2 },
    }
}

fn finish(end: Ending) -> i32 {
    if let Some(text) = end.stdout {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
    if let Some(message) = end.stderr {
        crate::console::cli_failure(&message);
    }
    end.code
}

fn read_stdin() -> Result<String, String> {
    let cap = place::MAX_MIB * 1024 * 1024;
    let mut bytes = Vec::new();
    std::io::stdin().lock().take(cap + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > cap {
        return Err("it is too large".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) async fn main(args: &[String], settings: Option<&str>, sources: Option<&str>, bare: bool) -> i32 {
    let action = match cli::parse(args, &cli::Widths::current()) {
        cli::Parsed::Exit { code, stdout, stderr } => {
            print!("{stdout}");
            eprint!("{stderr}");
            let _ = std::io::stdout().flush();
            return code;
        }
        cli::Parsed::Action(action) => action,
    };
    let cwd = crate::plugin_eval::cwd();
    crate::config::load_settings(&cwd, settings, sources, bare);
    let vouched = workspace_trusted() || own_credential();
    if vouched {
        crate::config::ensure_growthbook_payload().await;
    }
    let gate = Gate { vouched, on: eval_on() };
    let eval_dir = action.opts.text("evalDir");
    let eval_dir = eval_dir.as_deref();
    match action.command {
        cli::Command::Run => tokio::task::block_in_place(|| run::handle(&cwd, eval_dir, &action.opts, gate, &repo_trusted)),
        command => {
            let outcome = tokio::task::block_in_place(|| {
                gated(command.mode(), &cwd, eval_dir, gate, &repo_trusted, &mut |place| match command {
                    cli::Command::Init => {
                        let add = action.opts.text("addCases");
                        Ok(set_ops::init(place, add.as_deref(), &mut |source| {
                            if source == "-" {
                                read_stdin()
                            } else {
                                set_ops::read_offered(&cwd, source)
                            }
                        }))
                    }
                    cli::Command::Show => {
                        let opts = show::ShowOptions {
                            compare: action.opts.flag("compare"),
                            history: action.opts.flag("history"),
                            extras: action.opts.flag("extras"),
                            limit: action.opts.text("limit"),
                            run: action.opts.text("run"),
                            json: action.opts.flag("json"),
                        };
                        let env = show::ShowEnv {
                            version: crate::config::VERSION,
                            cost_limit: cost_limit(),
                            in_sandbox: crate::env_registry::env_bool("SANDBOX_RUNTIME"),
                        };
                        Ok(show::show(place, &action.args, &opts, &env))
                    }
                    cli::Command::Label => {
                        let (answer, ids) = action.args.split_first().map_or(("", &[][..]), |(first, rest)| (first.as_str(), rest));
                        Ok(set_ops::label(place, answer, ids))
                    }
                    cli::Command::Export => Ok(set_ops::export(place)),
                    cli::Command::Find => {
                        let args = find::FindArgs {
                            resolve: action.opts.list("resolve"),
                            trace: action.opts.list("trace"),
                            controls_for: action.opts.text("controlsFor"),
                            limit: action.opts.text("limit"),
                            path: action.opts.list("path"),
                        };
                        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64);
                        find::find(place, &args, now_ms)
                    }
                    cli::Command::Run => unreachable!("run has its own handler"),
                })
            });
            finish(ending(outcome, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(std::path::PathBuf);

    impl Repo {
        fn new() -> Repo {
            let dir = std::env::temp_dir().join(format!("cre-mod-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join(".git")).expect("git");
            Repo(crate::platform::canonicalize(dir).expect("canonical"))
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_place(handler_ran: &mut bool, gate: Gate, mode: &str, trusted: bool) -> Outcome {
        let repo = Repo::new();
        gated(mode, &repo.0, None, gate, &|_| trusted, &mut |_| {
            *handler_ran = true;
            Ok(Outcome::Done("ran\n".into()))
        })
    }

    #[test]
    fn the_gate_refuses_before_anything_else_with_the_message_that_fits() {
        let mut ran = false;
        let off = fake_place(&mut ran, Gate { vouched: true, on: false }, "show", true);
        assert!(!ran);
        assert_eq!(
            off,
            Outcome::Refused {
                code: "not_on",
                message: "This eval is in beta, and isn't on for this account. If you have access, sign in to that account, with telemetry on, and not through Bedrock, Vertex, or Foundry.".into()
            }
        );
        let unvouched = fake_place(&mut ran, Gate { vouched: false, on: false }, "show", true);
        assert!(matches!(unvouched, Outcome::Refused { code: "not_on", ref message } if message.starts_with("Claude Code can't check this account")));
        assert_eq!(ending(unvouched, 0).code, 2);
    }

    #[test]
    fn only_run_needs_a_trusted_top_folder() {
        let mut ran = false;
        let on = Gate { vouched: true, on: true };
        assert!(matches!(fake_place(&mut ran, on, "run", false), Outcome::Refused { code: "untrusted", .. }));
        assert!(!ran);
        assert_eq!(fake_place(&mut ran, on, "show", false), Outcome::Done("ran\n".into()));
        assert!(ran);
    }

    #[test]
    fn a_fault_is_a_crash_and_outcomes_map_to_exit_codes() {
        let repo = Repo::new();
        let crashed = gated("find", &repo.0, None, Gate { vouched: true, on: true }, &|_| true, &mut |_| Err(Fault::plain("boom")));
        assert_eq!(crashed, Outcome::Refused { code: "crashed", message: "boom".into() });
        assert_eq!(ending(Outcome::Done("a".into()), 0), Ending { stdout: Some("a".into()), stderr: None, code: 0 });
        assert_eq!(ending(Outcome::Partly { code: "stopped", stdout: "b".into() }, 0).code, 2);
        assert_eq!(ending(Outcome::Partly { code: "stopped", stdout: "b".into() }, 130), Ending { stdout: Some("b".into()), stderr: None, code: 130 });
        assert_eq!(ending(refused("stopped", "c"), 143), Ending { stdout: None, stderr: Some("c".into()), code: 143 });
    }

    #[test]
    fn the_invocation_needs_the_pair_side_by_side() {
        let words = |text: &str| text.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert!(is_invocation(&words("--debug code-review eval run")));
        assert!(!is_invocation(&words("code-review run eval")));
    }
}
