use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::plugin_list::marks::Marks;

const SIGNING: &str = r"^(tag\.(gpgsign|forcesignannotated)|user\.signingkey|gpg\.(format|program)|gpg\.(openpgp|x509|ssh)\.program|gpg\.ssh\.defaultkeycommand)$";
const SIGNING_DEFAULTS: [(&str, &str); 7] = [
    ("tag.gpgSign", "false"),
    ("tag.forceSignAnnotated", "false"),
    ("gpg.format", "openpgp"),
    ("gpg.program", "gpg"),
    ("gpg.x509.program", "gpgsm"),
    ("gpg.ssh.program", "ssh-keygen"),
    ("gpg.ssh.defaultKeyCommand", ""),
];

struct Entry {
    path: PathBuf,
    index: usize,
    version: Option<String>,
}

struct Plan {
    name: String,
    version: String,
    version_from: &'static str,
    tag: String,
    git_root: PathBuf,
    entry: Option<Entry>,
}

fn header(plan: &Plan, lines: &mut Vec<String>) {
    lines.push(format!("Plugin:  {}", plan.name));
    lines.push(format!("Version: {} (from {})", plan.version, plan.version_from));
    if let Some(entry) = &plan.entry {
        let version = entry.version.as_ref().map(|version| format!(" (version: {version})")).unwrap_or_default();
        lines.push(format!("Marketplace entry: plugins[{}] in {}{version}", entry.index, entry.path.display()));
    }
    lines.push(format!("Tag:     {}", plan.tag));
    lines.push(String::new());
}

fn root_in_command(plan: &Plan) -> String {
    crate::chrome::shell_quote(&[plan.git_root.display().to_string()])
}

pub(crate) fn panel_text(path: &Path, push: bool, dry_run: bool, force: bool) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut lines = Vec::new();
    let plan = match plan(path, &cwd, force, &mut lines) {
        Ok(plan) => plan,
        Err(error) => {
            lines.push(Marks::now().cross(&error));
            return lines.join("\n");
        }
    };
    header(&plan, &mut lines);
    let root = root_in_command(&plan);
    let push_line = format!("git -C {root} push {}origin refs/tags/{}", if force { "--force " } else { "" }, plan.tag);
    let message = tag_message(&plan, None);
    if dry_run {
        lines.push(Marks::now().tick(&format!("Dry run \u{2014} would create tag {} at HEAD in {}", plan.tag, plan.git_root.display())));
        lines.push(format!("  git -C {root} tag {}-a {} -m \"{message}\"", if force { "-f " } else { "" }, plan.tag));
        lines.push(format!("  {push_line}"));
        return lines.join("\n");
    }
    match create(&plan, &message, push, force, "origin", false) {
        Ok(pushed) => {
            let marks = Marks::now();
            lines.push(marks.tick(&format!("Created tag {}", plan.tag)));
            lines.push(if pushed { marks.tick("Pushed to origin") } else { format!("  Push with: {push_line}") });
            lines.push(String::new());
            lines.push("For -m/--message and --remote, use: claude plugin tag --help".into());
        }
        Err(error) => lines.push(Marks::now().cross(&error)),
    }
    lines.join("\n")
}

fn tag_message(plan: &Plan, message: Option<&str>) -> String {
    match message {
        Some(message) => message.replace("%s", &plan.version),
        None => format!("{} {}", plan.name, plan.version),
    }
}

