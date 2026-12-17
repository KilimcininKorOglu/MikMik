use super::*;

pub(crate) fn load(root: &Path, index: usize) -> std::result::Result<String, Value> {
    let failure = |kind: &str, message: String| json!({"plugin":format!("inline[{index}]"), "type":kind, "message":message, "path":root});
    let url_entry = URL_ENTRIES.lock().unwrap_or_else(|error| error.into_inner()).get(root).cloned();
    if let Some(UrlEntry::Failed(message)) = url_entry {
        return Err(json!({"plugin":format!("inline[{index}]"), "type":"generic-error", "message":message}));
    }
    if let Err(err) = std::fs::metadata(root) {
        let errno = if err.kind()==std::io::ErrorKind::NotFound { String::new() } else { format!(" ({})",errno_code(&err)) };
        return Err(failure("path-not-found", format!("Path not found: {}{errno}",root.display())));
    }
    // A downloaded plugin with no manifest takes its download's name (`st`).
    let folder_name = match &url_entry {
        Some(UrlEntry::Loaded(name)) => name.as_str(),
        _ => root.file_name().and_then(|s| s.to_str()).unwrap_or(""),
    };
    let path = root.join(".claude-plugin/plugin.json");
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) => return Err(failure("generic-error",format!("Failed to load plugin: Plugin {folder_name}: failed to read manifest file at {}. Read error: {e}",path.display()))),
    };
    let (name, stated) = if let Some(bytes) = bytes {
        let text = String::from_utf8_lossy(&bytes);
        let manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| failure("generic-error",format!("Failed to load plugin: Plugin {folder_name} has a corrupt manifest file at {}. JSON parse error: {}",path.display(),crate::plugin_validate::json_error(&text,&e))))?;
        let name = manifest.get("name").and_then(Value::as_str).unwrap_or("");
        static INVALID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[@:\s/\\\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Default_Ignorable_Code_Point}\x{2800}]").unwrap());
        if name.is_empty() || INVALID.is_match(name) { return Err(failure("manifest-validation-error",format!("Manifest validation failed: name: \"{}\" is not a valid plugin name (must be non-empty and must not contain \"@\", \":\", whitespace, path separators, or invisible/control characters) (in {})",display_text(name,120),path.display()))); }
        (name.to_owned(), compatible::manifest_range(&manifest).cloned())
    } else { (folder_name.to_owned(), None) };
    crate::plugin_hooks::load(root).map_err(|_| failure("generic-error", format!("Failed to load plugin: {name}: plugin hooks could not be loaded")))?;
    if let (Some(UrlEntry::Loaded(_)), Some(miss)) = (&url_entry, stated.as_ref().and_then(compatible::miss)) {
        let id = format!("{name}@inline");
        HELD_OUT.lock().unwrap_or_else(|error| error.into_inner()).insert(id.clone(), root.to_path_buf());
        return Err(json!({"plugin": id, "type": "engine-range-unsatisfied", "message": compatible::not_loaded(&name, &miss)}));
    }
    Ok(name)
}

static HELD_OUT: std::sync::LazyLock<std::sync::Mutex<HashMap<String, PathBuf>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) fn held_out(id: &str) -> Option<PathBuf> {
    HELD_OUT.lock().unwrap_or_else(|error| error.into_inner()).get(id).cloned()
}

pub(crate) fn downloaded(root: &Path) -> bool {
    matches!(URL_ENTRIES.lock().unwrap_or_else(|error| error.into_inner()).get(root), Some(UrlEntry::Loaded(_)))
}

#[derive(Clone)]
enum UrlEntry {
    Loaded(String),
    Failed(String),
}

static URL_ENTRIES: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, UrlEntry>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

const URL_TIMEOUT: Duration = Duration::from_millis(30_000);
const URL_MAX_BYTES: u64 = 268_435_456;

static SESSION_CACHE: std::sync::LazyLock<std::result::Result<PathBuf, String>> = std::sync::LazyLock::new(|| {
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(16).collect();
    let path = crate::temp_root::base().join(format!("claude-plugin-session-{suffix}"));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&path).map_err(|error| error.to_string())?;
    crate::skills::debug_log_line(&format!("Created session plugin cache at {}", path.display()));
    Ok(path)
});

