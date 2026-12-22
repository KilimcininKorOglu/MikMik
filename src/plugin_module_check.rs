use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

const DRIVER: &str = include_str!("../assets/plugin-module-check.cjs");
const TYPE_ROOT: &str = ".claude-plugin/types";
const REPORT: &str = "claude-plugin-validate-types ";
const USAGE: &str = "mikmik plugin validate: --module takes a hooks module, the mod's folder and at most a memory limit in bytes";
const MEMORY: u64 = 2_147_483_648;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_FILES: usize = 1_000;
const MAX_ENTRIES: usize = 10_000;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct CompilerInput {
    files: BTreeMap<String, Cow<'static, str>>,
    roots: BTreeSet<String>,
    left_out: Vec<Value>,
    limit: u64,
}

pub(crate) fn run(args: &[String]) -> i32 {
    let (entry, root, limit) = match args {
        [entry, root] => (entry, root, MEMORY),
        [entry, root, limit] => match bytes(limit) {
            Some(limit) => (entry, root, limit),
            None => { eprintln!("{USAGE}"); return 1; }
        },
        _ => { eprintln!("{USAGE}"); return 1; }
    };
    let (root, name, entry, source) = match admission(entry, root) {
        Ok(entry) => entry,
        Err(error) => { eprintln!("mikmik plugin validate: {error}"); return 1; }
    };
    let output = match compile(&root, &name, entry, source, limit) {
        Ok(value) => value,
        Err(reason) => json!({"kind": "refused", "message": reason}),
    };
    println!("{REPORT}{}", crate::agentview::redact(&output.to_string()));
    0
}

fn bytes(raw: &str) -> Option<u64> {
    if raw.starts_with('0') || !raw.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    raw.parse::<u64>().ok().filter(|limit| (1..=MAX_SAFE_INTEGER).contains(limit))
}

fn is_source(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else { return false; };
    crate::hooks_module_scan::CODE_EXTENSIONS.iter().any(|suffix| name.ends_with(suffix))
}

fn is_ts(path: &Path) -> bool {
    matches!(path.extension().and_then(|ext| ext.to_str()), Some("ts" | "tsx" | "mts" | "cts"))
}

fn name_in_root(path: &Path) -> String {
    path.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

fn admission(entry: &str, root: &str) -> Result<(PathBuf, String, PathBuf, String), String> {
    use crate::config::normalize_lexically;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let requested_root = normalize_lexically(&cwd.join(root));
    let name = requested_root.file_name().unwrap_or_default().to_string_lossy();
    let requested_entry = normalize_lexically(&cwd.join(entry));
    let outside = || format!("{} is not in {}", requested_entry.display(), requested_root.display());
    let relative = requested_entry.strip_prefix(&requested_root).map_err(|_| outside())?;
    if relative.as_os_str().is_empty() { return Err(outside()); }
    let root = crate::platform::canonicalize(&requested_root).map_err(|_| format!("{name}: {}: no such folder", requested_root.display()))?;
    let real = crate::platform::canonicalize(&requested_entry).map_err(|_| format!("{name}: {}: no such file", requested_entry.display()))?;
    let opened = real.strip_prefix(&root).map_err(|_| format!("{name}: {}: {} resolves outside the plugin's folder", requested_entry.display(), real.display()))?;
    if !is_source(&requested_entry) || !is_source(&real) {
        return Err(format!("{name}: {} is not named like code and was not loaded: a hooks module and the files it imports end in {}",
            requested_entry.display(), crate::hooks_module_scan::CODE_EXTENSIONS_SPELLED));
    }
    let source = read_source(&root, opened).map_err(|why| format!("{name}: {}: {why}", requested_entry.display()))?;
    Ok((root, name.into_owned(), relative.to_path_buf(), source))
}

#[cfg(unix)]
fn open_source(root: &Path, relative: &Path) -> io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use crate::platform::OpenOptionsExt;
    let mut handle = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW).open(root)?;
    let mut components = relative.components().peekable();
    while let Some(std::path::Component::Normal(component)) = components.next() {
        let name = std::ffi::CString::new(component.as_bytes())?;
        let kind = if components.peek().is_some() { libc::O_DIRECTORY } else { libc::O_NONBLOCK };
        let fd = unsafe { libc::openat(handle.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | kind) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        handle = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(handle)
}

#[cfg(not(unix))]
fn open_source(root: &Path, relative: &Path) -> io::Result<std::fs::File> {
    let path = root.join(relative);
    let real = crate::platform::canonicalize(&path)?;
    if !real.starts_with(root) || !real.is_file() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "not a regular file in the plugin's folder"));
    }
    std::fs::File::open(real)
}

