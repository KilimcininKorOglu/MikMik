#[cfg(unix)]
pub mod agent_proxy;
#[cfg(unix)]
mod api;
#[cfg(unix)]
mod code_sign;
#[cfg(unix)]
mod configure_git;
#[cfg(unix)]
mod decode_token;
#[cfg(unix)]
mod egress;
#[cfg(unix)]
mod git_proxy;
#[cfg(unix)]
mod governed;
#[cfg(unix)]
mod health;
#[cfg(unix)]
mod host_config;
#[cfg(unix)]
mod host_snapshot;
#[cfg(unix)]
mod orchestrator;
#[cfg(unix)]
pub mod options;
#[cfg(unix)]
mod session;
#[cfg(unix)]
mod setup;
#[cfg(unix)]
mod start;
#[cfg(unix)]
mod work;

#[cfg(not(unix))]
const UNSUPPORTED: &str = "is not supported on Windows in this build";

#[cfg(unix)]
pub async fn agent_proxy_command(args: &[String]) -> i32 {
    agent_proxy::run(args).await
}

#[cfg(not(unix))]
pub async fn agent_proxy_command(_args: &[String]) -> i32 {
    eprintln!("Error: mikmik self-hosted-agent-proxy {UNSUPPORTED}");
    1
}

#[cfg(unix)]
pub async fn runner_command(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("orchestrator") => orchestrator::run(&args[1..]).await,
        Some("setup") => setup::run("setup", &args[1..]).await,
        Some("doctor") => setup::run("doctor", &args[1..]).await,
        Some("code-sign") => code_sign::run(&args[1..]).await,
        Some("work-look") => setup::work_look(&args[1..]),
        Some("decode-token") => decode_token::run(&args[1..]).await,
        _ => start::run(args).await,
    }
}

#[cfg(not(unix))]
pub async fn runner_command(_args: &[String]) -> i32 {
    eprintln!("Error: mikmik self-hosted-runner {UNSUPPORTED}");
    1
}
