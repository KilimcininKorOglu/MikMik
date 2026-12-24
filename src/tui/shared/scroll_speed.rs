//! Whether `/scroll-speed` applies to this terminal.

pub fn command_enabled() -> bool {
    super::fullscreen_renderer() && !super::jediterm::is_jediterm()
}