pub(crate) fn session_cache() -> std::result::Result<PathBuf, String> {
    SESSION_CACHE.clone()
}

fn url_stem(url: &reqwest::Url) -> String {
    let last = url.path().rsplit('/').next().unwrap_or("");
    let stem = if last.len() >= 4 && last.is_char_boundary(last.len() - 4) && last[last.len() - 4..].eq_ignore_ascii_case(".zip") { &last[..last.len() - 4] } else { last };
    let stem = if stem.is_empty() { "download" } else { stem };
    stem.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect()
}

pub(crate) async fn fetch_urls(urls: &[String], first: usize) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(urls.len());
    for (offset, url) in urls.iter().enumerate() {
        let index = first + offset;
        let (root, entry) = match fetch_url(url, index).await {
            Ok((root, name)) => (root, UrlEntry::Loaded(name)),
            Err(message) => {
                crate::skills::debug_log_line(&format!("Failed to load session plugin from --plugin-url #{index}: {message}"));
                let placeholder = SESSION_CACHE.clone().unwrap_or_else(|_| crate::temp_root::base()).join(format!("url-{index}.failed"));
                (placeholder, UrlEntry::Failed(message))
            }
        };
        URL_ENTRIES.lock().unwrap_or_else(|error| error.into_inner()).insert(root.clone(), entry);
        roots.push(root);
    }
    roots
}

async fn fetch_url(url: &str, index: usize) -> std::result::Result<(PathBuf, String), String> {
    static FULL_URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").expect("valid regex"));
    if !FULL_URL.is_match(url) && config::growthbook_feature("tengu_sequential_mango").and_then(|value| value.as_bool()) != Some(false) {
        return Err("Refused a --plugin-url that is not a full URL and did not download it. A full URL has // after its scheme, as https://example.com/plugin.zip does. If you did not type this option, a shell pattern such as * probably matched a file or folder named like it: delete it, or write ./* instead.".into());
    }
    let failed = |message: String| format!("Failed to load plugin: {message}");
    let parsed = reqwest::Url::parse(url).map_err(|_| failed("Invalid URL".into()))?;
    let cache = SESSION_CACHE.clone().map_err(failed)?;
    let shown = format!("{}{}", parsed.origin().ascii_serialization(), parsed.path());
    let name = format!("url-{index}-{}", url_stem(&parsed));
    let archive = cache.join(format!("{name}.zip"));
    match download(&parsed, &archive, &shown).await {
        Ok(()) => crate::skills::debug_log_line(&format!("Downloaded inline plugin from {shown}")),
        Err(error) if archive.is_file() => {
            crate::skills::debug_log_line(&format!("Re-fetch of inline plugin from {shown} failed; reusing cached {}: {error}", archive.display()));
        }
        Err(error) => return Err(failed(error)),
    }
    let extract_dir = cache.join(format!("inline-{index}-{name}"));
    extract(&archive, &extract_dir).map_err(failed)?;
    let root = unwrap_root(&extract_dir);
    if root != extract_dir {
        crate::skills::debug_log_line(&format!("Inline plugin zip had wrapper directory; using {}", root.display()));
    }
    Ok((root, name))
}

