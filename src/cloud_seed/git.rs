use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

const NO_PROGRAMS: [&str; 4] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="];
const PINS: [&str; 14] = [
    "-c", "submodule.recurse=false",
    "-c", "core.safecrlf=false",
    "-c", "core.commitGraph=false",
    "-c", "core.multiPackIndex=false",
    "-c", "pack.useBitmaps=false",
    "-c", "pack.readReverseIndex=false",
    "-c", "core.useReplaceRefs=false",
];
const CONFIG_PARAMETERS: &str = "'alias.remote-none=version' 'alias.remote-none.command=version' 'alias.remote-/.command=version' 'fetch.bundleURI=' 'help.autocorrect=0'";
const REPOSITORY_VARIABLES: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_SHALLOW_FILE",
    "GIT_NAMESPACE", "GIT_IMPLICIT_WORK_TREE", "GIT_REFERENCE_BACKEND", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG",
];
pub(crate) const GIT_NOT_FOUND: &str = "git was not found on the PATH this process was started with";
const STDERR_WITHHELD: &str = "git's own message is not shown, because it can quote private files";

#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub work_tree: PathBuf,
    pub checkout_linked: bool,
    pub admin_dir: Option<PathBuf>,
    pub borrowed_objects: Option<PathBuf>,
    pub config_pins: Vec<(String, String)>,
    pub pinned_index_file: Option<PathBuf>,
    pub worktree_config: Option<&'static str>,
}

