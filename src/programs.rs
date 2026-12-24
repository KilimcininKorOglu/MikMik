//! The subcommands and the screen, whose code is in crates above this library.
//! The `claude` binary hands them to [`crate::run`], because this library
//! cannot depend on a crate that depends on it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;

use serde_json::Value;

use crate::agentview::Args;
use crate::api::Message;
use crate::permissions::Mode;
use crate::tools::Runtime;
use crate::tui::managed_consent::{Answer, Doc};
use crate::tui::misc_panels::SkillStat;
use crate::tui::InteractiveOptions;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// A [`Pending`] that a spawned task can wait for.
pub type PendingSend<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A subcommand that runs until it knows its exit code.
pub type Exit<'a> = Pending<'a, i32>;

/// The flags in front of an eval subcommand.
#[derive(Clone, Copy, Default)]
pub struct Root<'a> {
    pub settings: Option<&'a str>,
    pub sources: Option<&'a str>,
    pub bare: bool,
}

pub struct Programs {
    /// `mikmik gateway`
    pub gateway: for<'a> fn(&'a [String]) -> Exit<'a>,
    /// `mikmik relay`
    pub relay: for<'a> fn(&'a [String]) -> Exit<'a>,
    /// `mikmik self-hosted-runner`
    pub runner: for<'a> fn(&'a [String]) -> Exit<'a>,
    /// `mikmik self-hosted-agent-proxy`
    pub agent_proxy: for<'a> fn(&'a [String]) -> Exit<'a>,
    /// `mikmik code-review eval`
    pub code_review_eval: for<'a> fn(&'a [String], Root<'a>) -> Exit<'a>,
    /// `mikmik plugin eval`
    pub plugin_eval: fn(&[String], Root<'_>) -> i32,
    /// The mock MCP server that `mikmik plugin eval` starts.
    pub eval_mock_server: fn(&[String]) -> i32,
    pub screen: Screen,
}

/// What this library asks of the screen. Call a field through its function in
/// [`crate::tui`], [`crate::onboarding`], [`crate::fleetview`] or
/// [`crate::setup_token`].
pub struct Screen {
    pub run: fn(InteractiveOptions) -> Pending<'static, anyhow::Result<()>>,
    pub signal_cleanup: fn() -> PendingSend<'static, ()>,
    pub teardown: fn(),
    pub exit_failsafe: fn(),
    pub agents_view_requested: fn() -> bool,
    pub logout_failed: fn() -> bool,
    pub config_error: fn(&Path, &str) -> !,
    pub consent_ask: for<'a> fn(&'a Doc, Option<&'a Doc>) -> PendingSend<'a, Answer>,
    pub consent_exit_rejected: fn() -> !,
    pub consent_session_rejected: fn() -> bool,
    pub take_hints: fn(String, &str, bool) -> String,
    pub pr_backing_off: fn() -> bool,
    pub pr_back_off_until: fn(u128),
    pub pr_note_bash: fn(&str, &str),
    pub terminal_answer: fn(&crossterm::event::Event),
    pub expect_background: fn(),
    pub owe_requestless_print: fn(&[Value]),
    pub settle_requestless_print: fn(&Runtime, &mut Vec<Message>, bool),
    pub fold_print_local_commands: fn(&mut Vec<Message>, &mut Message),
    pub print_clear_context_only: fn(&[Message]) -> bool,
    pub skill_stats: fn(&Path, &str) -> Vec<SkillStat>,
    pub ensure_agents_workspace_trust: fn() -> Pending<'static, anyhow::Result<()>>,
    pub set_launch_folders: fn(Vec<String>, PathBuf, bool),
    pub added_folder_refusal: fn(&[String], &Path) -> Option<String>,
    /// `mikmik setup-token`
    pub setup_token: fn() -> Pending<'static, i32>,
    /// `mikmik apply-project-settings`
    pub apply_project_settings: fn(&[String]) -> i32,
    /// `mikmik agents`
    pub agent_view: fn(&Args) -> i32,
    pub agent_view_current: fn(&Args, &str, Mode) -> i32,
    pub agent_view_selected: fn(&Args, &str) -> i32,
    pub agent_view_handoff: fn(),
    pub agent_view_origin: fn() -> Option<String>,
}

/// What this library answers on its own, as in its unit tests.
const ABSENT: Programs = Programs {
    gateway: |_| Box::pin(async { absent("gateway") }),
    relay: |_| Box::pin(async { absent("relay") }),
    runner: |_| Box::pin(async { absent("self-hosted-runner") }),
    agent_proxy: |_| Box::pin(async { absent("self-hosted-agent-proxy") }),
    code_review_eval: |_, _| Box::pin(async { absent("code-review eval") }),
    plugin_eval: |_, _| absent("plugin eval"),
    eval_mock_server: |_| absent("--eval-mock-server"),
    screen: NO_SCREEN,
};

const NO_SCREEN: Screen = Screen {
    run: |_| Box::pin(async { anyhow::bail!("this build does not contain the screen") }),
    signal_cleanup: || Box::pin(async {}),
    teardown: || {},
    exit_failsafe: || {},
    agents_view_requested: || false,
    logout_failed: || false,
    config_error: |_, message| {
        eprintln!("{message}");
        std::process::exit(1)
    },
    consent_ask: |_, _| Box::pin(async { Answer::NoSurface }),
    consent_exit_rejected: || std::process::exit(1),
    consent_session_rejected: || false,
    take_hints: |output, _, _| output,
    pr_backing_off: || false,
    pr_back_off_until: |_| {},
    pr_note_bash: |_, _| {},
    terminal_answer: |_| {},
    expect_background: || {},
    owe_requestless_print: |_| {},
    settle_requestless_print: |_, _, _| {},
    fold_print_local_commands: |_, _| {},
    print_clear_context_only: |_| false,
    skill_stats: |_, _| Vec::new(),
    ensure_agents_workspace_trust: || Box::pin(async { Ok(()) }),
    set_launch_folders: |_, _, _| {},
    added_folder_refusal: |_, _| None,
    setup_token: || Box::pin(async { absent("setup-token") }),
    apply_project_settings: |_| absent("apply-project-settings"),
    agent_view: |_| absent("agents"),
    agent_view_current: |_, _, _| absent("agents"),
    agent_view_selected: |_, _| absent("agents"),
    agent_view_handoff: || {},
    agent_view_origin: || None,
};

static PROGRAMS: OnceLock<Programs> = OnceLock::new();

fn absent(name: &str) -> i32 {
    eprintln!("Error: this build does not contain `{name}`");
    1
}

pub(crate) fn register(programs: Programs) {
    PROGRAMS.get_or_init(|| programs);
}

pub(crate) fn get() -> &'static Programs {
    static NONE: Programs = ABSENT;
    PROGRAMS.get().unwrap_or(&NONE)
}

pub(crate) fn screen() -> &'static Screen {
    &get().screen
}

pub fn is_code_review_eval(args: &[String]) -> bool {
    args.windows(2).any(|pair| pair[0] == "code-review" && pair[1] == "eval")
}