async fn download(url: &reqwest::Url, archive: &Path, shown: &str) -> std::result::Result<(), String> {
    let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
        .timeout(URL_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let mut response = client.get(url.clone()).send().await.map_err(|error| {
        if error.is_timeout() { "The operation timed out.".to_string() } else { error.to_string() }
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {} {} from {shown}", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    if let Some(length) = response.content_length().filter(|length| *length > URL_MAX_BYTES) {
        return Err(format!("Plugin archive too large ({length} bytes, max {URL_MAX_BYTES}) from {shown}"));
    }
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
    let part = PathBuf::from(format!("{}.{suffix}.part", archive.display()));
    let written = async {
        let mut file = std::fs::File::create(&part).map_err(|error| error.to_string())?;
        let mut total = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            total += chunk.len() as u64;
            if total > URL_MAX_BYTES {
                return Err(format!("Plugin archive exceeded {URL_MAX_BYTES} bytes from {shown}"));
            }
            file.write_all(&chunk).map_err(|error| error.to_string())?;
        }
        std::fs::rename(&part, archive).map_err(|error| error.to_string())
    }
    .await;
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

fn extract(archive: &Path, dir: &Path) -> std::result::Result<(), String> {
    let data = std::fs::read(archive).map_err(|error| error.to_string())?;
    let entries = crate::cmd_import_conversations::unzip(&data)?;
    let modes: HashMap<String, u32> = zip::ZipArchive::new(std::io::Cursor::new(&data))
        .map(|mut zip| (0..zip.len()).filter_map(|at| zip.by_index_raw(at).ok().and_then(|file| Some((file.name().ok()?.into_owned(), file.unix_mode()?)))).collect())
        .unwrap_or_default();
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
    let staging = PathBuf::from(format!("{}.staging-{suffix}", dir.display()));
    let written = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&staging)?;
        for (name, bytes) in &entries {
            let target = staging.join(name);
            if name.ends_with('/') {
                std::fs::create_dir_all(&target)?;
                continue;
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&target, bytes)?;
            #[cfg(unix)]
            if let Some(mode) = modes.get(name).filter(|mode| *mode & 0o111 != 0) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o755));
            }
        }
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
        std::fs::rename(&staging, dir)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error.to_string());
    }
    crate::skills::debug_log_line(&format!("Extracted inline plugin zip; swapping it into {}", dir.display()));
    Ok(())
}

fn unwrap_root(dir: &Path) -> PathBuf {
    let names: Vec<(String, bool)> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.file_type().is_ok_and(|kind| kind.is_dir())))
                .filter(|(name, _)| name != "__MACOSX" && name != ".DS_Store")
                .collect()
        })
        .unwrap_or_default();
    if names.iter().any(|(name, _)| name == ".claude-plugin") {
        return dir.to_path_buf();
    }
    if let [(name, true)] = names.as_slice() {
        let inner = dir.join(name);
        if inner.join(".claude-plugin").exists() {
            return inner;
        }
        let marks = std::fs::read_dir(&inner).is_ok_and(|entries| {
            entries.flatten().any(|entry| MARKERS.contains(&entry.file_name().to_string_lossy().as_ref()))
        });
        if !MARKERS.contains(&name.as_str()) && marks {
            return inner;
        }
    }
    dir.to_path_buf()
}

const COMPONENT_DIRS: [&str; 8] = ["commands", "skills", "agents", "hooks", "themes", "output-styles", "monitors", "workflows"];
const MARKERS: [&str; 12] = [".claude-plugin", "commands", "skills", "agents", "hooks", "themes", "output-styles", "monitors", "workflows", "SKILL.md", ".mcp.json", ".lsp.json"];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DirKind {
    Unreadable,
    Plugin(String),
    Collection { children: Vec<String>, skipped: Vec<String>, marketplace_root: bool },
}

fn opens(path: &Path) -> Option<bool> {
    match std::fs::File::open(path) {
        Ok(_) => Some(true),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(false),
        Err(_) => None,
    }
}

