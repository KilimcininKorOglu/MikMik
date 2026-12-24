//! How a settings dialog and a listing print a path.

pub fn tildify(path: &str) -> String {
    let Some(home) = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()) else { return path.to_string() };
    if path == home {
        "~".into()
    } else if let Some(rest) = path.strip_prefix(&format!("{home}/")) {
        format!("~/{rest}")
    } else {
        path.to_string()
    }
}