pub(crate) fn run_cli(args: &[String]) -> i32 {
    let mut path: Option<&str> = None;
    let (mut push, mut dry_run, mut force) = (false, false, false);
    let mut message: Option<String> = None;
    let mut remote: Option<String> = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        match name {
            "--push" => push = true,
            "--dry-run" => dry_run = true,
            "-f" | "--force" => force = true,
            "-m" | "--message" | "--remote" => {
                let Some(value) = inline.or_else(|| rest.next().cloned()) else {
                    let spelled = if name == "--remote" { "--remote <name>" } else { "-m, --message <msg>" };
                    eprintln!("error: option '{spelled}' argument missing");
                    return 1;
                };
                if name == "--remote" {
                    remote = Some(value);
                } else {
                    message = Some(value);
                }
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {
                eprintln!("error: unknown option '{arg}'");
                return 1;
            }
            _ if path.is_none() => path = Some(arg.as_str()),
            _ => {
                eprintln!("error: too many arguments for 'tag'. Expected 1 argument but got {}.", args.iter().filter(|arg| !arg.starts_with('-')).count());
                return 1;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let (lines, code) = cli_lines(&cwd.join(path.unwrap_or(".")), &cwd, push, dry_run, force, message.as_deref(), remote.as_deref().unwrap_or("origin"));
    println!("{}", lines.join("\n"));
    code
}

fn cli_lines(path: &Path, cwd: &Path, push: bool, dry_run: bool, force: bool, message: Option<&str>, remote: &str) -> (Vec<String>, i32) {
    let marks = Marks::now();
    let mut lines = Vec::new();
    let plan = match plan(path, cwd, force, &mut lines) {
        Ok(plan) => plan,
        Err(error) => {
            lines.push(marks.cross(&error));
            return (lines, 1);
        }
    };
    header(&plan, &mut lines);
    let root = root_in_command(&plan);
    let message = tag_message(&plan, message);
    let push_line = format!("git -C {root} push {}{remote} refs/tags/{}", if force { "--force " } else { "" }, plan.tag);
    if dry_run {
        lines.push(marks.tick(&format!("Dry run \u{2014} would create tag {} at HEAD in {}", plan.tag, plan.git_root.display())));
        let quoted = serde_json::to_string(&message).unwrap_or_default();
        lines.push(format!("  git -C {root} tag {}-a {} -m {quoted}", if force { "-f " } else { "" }, plan.tag));
        lines.push(format!("  {push_line}"));
        return (lines, 0);
    }
    match create(&plan, &message, push, force, remote, true) {
        Ok(pushed) => {
            lines.push(marks.tick(&format!("Created tag {}", plan.tag)));
            lines.push(if pushed { marks.tick(&format!("Pushed to {remote}")) } else { format!("  Push with: {push_line}") });
            (lines, 0)
        }
        Err(error) => {
            lines.push(marks.cross(&error));
            (lines, 1)
        }
    }
}

fn plan(path: &Path, cwd: &Path, force: bool, lines: &mut Vec<String>) -> Result<Plan, String> {
    let (root, manifest_path, manifest) = manifest(path)?;
    let name = manifest.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).map(str::to_string);
    let entry = name.as_deref().and_then(|name| marketplace_entry(&root, name));
    let checks = crate::plugin_validate::tag_checks(&manifest_path);
    for check in &checks {
        for (_, message) in &check.warnings {
            lines.push(Marks::now().warning(&format!("{}: {message}", relative(cwd, &check.file))));
        }
    }
    if let Some(failed) = checks.iter().find(|check| !check.errors.is_empty()) {
        let errors: Vec<String> = failed.errors.iter().map(|(path, message)| format!("  {path}: {message}")).collect();
        return Err(format!("Plugin validation failed for {}:\n{}", failed.file.display(), errors.join("\n")));
    }
    let Some(name) = name else { return Err(format!("plugin.json at {} has no \"name\" field", manifest_path.display())) };
    let own = manifest.get("version").and_then(Value::as_str).filter(|version| !version.is_empty()).map(str::to_string);
    let listed = entry.as_ref().and_then(|entry| entry.version.clone()).filter(|version| !version.is_empty());
    let (version, version_from) = match (&own, &listed) {
        (Some(version), _) => (version.clone(), "plugin.json"),
        (None, Some(version)) => (version.clone(), "marketplace entry"),
        (None, None) => {
            let place = entry
                .as_ref()
                .map(|entry| format!(" or in the marketplace entry at {} plugins[{}].", relative(cwd, &entry.path), entry.index))
                .unwrap_or_else(|| ".".into());
            return Err(format!(
                "No version to tag. Set \"version\" in {}{place} Tags are only used for dependency version constraints and for finding an older version that fits this Claude Code, which require an explicit semver \u{2014} the git-SHA fallback does not need a tag.",
                relative(cwd, &manifest_path)
            ));
        }
    };
    if let (Some(own), Some(listed), Some(entry)) = (&own, &listed, &entry) {
        if own != listed {
            return Err(format!(
                "Version mismatch: plugin.json says \"{own}\" but {} plugins[{}].version says \"{listed}\". plugin.json wins at install time, so update the marketplace entry to \"{own}\" (or remove it) before tagging.",
                relative(cwd, &entry.path),
                entry.index
            ));
        }
    }
    if crate::updater::Version::parse(&version).is_none() {
        return Err(format!(
            "Version \"{version}\" is not valid semver. Dependency resolution (resolveVersionRange) ignores tags whose suffix doesn't parse as semver, so this tag would never be selected."
        ));
    }
    let tag = format!("{name}--v{version}");
    if !valid_ref(&tag) {
        return Err(format!(
            "Computed tag name \"{tag}\" is not a valid git ref. Check the plugin name for characters git rejects (spaces, ~, ^, :, ?, *, [, \\, or sequences like .., @{{, //)."
        ));
    }
    let Some(git_root) = git_root(&root) else {
        return Err(format!(
            "{} is not inside a git repository. Dependency tags are resolved via git ls-remote, so the plugin must live in a git repo.",
            root.display()
        ));
    };
    if !force {
        let mut paths = vec![root.clone()];
        paths.extend(entry.as_ref().map(|entry| entry.path.clone()));
        let dirty = uncommitted(&git_root, &paths);
        if !dirty.is_empty() {
            let more = if dirty.len() > 5 { format!("\n  \u{2026}and {} more", dirty.len() - 5) } else { String::new() };
            return Err(format!(
                "Uncommitted changes affecting this release \u{2014} commit them first so the tag points at the version you intend to release (or use --force):\n  {}{more}",
                dirty.iter().take(5).cloned().collect::<Vec<_>>().join("\n  ")
            ));
        }
        if tag_exists(&git_root, &tag) {
            return Err(format!("Tag \"{tag}\" already exists locally. Bump the version in {version_from}, or re-run with --force to move the tag."));
        }
    }
    Ok(Plan { name, version, version_from, tag, git_root, entry })
}

fn manifest(path: &Path) -> Result<(PathBuf, PathBuf, Value), String> {
    let path = normalize(path);
    let meta = std::fs::metadata(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("Path not found: {}", path.display()),
        _ => format!("Cannot stat {}: {error}", path.display()),
    })?;
    let candidates = if meta.is_file() {
        let root = path.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
        vec![(root, path.clone())]
    } else {
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.clone());
        vec![(path.clone(), path.join(".claude-plugin").join("plugin.json")), (parent, path.join("plugin.json"))]
    };
    for (root, file) in candidates {
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("Cannot read {}: {error}", file.display())),
        };
        let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|error| format!("Invalid JSON in {}: {error}", file.display()))?;
        let manifest = if value.is_object() { value } else { Value::Object(Default::default()) };
        return Ok((root, file, manifest));
    }
    Err(format!("No plugin manifest found. Expected {}.", path.join(".claude-plugin").join("plugin.json").display()))
}

