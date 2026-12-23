//! The subcommands whose code is in a crate above this library. The `claude`
//! binary hands them to [`crate::run`], because this library cannot depend on
//! a crate that depends on it.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

/// A subcommand that runs until it knows its exit code.
pub type Exit<'a> = Pin<Box<dyn Future<Output = i32> + 'a>>;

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
}

/// What this library answers on its own, as in its unit tests.
const ABSENT: Programs = Programs {
    gateway: |_| Box::pin(async { absent("gateway") }),
    runner: |_| Box::pin(async { absent("self-hosted-runner") }),
    agent_proxy: |_| Box::pin(async { absent("self-hosted-agent-proxy") }),
    code_review_eval: |_, _| Box::pin(async { absent("code-review eval") }),
    plugin_eval: |_, _| absent("plugin eval"),
    eval_mock_server: |_| absent("--eval-mock-server"),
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

pub fn is_code_review_eval(args: &[String]) -> bool {
    args.windows(2).any(|pair| pair[0] == "code-review" && pair[1] == "eval")
}