fn read_source(root: &Path, relative: &Path) -> Result<String, &'static str> {
    let file = open_source(root, relative).map_err(|_| "could not read the confined file")?;
    let meta = file.metadata().map_err(|_| "could not inspect the confined file")?;
    if !meta.is_file() { return Err("not a regular file"); }
    let limit = crate::hooks_module_scan::MAX_MODULE_FILE;
    if meta.len() > limit { return Err("over 1048576 bytes and was not read"); }
    let mut source = Vec::with_capacity(meta.len() as usize);
    file.take(limit + 1).read_to_end(&mut source).map_err(|_| "could not read the confined file")?;
    if source.len() as u64 > limit { return Err("over 1048576 bytes and was not read"); }
    Ok(String::from_utf8(source).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

fn compile(root: &Path, name: &str, entry: PathBuf, source: String, limit: u64) -> Result<Value, String> {
    let Some(node) = find_node(root) else { return Ok(json!({"kind": "no-runtime"})); };
    if limit < 16 * 1_048_576 { return Ok(past_limit("memory")); }
    let entry_name = name_in_root(&entry);
    let mut roots = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut left_out = Vec::new();
    let mut entries = 0;
    let mut source_bytes = source.len() as u64;
    if is_ts(&entry) { roots.insert(entry_name.clone()); }
    files.insert(entry_name, source.into());
    let mut pending = vec![PathBuf::new()];
    while let Some(folder) = pending.pop() {
        let members = std::fs::read_dir(root.join(&folder)).map_err(|_| format!("{name}: could not list the plugin's files"))?;
        for member in members {
            let member = member.map_err(|_| format!("{name}: could not list the plugin's files"))?;
            entries += 1;
            if entries > MAX_ENTRIES { return Err(format!("{name}: more than {MAX_ENTRIES} files and folders")); }
            let file_name = member.file_name();
            let Some(part) = file_name.to_str() else { continue; };
            if part.starts_with('.') || matches!(part, "node_modules" | "bower_components" | "jspm_packages") { continue; }
            let path = folder.join(part);
            let Ok(kind) = member.file_type() else { continue; };
            if kind.is_dir() { pending.push(path); continue; }
            if path == entry || !is_source(&path) { continue; }
            if files.len() >= MAX_FILES { return Err(format!("{name}: more than {MAX_FILES} source files")); }
            let file = name_in_root(&path);
            match read_source(root, &path) {
                Ok(text) => {
                    source_bytes += text.len() as u64;
                    if source_bytes > crate::hooks_module_scan::MAX_MODULE_TOTAL {
                        return Err(format!("{name}: its TypeScript files come to more than {} bytes", crate::hooks_module_scan::MAX_MODULE_TOTAL));
                    }
                    if is_ts(&path) && (path.starts_with("hooks") || path.starts_with("types") || path.starts_with("tests")) {
                        roots.insert(file.clone());
                    }
                    files.insert(file, text.into());
                }
                Err(reason) => left_out.push(json!({"name": file, "reason": reason})),
            }
        }
    }
    let api_types = crate::bundled_assets::skill_files("plugin-authoring")
        .and_then(|assets| assets.iter().find(|(name, _)| *name == "types/claude-code.d.ts"))
        .map(|(_, text)| *text)
        .ok_or("plugin API declarations were not bundled")?;
    files.insert(format!("{TYPE_ROOT}/claude-code/index.d.ts"), Cow::Borrowed(api_types));
    let mcp = format!("{TYPE_ROOT}/claude-code-mcp/index.d.ts");
    if let Ok(mcp_types) = read_source(root, Path::new(&mcp)) {
        files.insert(mcp, mcp_types.into());
    }
    let input = serde_json::to_vec(&CompilerInput { files, roots, left_out, limit })
        .map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
    Ok(runtime.block_on(async {
        match tokio::time::timeout(Duration::from_secs(60), compiler_worker(node, limit, &input)).await {
            Ok(Ok(output)) => output,
            Ok(Err(_)) => json!({"kind": "threw", "message": "TypeScript compiler did not return findings"}),
            Err(_) => past_limit("time"),
        }
    }))
}

fn find_node(root: &Path) -> Option<PathBuf> {
    std::env::split_paths(&crate::runtime_env::var_os("PATH")?).filter(|dir| dir.is_absolute()).find_map(|dir| {
        let node = crate::platform::canonicalize(&dir.join(if cfg!(windows) { "node.exe" } else { "node" })).ok()?;
        (node.is_file() && !node.starts_with(root)).then_some(node)
    })
}

fn past_limit(limit: &str) -> Value {
    json!({"kind": "past-limit", "limit": limit})
}

async fn compiler_worker(node: PathBuf, limit: u64, input: &[u8]) -> anyhow::Result<Value> {
    let heap_mb = ((limit.min(MEMORY) / 1_048_576) * 3 / 4).max(8);
    let mut child = crate::platform::command_async(node)
        .arg(format!("--max-old-space-size={heap_mb}"))
        .args(["-e", DRIVER])
        .env_clear()
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .kill_on_drop(true).spawn()?;
    let mut pipe = child.stdin.take().ok_or_else(|| anyhow::anyhow!("missing compiler input pipe"))?;
    let compiler = crate::bundled_assets::PLUGIN_TYPECHECKER.decode();
    pipe.write_all(&(compiler.len() as u32).to_be_bytes()).await?;
    pipe.write_all(compiler.as_bytes()).await?;
    pipe.write_all(input).await?;
    drop(pipe);
    let output = child.wait_with_output().await?;
    anyhow::ensure!(output.status.success(), "compiler process failed");
    Ok(serde_json::from_slice(&output.stdout)?)
}