fn marketplace_entry(root: &Path, name: &str) -> Option<Entry> {
    let top = git_root(root);
    let mut folder = root.to_path_buf();
    loop {
        let path = folder.join(".claude-plugin").join("marketplace.json");
        let catalog = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
        if let Some(plugins) = catalog.as_ref().and_then(|catalog| catalog.get("plugins")).and_then(Value::as_array) {
            for (index, plugin) in plugins.iter().enumerate() {
                let listed = match plugin.get("source").and_then(Value::as_str) {
                    Some(source) => normalize(&folder.join(source)) == normalize(root),
                    None => plugin.get("name").and_then(Value::as_str) == Some(name),
                };
                if listed {
                    let version = plugin.get("version").and_then(Value::as_str).map(str::to_string);
                    return Some(Entry { path, index, version });
                }
            }
        }
        if top.as_deref() == Some(folder.as_path()) {
            return None;
        }
        folder = folder.parent()?.to_path_buf();
    }
}

fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.contains("..")
        && !name.split('/').any(|part| part.is_empty() || part == ".")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._+@-".contains(&b))
}

fn git_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|folder| folder.join(".git").exists()).map(Path::to_path_buf)
}

fn git(root: &Path) -> Command {
    let mut command = crate::platform::command("git");
    command.arg("-C").arg(root).stdin(std::process::Stdio::null());
    command
}

