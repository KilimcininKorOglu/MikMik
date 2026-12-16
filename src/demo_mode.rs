use crate::env_registry::{env_bool, env_str};

pub const DEMO_CWD: &str = "/code/claude";

pub fn is_demo() -> bool {
    env_bool("IS_DEMO")
}

pub fn claubbit() -> bool {
    env_bool("CLAUBBIT")
}

pub fn rke() -> bool {
    is_demo() || claubbit()
}

pub fn demo_version() -> Option<String> {
    env_str("DEMO_VERSION")
}

pub fn banner_version(real: &str) -> String {
    demo_version().unwrap_or_else(|| real.to_string())
}

pub fn banner_cwd(real: String) -> String {
    if demo_version().is_some() { DEMO_CWD.to_string() } else { real }
}