pub(crate) fn classify(dir: &Path) -> DirKind {
    let Ok(read) = std::fs::read_dir(dir) else { return DirKind::Unreadable };
    let entries: Vec<(String, bool)> = read.flatten().map(|entry| {
        let linked_or_dir = entry.file_type().is_ok_and(|kind| kind.is_dir() || kind.is_symlink());
        (entry.file_name().to_string_lossy().into_owned(), linked_or_dir)
    }).collect();
    let manifest = |root: &Path| root.join(".claude-plugin").join("plugin.json");
    let marketplace_root = entries.iter().any(|(name, _)| name == ".claude-plugin")
        && opens(&manifest(dir)) == Some(false)
        && opens(&dir.join(".claude-plugin").join("marketplace.json")) == Some(true);
    let entries: Vec<&(String, bool)> = entries.iter().filter(|(name, _)| !(marketplace_root && name == ".claude-plugin")).collect();
    let empty_mcp = std::fs::metadata(dir.join(".mcp.json")).map_or_else(|error| error.kind() == std::io::ErrorKind::NotFound, |meta| meta.is_file() && meta.len() == 0);
    let marks: Vec<&str> = entries.iter().map(|(name, _)| name.as_str())
        .filter(|name| MARKERS.contains(name) && !(*name == ".mcp.json" && empty_mcp)).collect();
    let marker = marks.iter().find(|name| !COMPONENT_DIRS.contains(name))
        .or_else(|| marks.iter().find(|name| opens(&manifest(&dir.join(name))) == Some(false)));
    if let Some(marker) = marker {
        return DirKind::Plugin(marker.to_string());
    }
    let mut names: Vec<&str> = entries.iter().filter(|(name, linked_or_dir)| *linked_or_dir && !name.starts_with('.')).map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    let (children, skipped): (Vec<&str>, Vec<&str>) = names.into_iter().partition(|name| opens(&manifest(&dir.join(name))) != Some(false));
    DirKind::Collection { children: children.into_iter().map(str::to_string).collect(), skipped: skipped.into_iter().map(str::to_string).collect(), marketplace_root }
}

pub(crate) fn expanded_len(root: &Path) -> usize {
    if root.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
        return 1;
    }
    match classify(root) {
        DirKind::Collection { children, .. } => children.len(),
        DirKind::Plugin(_) | DirKind::Unreadable => 1,
    }
}

pub(crate) fn expand(root: PathBuf) -> Vec<PathBuf> {
    if root.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
        return vec![root];
    }
    match classify(&root) {
        DirKind::Plugin(marker) => {
            crate::skills::debug_log_at("DEBUG", &format!("--plugin-dir {} is one plugin: {marker} at its top marks it", root.display()));
            vec![root]
        }
        DirKind::Unreadable => vec![root],
        DirKind::Collection { children, skipped, marketplace_root } => {
            let why = if marketplace_root {
                " (its .claude-plugin/marketplace.json lists plugins and is not read here; with no .claude-plugin/plugin.json beside it the folder is not itself a plugin)"
            } else {
                " (nothing at its top marks it as one plugin)"
            };
            let loading = if children.is_empty() { "none".to_string() } else { children.join(", ") };
            let missing = if skipped.is_empty() { String::new() } else { format!("; no manifest in {}", skipped.join(", ")) };
            crate::skills::debug_log_at("DEBUG", &format!("--plugin-dir {} is a folder of plugins{why}: loading {loading}{missing}", root.display()));
            children.into_iter().map(|child| root.join(child)).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("plugin-dir-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn folder_of_plugins_expands_and_one_plugin_stays() {
        let root = fixture("collection");
        for name in ["alpha", "beta"] {
            std::fs::create_dir_all(root.join(name).join(".claude-plugin")).unwrap();
            std::fs::write(root.join(name).join(".claude-plugin/plugin.json"), format!("{{\"name\":\"{name}\"}}")).unwrap();
        }
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::create_dir_all(root.join(".hidden/.claude-plugin")).unwrap();
        assert_eq!(classify(&root), DirKind::Collection { children: vec!["alpha".into(), "beta".into()], skipped: vec!["notes".into()], marketplace_root: false });
        assert_eq!(expand(root.clone()), vec![root.join("alpha"), root.join("beta")]);
        std::fs::create_dir_all(root.join("skills/x")).unwrap();
        assert_eq!(classify(&root), DirKind::Plugin("skills".into()));
        assert_eq!(expand(root.join("alpha")), vec![root.join("alpha")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn marketplace_root_lists_its_plugins_as_a_collection() {
        let root = fixture("marketplace");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/marketplace.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("one/.claude-plugin")).unwrap();
        std::fs::write(root.join("one/.claude-plugin/plugin.json"), "{}").unwrap();
        assert_eq!(classify(&root), DirKind::Collection { children: vec!["one".into()], skipped: vec![], marketplace_root: true });
        let _ = std::fs::remove_dir_all(&root);
    }
}