impl Layout {
    fn variables(&self) -> Vec<(String, String)> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        match &self.admin_dir {
            Some(admin) => vec![
                ("GIT_DIR".into(), text(admin)),
                ("GIT_WORK_TREE".into(), text(&self.work_tree)),
                ("GIT_INDEX_FILE".into(), text(&admin.join("index"))),
            ],
            None => {
                let mut out = vec![
                    ("GIT_DIR".into(), text(&self.git_dir)),
                    ("GIT_COMMON_DIR".into(), text(&self.common_dir)),
                    ("GIT_WORK_TREE".into(), text(&self.work_tree)),
                ];
                if let Some(index) = &self.pinned_index_file {
                    out.push(("GIT_INDEX_FILE".into(), text(index)));
                }
                out
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GitOut {
    pub code: i32,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub withheld_stderr: String,
}

impl GitOut {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    fn not_run(code: i32, stderr: &str) -> GitOut {
        GitOut { code, exit_code: None, stdout: Vec::new(), stderr: stderr.to_string(), withheld_stderr: String::new() }
    }
}

fn git_on_path(path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    path.split(':').filter(|dir| !dir.is_empty()).map(|dir| Path::new(dir).join("git")).find(|candidate| {
        std::fs::metadata(candidate).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    })
}

fn get<'a>(env: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    env.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
}

fn environment(base: &HashMap<String, String>, layout: Option<&Layout>, first_arg: Option<&str>, extra: &[(&str, String)]) -> HashMap<String, String> {
    let mut own: Vec<(String, String)> = Vec::new();
    for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(value) = get(base, name) {
            own.push((name.into(), value.into()));
        }
    }
    let or = |name: &str, fallback: &str| get(base, name).filter(|value| !value.is_empty()).unwrap_or(fallback).to_string();
    own.extend([
        ("GIT_TRACE2".into(), or("GIT_TRACE2", "0")),
        ("GIT_TRACE2_EVENT".into(), or("GIT_TRACE2_EVENT", "0")),
        ("GIT_TRACE2_PERF".into(), or("GIT_TRACE2_PERF", "0")),
        ("GIT_TRACE2_ENV_VARS".into(), or("GIT_TRACE2_ENV_VARS", "-")),
        ("GIT_TRACE2_CONFIG_PARAMS".into(), or("GIT_TRACE2_CONFIG_PARAMS", "-")),
        ("GIT_TRACE2_MAX_FILES".into(), or("GIT_TRACE2_MAX_FILES", "0")),
    ]);
    for (name, value) in [
        ("GIT_TEST_COMMIT_GRAPH", "0"),
        ("GIT_TEST_MULTI_PACK_INDEX", "0"),
        ("GIT_ALLOW_PROTOCOL", "/"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("LC_ALL", "C"),
        ("LANGUAGE", "C"),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_GRAFT_FILE", "/dev/null/no-grafts"),
    ] {
        own.push((name.into(), value.into()));
    }
    if first_arg == Some("for-each-ref") {
        own.push(("GIT_REF_PARANOIA".into(), "1".into()));
    }
    if let Some(layout) = layout {
        own.extend(layout.variables());
        if let Some(objects) = &layout.borrowed_objects {
            let text = objects.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
            own.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES".into(), format!("\"{text}\"")));
        }
        own.extend(layout.config_pins.iter().cloned());
    }
    own.extend(extra.iter().map(|(name, value)| (name.to_string(), value.clone())));

    let mut asked: Vec<(String, String)> = vec![
        ("GIT_ALLOW_PROTOCOL".into(), "/".into()),
        ("GIT_CONFIG_PARAMETERS".into(), CONFIG_PARAMETERS.into()),
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_LFS_SKIP_SMUDGE".into(), "1".into()),
        ("LC_ALL".into(), "C".into()),
        ("LANGUAGE".into(), "C".into()),
        ("GIT_SSH_COMMAND".into(), "false".into()),
    ];
    for (name, value) in own {
        asked.retain(|(key, _)| key != &name);
        asked.push((name, value));
    }
    let named: Vec<String> = asked.iter().map(|(key, _)| key.to_ascii_uppercase()).collect();
    let config_pair = regex::Regex::new(r"(?i)^GIT_CONFIG_(KEY|VALUE)_\d+$").expect("static regex");
    let mut env: HashMap<String, String> = base
        .iter()
        .filter(|(key, _)| {
            let upper = key.to_ascii_uppercase();
            !REPOSITORY_VARIABLES.contains(&upper.as_str()) && !config_pair.is_match(key) && !named.iter().any(|name| *name == upper)
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    env.extend(asked);
    if let Some(path) = env.get("PATH").cloned() {
        let kept: Vec<&str> = path.split(':').filter(|dir| dir.starts_with('/')).collect();
        env.insert("PATH".into(), if kept.is_empty() { "/dev/null".into() } else { kept.join(":") });
    }
    env.retain(|key, _| !matches!(key.to_ascii_uppercase().as_str(), "GIT_CONFIG" | "GIT_ATTR_SOURCE" | "GIT_REFERENCE_BACKEND"));
    if layout.is_some() {
        env.insert("GIT_REFERENCE_BACKEND".into(), "files".into());
    }
    env
}

pub(crate) fn hardened(cwd: &Path, layout: Option<&Layout>, args: &[&str], env: &[(&str, String)], input: Option<&[u8]>) -> GitOut {
    run(cwd, layout, args, env, input, None)
}

pub(crate) fn hardened_within(
    cwd: &Path,
    layout: Option<&Layout>,
    args: &[&str],
    env: &[(&str, String)],
    input: Option<&[u8]>,
    limit: std::time::Duration,
) -> GitOut {
    run(cwd, layout, args, env, input, Some(limit))
}

fn run(cwd: &Path, layout: Option<&Layout>, args: &[&str], env: &[(&str, String)], input: Option<&[u8]>, limit: Option<std::time::Duration>) -> GitOut {
    let base: HashMap<String, String> = crate::runtime_env::vars().collect();
    let Some(git) = git_on_path(base.get("PATH").map(String::as_str).unwrap_or("")) else {
        return GitOut::not_run(127, GIT_NOT_FOUND);
    };
    let environment = environment(&base, layout, args.first().copied(), env);
    let dir = layout.map_or(cwd, |layout| layout.work_tree.as_path());
    let mut command = crate::platform::command(git);
    command
        .args(NO_PROGRAMS)
        .args(PINS)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(&environment)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = crate::sandbox::helper_env::launch(&mut command).spawn() else { return GitOut::not_run(127, GIT_NOT_FOUND) };
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let bytes = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>));
    let status = match limit {
        None => match child.wait() {
            Ok(status) => Some(status),
            Err(_) => return GitOut::not_run(126, ""),
        },
        Some(limit) => {
            let deadline = std::time::Instant::now() + limit;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) if std::time::Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    Err(_) => return GitOut::not_run(126, ""),
                }
            }
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let raw = String::from_utf8_lossy(&stderr.join().unwrap_or_default()).into_owned();
    GitOut {
        code: status.and_then(|status| status.code()).unwrap_or(1),
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr: if raw.is_empty() { String::new() } else { STDERR_WITHHELD.to_string() },
        withheld_stderr: raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_variables_never_come_from_the_process() {
        let base: HashMap<String, String> = [
            ("GIT_DIR", "/elsewhere"),
            ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
            ("GIT_CONFIG_COUNT", "1"),
            ("PATH", "/usr/bin:relative:/bin"),
            ("HOME", "/home/u"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let env = environment(&base, None, Some("status"), &[]);
        assert!(!env.contains_key("GIT_DIR") && !env.contains_key("GIT_CONFIG_KEY_0") && !env.contains_key("GIT_CONFIG_COUNT"));
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(env.get("GIT_CONFIG_PARAMETERS").map(String::as_str), Some(CONFIG_PARAMETERS));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/u"));
        assert!(!env.contains_key("GIT_REFERENCE_BACKEND"));
    }
}
