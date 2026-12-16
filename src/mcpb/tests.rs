use super::*;
use serde_json::json;
use std::cell::RefCell;
use std::io::{Read, Write};

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mcpb-{tag}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn bundle(files: &[(&str, &[u8], u32)], links: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, bytes, mode) in files {
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(*mode);
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    for (name, target) in links {
        writer.add_symlink(*name, *target, zip::write::SimpleFileOptions::default()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn manifest(user_config: Option<Value>) -> Vec<u8> {
    let mut value = json!({
        "manifest_version": "0.2",
        "name": "weather",
        "version": "1.0.0",
        "description": "Forecasts",
        "author": {"name": "Ada"},
        "server": {
            "type": "node",
            "entry_point": "server/index.js",
            "mcp_config": {"command": "node", "args": ["${__dirname}/server/index.js", "${user_config.dirs}"], "env": {"TOKEN": "${user_config.token}", "UNITS": "${user_config.units}"}}
        },
        "unknown_key": true
    });
    if let Some(options) = user_config {
        value["user_config"] = options;
    }
    serde_json::to_vec(&value).unwrap()
}

fn plain_bundle() -> Vec<u8> {
    bundle(&[("manifest.json", &manifest(None), 0o644), ("server/index.js", b"console.log(1)\n", 0o755), ("server/data.bin", &[0, 159, 146, 150], 0o644)], &[("server/link", "/etc/passwd")])
}

fn no_saved(_: &str, _: &str) -> Option<Map<String, Value>> {
    None
}

fn no_save(_: &str, _: &str, _: &Map<String, Value>, _: &Map<String, Value>) -> Result<(), String> {
    Err("nothing is saved here".into())
}

fn store_at(dir: &Path) -> Store<'static> {
    Store { dir: dir.to_path_buf(), saved: &no_saved, save: &no_save, client: &direct }
}

fn direct() -> reqwest::ClientBuilder {
    reqwest::Client::builder().no_proxy()
}

fn request<'a>(source: &'a str, plugin_path: &'a Path, plugin_id: &'a str) -> Request<'a> {
    Request { source, plugin_path, plugin_id, progress: None, values: None, want_config: false }
}

fn record_of(dir: &Path) -> Map<String, Value> {
    let path = std::fs::read_dir(dir).unwrap().flatten().map(|entry| entry.path()).find(|path| path.to_string_lossy().ends_with(".metadata.json")).unwrap();
    cache::read(&path).unwrap().unwrap()
}