fn uncommitted(root: &Path, paths: &[PathBuf]) -> Vec<String> {
    let relative: Vec<String> = paths
        .iter()
        .map(|path| path.strip_prefix(root).ok().map(|rest| rest.display().to_string()).filter(|rest| !rest.is_empty()).unwrap_or_else(|| ".".into()))
        .collect();
    let output = crate::sandbox::helper_env::launch(git(root).args(["--no-optional-locks", "status", "--porcelain", "--ignore-submodules=dirty", "--"]).args(&relative)).output();
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.get(3..).unwrap_or("").trim().to_string())
            .filter(|line| !line.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn tag_exists(root: &Path, tag: &str) -> bool {
    crate::sandbox::helper_env::launch(git(root).args(["tag", "-l", "--", tag])).output().is_ok_and(|output| output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == tag)
}

fn signing_config(root: &Path) -> Vec<(String, String)> {
    let Ok(output) = crate::sandbox::helper_env::launch(git(root).args(["config", "--includes", "--null", "--get-regexp", SIGNING])).output() else { return Vec::new() };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|entry| entry.split_once('\n').map(|(key, value)| (key.to_string(), value.to_string())))
        .collect()
}

fn create(plan: &Plan, message: &str, push: bool, force: bool, remote: &str, terminal_prompt: bool) -> Result<bool, String> {
    let mut command = git(&plan.git_root);
    let pins = SIGNING_DEFAULTS.iter().map(|(key, value)| (key.to_string(), value.to_string())).chain(signing_config(&plan.git_root));
    for (key, value) in pins {
        command.arg("-c").arg(format!("{key}={value}"));
    }
    command.arg("tag");
    if force {
        command.arg("-f");
    }
    command.args(["-a", "-m", message, "--", plan.tag.as_str(), "HEAD"]);
    crate::sandbox::helper_env::launch(&mut command);
    let output = command.output().map_err(|error| format!("git tag failed: {error}"))?;
    if !output.status.success() {
        return Err(format!("git tag failed (exit {}): {}", output.status.code().unwrap_or(-1), output_text(&output)));
    }
    if !push {
        return Ok(false);
    }
    if !valid_remote(remote) {
        return Err(format!("Tag created locally but not pushed: \"{remote}\" is not a valid remote name."));
    }
    let mut command = git(&plan.git_root);
    command.arg("push");
    if force {
        command.arg("--force");
    }
    if terminal_prompt {
        command.stdin(std::process::Stdio::inherit());
    } else {
        command.env("GIT_TERMINAL_PROMPT", "0");
    }
    command.arg(remote).arg(format!("refs/tags/{}", plan.tag));
    crate::sandbox::helper_env::launch_running_hooks(&mut command);
    let output = command.output().map_err(|error| format!("Tag created locally but push failed: {error}"))?;
    if !output.status.success() {
        return Err(format!("Tag created locally but push failed (exit {}): {}", output.status.code().unwrap_or(-1), output_text(&output)));
    }
    Ok(true)
}

fn valid_remote(remote: &str) -> bool {
    let mut bytes = remote.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphanumeric()) && bytes.all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

fn output_text(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() { String::from_utf8_lossy(&output.stdout).trim().to_string() } else { stderr }
}

fn relative(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd).map(|rest| rest.display().to_string()).unwrap_or_else(|_| path.display().to_string())
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_refs_follow_git_rules() {
        assert!(valid_ref("lint--v1.2.0"));
        assert!(!valid_ref("my plugin--v1.0.0"));
        assert!(!valid_ref("a..b--v1.0.0"));
        assert!(!valid_ref("-x--v1.0.0"));
    }

    #[test]
    fn remote_names_must_start_alphanumeric() {
        assert!(valid_remote("origin"));
        assert!(valid_remote("up/stream.v2"));
        assert!(!valid_remote("--upload-pack=x"));
        assert!(!valid_remote(""));
    }

    #[test]
    fn cli_dry_run_quotes_the_message_and_names_the_remote() {
        let dir = std::env::temp_dir().join(format!("plugin-tag-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        std::fs::write(dir.join(".claude-plugin/plugin.json"), r#"{"name":"lint","version":"1.2.0"}"#).unwrap();
        let (lines, code) = cli_lines(&dir, &dir, false, true, true, Some("release \"%s\""), "up");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, 0);
        let root = crate::chrome::shell_quote(&[dir.display().to_string()]);
        assert!(lines.contains(&format!("  git -C {root} tag -f -a lint--v1.2.0 -m \"release \\\"1.2.0\\\"\"")), "{lines:?}");
        assert_eq!(lines.last().unwrap(), &format!("  git -C {root} push --force up refs/tags/lint--v1.2.0"));
    }
}
