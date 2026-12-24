//! The `claude` binary: the library plus the screen and the subcommands that
//! live above it.

use mikmik_core::programs::Programs;

fn main() {
    mikmik_core::run(Programs {
        gateway: |args| Box::pin(mikmik_gateway::gateway::run(args)),
        relay: |args| Box::pin(mikmik_relay::relay::run(args)),
        runner: |args| Box::pin(mikmik_runner::runner::runner_command(args)),
        agent_proxy: |args| Box::pin(mikmik_runner::runner::agent_proxy_command(args)),
        code_review_eval: |args, root| Box::pin(mikmik_evals::code_review_eval::main(args, root.settings, root.sources, root.bare)),
        plugin_eval: |args, root| mikmik_evals::plugin_eval::run(args, root.settings, root.sources, root.bare),
        eval_mock_server: mikmik_evals::plugin_eval::mocks::standin::main,
        screen: mikmik_screen::SCREEN,
    });
}
