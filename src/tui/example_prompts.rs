use std::path::Path;

use serde_json::{json, Value};

const STALE_MS: i64 = 604_800_000;
const KEEP: usize = 5;
const LOG_ARGS: [&str; 7] = ["log", "-n", "1000", "--pretty=format:", "--name-only", "-z", "--diff-filter=M"];

static EXCLUDED: std::sync::LazyLock<Vec<regex::Regex>> = std::sync::LazyLock::new(|| {
    [
        r"(?:^|/)(?:package-lock\.json|yarn\.lock|bun\.lock|bun\.lockb|pnpm-lock\.yaml|Pipfile\.lock|poetry\.lock|Cargo\.lock|Gemfile\.lock|go\.sum|composer\.lock|uv\.lock)$",
        r"\.generated\.",
        r"(?:^|/)(?:dist|build|out|target|node_modules|\.next|__pycache__)/",
        r"\.(?:min\.js|min\.css|map|pyc|pyo)$",
        r"(?i)\.(?:json|ya?ml|toml|xml|ini|cfg|conf|env|lock|txt|md|mdx|rst|csv|log|svg)$",
        r"(?:^|/)\.?(?:eslintrc|prettierrc|babelrc|editorconfig|gitignore|gitattributes|dockerignore|npmrc)",
        r"(?:^|/)(?:tsconfig|jsconfig|biome|vitest\.config|jest\.config|webpack\.config|vite\.config|rollup\.config)\.[a-z]+$",
        r"(?:^|/)\.(?:github|vscode|idea|claude)/",
        r"(?i)(?:^|/)(?:CHANGELOG|LICENSE|CONTRIBUTING|CODEOWNERS|README)(?:\.[a-z]+)?$",
    ]
    .iter()
    .map(|pattern| regex::Regex::new(pattern).expect("example file pattern"))
    .collect()
});

fn project(cwd: &Path) -> Value {
    let root = crate::config::read_global_root();
    root.get("projects").and_then(|projects| projects.get(crate::config::project_config_key(cwd))).cloned().unwrap_or(Value::Null)
}

fn listed(project: &Value) -> Vec<String> {
    project
        .get("exampleFiles")
        .and_then(Value::as_array)
        .map(|files| files.iter().filter_map(|file| file.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

pub(super) fn example_file(session_id: &str, cwd: &Path) -> Option<String> {
    static ASKED: std::sync::Mutex<Option<(String, Option<String>)>> = std::sync::Mutex::new(None);
    let mut asked = ASKED.lock().unwrap_or_else(|error| error.into_inner());
    match &*asked {
        Some((session, file)) if session == session_id => file.clone(),
        _ => {
            let file = pick(&listed(&project(cwd)), super::java_hash(session_id));
            *asked = Some((session_id.to_string(), file.clone()));
            file
        }
    }
}

fn pick(files: &[String], session_hash: i32) -> Option<String> {
    (!files.is_empty()).then(|| files[(session_hash as i64).unsigned_abs() as usize % files.len()].clone())
}

fn spread(paths: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut per_directory: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut pass = 1;
    while names.len() < KEEP && pass <= KEEP {
        for path in paths {
            if names.len() >= KEEP {
                break;
            }
            if EXCLUDED.iter().any(|pattern| pattern.is_match(path)) {
                continue;
            }
            let cut = path.rfind(['/', '\\']);
            let name = cut.map_or(path.as_str(), |at| &path[at + 1..]);
            if name.is_empty() || names.iter().any(|seen| seen == name) {
                continue;
            }
            let directory = cut.map_or(".", |at| &path[..at]);
            let count = per_directory.entry(directory).or_insert(0);
            if *count >= pass {
                continue;
            }
            *count += 1;
            names.push(name.to_string());
        }
        pass += 1;
    }
    if names.len() >= KEEP { names } else { Vec::new() }
}

fn collect(cwd: &Path) -> Vec<String> {
    if cfg!(windows) {
        return Vec::new();
    }
    let run = |extra: Option<String>| -> Option<String> {
        let mut command = crate::platform::command("git");
        command.args(LOG_ARGS).args(extra).current_dir(cwd).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let output = crate::sandbox::helper_env::launch(&mut command).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let email = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .args(["config", "user.email"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::null()))
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|email| !email.is_empty());
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut count = |counts: &mut Vec<(String, usize)>, stdout: &str| {
        for path in stdout.split(['\0', '\n']).map(str::trim).filter(|path| !path.is_empty()) {
            match index.get(path) {
                Some(&at) => counts[at].1 += 1,
                None => {
                    index.insert(path.to_string(), counts.len());
                    counts.push((path.to_string(), 1));
                }
            }
        }
    };
    if let Some(email) = email {
        let Some(stdout) = run(Some(format!("--author={email}"))) else { return Vec::new() };
        count(&mut counts, &stdout);
    }
    if counts.len() < 10 {
        let Some(stdout) = run(None) else { return Vec::new() };
        count(&mut counts, &stdout);
    }
    // A stable sort keeps first-seen order among equal counts, as `sort` does.
    counts.sort_by(|a, b| b.1.cmp(&a.1));
    spread(&counts.into_iter().map(|(path, _)| path).collect::<Vec<_>>())
}

pub(super) fn refresh(cwd: &Path) {
    let current = project(cwd);
    let generated = current.get("exampleFilesGeneratedAt").and_then(Value::as_i64).unwrap_or(0);
    let had = !listed(&current).is_empty();
    if chrono::Utc::now().timestamp_millis() - generated <= STALE_MS && had {
        return;
    }
    let cwd = cwd.to_path_buf();
    std::thread::spawn(move || {
        let files = collect(&cwd);
        if files.is_empty() && !had {
            return;
        }
        let key = crate::config::project_config_key(&cwd);
        let _ = crate::config::transact_global(|root| {
            let Some(object) = root.as_object_mut() else { return Ok(()) };
            let entry = crate::config::project_entry(object, &key);
            entry.insert("exampleFiles".into(), json!(files));
            entry.insert("exampleFilesGeneratedAt".into(), json!(chrono::Utc::now().timestamp_millis()));
            Ok(())
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn the_list_skips_noise_and_spreads_over_directories() {
        let ranked = paths(&[
            "Cargo.lock",
            "src/main.rs",
            "src/lib.rs",
            "src/app.rs",
            "README.md",
            "target/debug/x.rs",
            "web/index.ts",
            ".github/workflows/ci.yml",
            "src/more.rs",
            "tests/main.rs",
            "docs/guide.rs",
        ]);
        assert_eq!(spread(&ranked), paths(&["main.rs", "index.ts", "guide.rs", "lib.rs", "app.rs"]));
        assert_eq!(spread(&paths(&["a.rs", "b.rs", "package-lock.json"])), Vec::<String>::new());
    }

    #[test]
    fn the_session_hash_picks_the_file() {
        let files = paths(&["a.rs", "b.rs", "c.rs"]);
        assert_eq!(pick(&files, -7).as_deref(), Some("b.rs"));
        assert_eq!(pick(&files, i32::MIN).as_deref(), Some("c.rs"));
        assert_eq!(pick(&[], 4), None);
    }

    #[test]
    fn the_example_names_the_file() {
        assert_eq!(super::super::placeholder_for(2 << 8, Some("lib.rs")), "Try \"how does lib.rs work?\"");
        assert_eq!(super::super::placeholder_for(-(5 << 8), None), "Try \"edit <filepath> to\u{2026}\"");
    }
}