#[test]
fn a_local_bundle_extracts_outside_the_plugin_and_is_reused_until_it_changes() {
    let root = temp("local");
    let plugin = root.join("plugin");
    let cache_dir = root.join("plugins/mcpb");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("weather.mcpb"), plain_bundle()).unwrap();
    let store = store_at(&cache_dir);
    let Outcome::Loaded { manifest, config, extracted } = load(&store, &request("weather.mcpb", &plugin, "wx@market")).unwrap() else { panic!("loads") };
    assert!(extracted.starts_with(&cache_dir));
    assert_eq!(extracted.file_name().unwrap().len(), 20);
    assert!(!plugin.join(".mcpb-cache").exists());
    assert_eq!(manifest.get("unknown_key"), None);
    let script = extracted.join("server/index.js");
    assert_eq!(
        config,
        json!({
            "command": "node",
            "args": [format!("{}/server/index.js", extracted.display()), "${user_config.dirs}"],
            "env": {"TOKEN": "${user_config.token}", "UNITS": "${user_config.units}"},
            "configuredCommand": {"command": "node", "args": ["${__dirname}/server/index.js", "${user_config.dirs}"]}
        })
    );
    assert_eq!(std::fs::read(&script).unwrap(), b"console.log(1)\n");
    assert_eq!(std::fs::read(extracted.join("server/data.bin")).unwrap(), [0, 159, 146, 150]);
    let link = std::fs::symlink_metadata(extracted.join("server/link")).unwrap();
    assert!(link.is_file(), "a link entry is written as a file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);
    }
    let record = record_of(&cache_dir);
    assert_eq!(record.keys().collect::<Vec<_>>(), ["source", "contentHash", "extractedPath", "cachedAt", "lastChecked", "sourceIdentity", "pluginIds"]);
    assert_eq!(record["pluginIds"], json!(["wx@market"]));
    std::thread::sleep(Duration::from_millis(5));
    let Outcome::Loaded { extracted: again, .. } = load(&store, &request("weather.mcpb", &plugin, "wx@market")).unwrap() else { panic!("loads") };
    assert_eq!(again, extracted);
    assert_eq!(record_of(&cache_dir)["cachedAt"], record["cachedAt"]);
    std::fs::write(plugin.join("weather.mcpb"), plain_bundle()).unwrap();
    std::fs::File::options().write(true).open(plugin.join("weather.mcpb")).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(60)).unwrap();
    load(&store, &request("weather.mcpb", &plugin, "wx@market")).unwrap();
    assert_ne!(record_of(&cache_dir)["cachedAt"], record["cachedAt"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unsafe_entries_and_bad_manifests_are_refused() {
    let root = temp("refused");
    let plugin = root.join("plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    let store = store_at(&root.join("mcpb"));
    let cases: [(&str, Vec<u8>, &str); 5] = [
        ("up.mcpb", bundle(&[("manifest.json", &manifest(None), 0o644), ("../evil.txt", b"x", 0o644)], &[]), "Unsafe file path detected: \"../evil.txt\". Path traversal or absolute paths are not allowed."),
        ("abs.mcpb", bundle(&[("manifest.json", &manifest(None), 0o644), ("/tmp/evil.txt", b"x", 0o644)], &[]), "Unsafe file path detected: \"/tmp/evil.txt\". Path traversal or absolute paths are not allowed."),
        ("none.dxt", bundle(&[("readme.md", b"hi", 0o644)], &[]), "No manifest.json found in MCPB file"),
        ("author.mcpb", bundle(&[("manifest.json", br#"{"manifest_version":"1","name":"n","version":"1","description":"d","server":{"type":"node","entry_point":"x","mcp_config":{"command":"c"}}}"#, 0o644)], &[]), "Invalid manifest: author: Required"),
        ("version.mcpb", bundle(&[("manifest.json", br#"{"name":"n","version":"1","description":"d","author":{"name":"a"},"server":{"type":"go","entry_point":"x","mcp_config":{"command":"c"}}}"#, 0o644)], &[]), "Invalid manifest: server: Invalid enum value. Expected 'python' | 'node' | 'binary', received 'go'"),
    ];
    for (name, bytes, expected) in cases {
        std::fs::write(plugin.join(name), bytes).unwrap();
        assert_eq!(load(&store, &request(name, &plugin, "p@m")).unwrap_err(), expected, "{name}");
    }
    assert!(!root.join("evil.txt").exists() && !Path::new("/tmp/evil.txt").exists());
    std::fs::write(plugin.join("refine.mcpb"), bundle(&[("manifest.json", br#"{"name":"n","version":"1","description":"d","author":{"name":"a"},"server":{"type":"node","entry_point":"x","mcp_config":{"command":"c"}}}"#, 0o644)], &[])).unwrap();
    assert_eq!(load(&store, &request("refine.mcpb", &plugin, "p@m")).unwrap_err(), "Invalid manifest: Either 'dxt_version' (deprecated) or 'manifest_version' must be provided");
    assert!(escapes(&plugin, "../other/x.mcpb"));
    assert!(escapes(&plugin, "/abs/x.mcpb"));
    assert!(!escapes(&plugin, "bundles/x.mcpb"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn user_config_is_asked_for_then_substituted() {
    let root = temp("config");
    let plugin = root.join("plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    let options = json!({
        "token": {"type": "string", "title": "API token", "description": "t", "required": true, "sensitive": true},
        "dirs": {"type": "string", "title": "Folders", "description": "d", "multiple": true},
        "units": {"type": "string", "title": "Units", "description": "u", "default": "metric"}
    });
    let directories = json!({"dirs": {"type": "directory", "title": "Folders", "description": "d", "multiple": true}});
    assert_eq!(user_config::problems(json!({"dirs": ["/a", "/b"]}).as_object().unwrap(), directories.as_object().unwrap()), ["Folders must be a path string"]);
    std::fs::write(plugin.join("w.mcpb"), bundle(&[("manifest.json", &manifest(Some(options)), 0o644)], &[])).unwrap();
    let saved: RefCell<Vec<(String, String, Map<String, Value>)>> = RefCell::new(Vec::new());
    let save = |plugin: &str, server: &str, values: &Map<String, Value>, _: &Map<String, Value>| -> Result<(), String> {
        saved.borrow_mut().push((plugin.into(), server.into(), values.clone()));
        Ok(())
    };
    let store = Store { dir: root.join("mcpb"), saved: &no_saved, save: &save, client: &direct };
    let Outcome::NeedsConfig { errors, existing, schema, .. } = load(&store, &request("w.mcpb", &plugin, "wx@m")).unwrap() else { panic!("waits") };
    assert_eq!(errors, ["API token is required but not provided"]);
    assert!(existing.is_empty());
    assert_eq!(schema.keys().collect::<Vec<_>>(), ["token", "dirs", "units"]);
    let values = json!({"token": "s3cret", "dirs": ["/a", "/b"]});
    let given = Request { values: values.as_object(), ..request("w.mcpb", &plugin, "wx@m") };
    let Outcome::Loaded { config, extracted, .. } = load(&store, &given).unwrap() else { panic!("loads") };
    assert_eq!(config["args"], json!([format!("{}/server/index.js", extracted.display()), "/a", "/b"]));
    assert_eq!(config["env"], json!({"TOKEN": "s3cret", "UNITS": "metric"}));
    assert_eq!(*saved.borrow(), [("wx@m".to_string(), "weather".to_string(), values.as_object().unwrap().clone())]);
    assert_eq!(
        needs_config_line("weather", &store_schema(&root, &plugin), &Map::new(), "wx").unwrap(),
        "MCP server \"weather\" needs configuration before it can start: set weather.token with --config KEY=VALUE, or in Claude Code run /plugin, select \"wx\" in the Installed tab, and choose Configure."
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn store_schema(root: &Path, plugin: &Path) -> Map<String, Value> {
    let store = store_at(&root.join("mcpb"));
    match load(&store, &Request { want_config: true, ..request("w.mcpb", plugin, "wx@m") }).unwrap() {
        Outcome::NeedsConfig { schema, .. } => schema,
        Outcome::Loaded { .. } => panic!("asked for its options"),
    }
}

#[test]
fn uninstall_deletes_a_bundle_only_once_no_plugin_uses_it() {
    let root = temp("forget");
    let cache_dir = root.join("mcpb");
    let store = store_at(&cache_dir);
    let mut extracted = PathBuf::new();
    for (folder, id) in [("one", "one@m"), ("two", "two@m")] {
        let plugin = root.join(folder);
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("w.mcpb"), plain_bundle()).unwrap();
        let Outcome::Loaded { extracted: at, .. } = load(&store, &request("w.mcpb", &plugin, id)).unwrap() else { panic!("loads") };
        extracted = at;
    }
    let records = || -> Vec<Map<String, Value>> {
        std::fs::read_dir(&cache_dir).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().ends_with(".metadata.json")).map(|entry| cache::read(&entry.path()).unwrap().unwrap()).collect()
    };
    assert_eq!(records().len(), 2);
    forget_in(&cache_dir, "one@m");
    assert!(extracted.join("manifest.json").is_file(), "two@m still uses it");
    assert_eq!(records().iter().map(|record| record["pluginIds"].clone()).collect::<Vec<_>>(), [json!(["two@m"])]);
    forget_in(&cache_dir, "two@m");
    assert!(!extracted.exists());
    assert!(records().is_empty());
    let leftovers: Vec<_> = std::fs::read_dir(&cache_dir).unwrap().flatten().map(|entry| entry.file_name()).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn the_age_sweep_removes_unused_extractions() {
    let root = temp("sweep");
    let old = root.join("0123456789abcdef0123");
    let fresh = root.join("aaaaaaaaaaaaaaaaaaaa");
    for dir in [&old, &fresh] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("manifest.json"), "{}").unwrap();
    }
    let past = std::time::SystemTime::now() - Duration::from_secs(90 * 86_400);
    std::fs::File::options().write(true).open(old.join("manifest.json")).unwrap().set_modified(past).unwrap();
    std::fs::File::open(&old).unwrap().set_modified(past).unwrap();
    std::fs::write(root.join("keep-me.txt"), "x").unwrap();
    sweep_in(&root, std::time::SystemTime::now() - Duration::from_secs(30 * 86_400));
    assert!(!old.exists());
    assert!(fresh.join("manifest.json").exists() && root.join("keep-me.txt").exists());
    let _ = std::fs::remove_dir_all(&root);
}

fn serve_once(body: Vec<u8>) -> (u16, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(&body);
        String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string()
    });
    (port, handle)
}

#[test]
fn a_url_bundle_downloads_once_then_reuses_its_extraction() {
    let root = temp("url");
    let plugin = root.join("plugin");
    std::fs::create_dir_all(&plugin).unwrap();
    let (port, served) = serve_once(plain_bundle());
    let url = format!("http://127.0.0.1:{port}/b/weather.mcpb?sig=abc");
    let store = store_at(&root.join("mcpb"));
    let Outcome::Loaded { extracted, .. } = load(&store, &request(&url, &plugin, "wx@m")).unwrap() else { panic!("loads") };
    assert_eq!(served.join().unwrap(), "GET /b/weather.mcpb?sig=abc HTTP/1.1");
    let record = record_of(&root.join("mcpb"));
    assert!(record.get("sourceIdentity").is_none());
    let Outcome::Loaded { extracted: again, .. } = load(&store, &request(&url, &plugin, "wx@m")).unwrap() else { panic!("reused") };
    assert_eq!(again, extracted);
    assert_eq!(shown(&url), format!("http://127.0.0.1:{port}/b/weather.mcpb"));
    let _ = std::fs::remove_dir_all(&root);
}

static REFUSING_PROXY: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

fn all_proxy_only(name: &str) -> Option<String> {
    (name == "ALL_PROXY").then(|| format!("http://127.0.0.1:{}", REFUSING_PROXY.get().expect("the proxy listens")))
}

fn tunnelled_client() -> reqwest::ClientBuilder {
    crate::bridge::proxy::tunnelled(reqwest::Client::builder(), all_proxy_only)
}

#[test]
fn a_bundle_download_tunnels_through_an_all_proxy_and_a_refusal_fails_it() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    REFUSING_PROXY.set(listener.local_addr().unwrap().port()).ok();
    let seen = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").ok();
        String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string()
    });
    let root = temp("proxy");
    let store = Store { dir: root.join("mcpb"), saved: &no_saved, save: &no_save, client: &tunnelled_client };
    let error = load(&store, &request("https://bundles.example.invalid/w.mcpb", &root, "wx@m")).unwrap_err();
    assert_eq!(seen.join().unwrap(), "CONNECT bundles.example.invalid:443 HTTP/1.1");
    assert_eq!(error, "Failed to download MCPB file from https://bundles.example.invalid/w.mcpb: proxy refused the connection");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_bundle_of_a_plugin_a_spare_holds_for_its_claim_is_skipped() {
    let id = format!("wx@held-{}", uuid::Uuid::new_v4().simple());
    let root = temp("held");
    crate::spare::SPARE.hold_for_test(&id);
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    let made = plugin_bundle("wx", &root, &id, "./w.mcpb", &mut errors, &mut warnings);
    crate::spare::SPARE.unhold_for_test(&id);
    assert!(made.is_none());
    assert!(errors.is_empty() && warnings.is_empty(), "{errors:?} {warnings:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_bundle_is_listed_by_its_path_or_its_shown_url() {
    assert_eq!(listed_entry("w.mcpb"), json!({ "name": "./w.mcpb", "type": "mcpb", "target": "./w.mcpb" }));
    assert_eq!(listed_entry("./b/w.dxt"), json!({ "name": "./b/w.dxt", "type": "mcpb", "target": "./b/w.dxt" }));
    assert_eq!(listed_entry("https://u:p@cdn.example/w.mcpb?t=1"), json!({ "name": "https://cdn.example/w.mcpb", "type": "mcpb", "target": "https://cdn.example/w.mcpb" }));
}
