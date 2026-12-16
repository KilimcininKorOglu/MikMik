use super::*;

fn fresh(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("claude-runner-host-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn put(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn snapshot(taken: Option<Taken>) -> Snapshot {
    match taken {
        Some(Taken::Snapshot(snapshot)) => snapshot,
        other => panic!("no snapshot: {other:?}"),
    }
}

#[test]
fn an_explicit_missing_host_folder_warns_before_the_first_session() {
    let root = fresh("missing-host");
    let log = Log::quiet();
    let host = root.join("not-mounted");
    let _ = capture_for_runner(&host, true, None, &log, "", None);
    assert!(log.lines().iter().any(|line| line.contains("host config can't be copied") && line.contains("not-mounted")));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn projected_config_requires_read_only_mounts_and_published_names_and_omits_secrets() {
    use std::os::unix::fs::symlink;
    let mounts = "2 1 0:1 / /config ro,relatime - tmpfs tmpfs rw";
    assert!(read_only_volume(Path::new("/config"), mounts));
    assert!(!read_only_volume(Path::new("/config"), &format!("{mounts}\n3 2 0:1 / /config/hooks rw - tmpfs tmpfs rw")));
    assert!(!read_only_volume(Path::new("/config/other"), mounts));
    let host = fresh("volume");
    let volume = host.join("..2026_12_03_15_00_00.12456");
    put(&volume, "settings.json", r#"{"model":"opus"}"#);
    put(&volume, "CLAUDE.md", "not published");
    put(&volume, "hooks/setup", "run");
    put(&volume, "hooks/key", "Bearer private-value");
    for name in ["settings.json", "hooks"] {
        symlink(format!("..data/{name}"), host.join(name)).unwrap();
    }
    symlink("..data/other", host.join("CLAUDE.md")).unwrap();
    let files = capture_projection(&host, &volume, 1000, &["private-value"], &Log::quiet()).unwrap_or_else(|_| panic!("capture failed"));
    assert_eq!(files.keys().map(String::as_str).collect::<Vec<_>>(), ["hooks/setup", "settings.json"]);
    std::fs::remove_dir_all(host).unwrap();
}

#[test]
fn a_memory_snapshot_seeds_the_operators_own_config_and_leaves_runtime_state_on_the_host() {
    let root = fresh("memory");
    let host = root.join("host");
    put(&host, "settings.json", r#"{"model":"opus"}"#);
    put(&host, "CLAUDE.md", "be brief\n");
    put(&host, "agents/review.md", "agent\n");
    put(&host, "skills/mine/SKILL.md", "mine\n");
    put(&host, "skills/orgskill/SKILL.md", "org\n");
    put(&host, "skills/manifest.json", r#"{"skills":[{"name":"orgskill"}]}"#);
    put(&host, "plugins/synced/x.json", "{}");
    put(&host, "hooks/pre.sh", "#!/bin/sh\n");
    put(&host, "hooks/.ccr-git/x", "runner's own\n");
    put(&host, "projects/p/s.jsonl", "{}\n");
    put(&host, ".credentials.json", "{}");
    put(&host, "history.jsonl", "{}\n");
    put(&host, ".claude.json", r#"{"mcpServers":{"docs":{"command":"docs-server"},"web":{"url":"https://mcp.example"},"odd":{"type":"pipe"}}}"#);
    let log = Log::quiet();
    let snapshot = snapshot(capture(&host, true, None, &log));
    let lines = log.lines();
    assert!(lines.contains(&"[runner:warn] host mcpServers entry \"web\" has a \"url\" but no \"type\" (add \"type\": \"http\", \"sse\", or \"ws\") \u{2014} ignoring (the Claude child would drop it silently)".to_string()), "{lines:?}");
    assert!(lines.contains(&"[runner:warn] host mcpServers entry \"odd\" has unsupported type \"pipe\" \u{2014} ignoring (the Claude child would drop it silently)".to_string()), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("[runner:startup] host config snapshot: 6 file(s), ") && l.ends_with(&format!(" KiB from {}, 1 mcpServer(s)", host.display()))), "{lines:?}");

    let session = root.join("cse_1.claude-config");
    let id = "a".repeat(64);
    assert_eq!(seed(&session, &snapshot, "", Some(&id), &log), Ok(Seeded::Seeded));
    for kept in ["settings.json", "CLAUDE.md", "agents/review.md", "skills/mine/SKILL.md", "hooks/pre.sh"] {
        assert_eq!(std::fs::read(session.join(kept)).unwrap(), std::fs::read(host.join(kept)).unwrap(), "{kept}");
    }
    for left in ["skills/orgskill", "skills/manifest.json", "plugins", "hooks/.ccr-git", "projects", ".credentials.json", "history.jsonl"] {
        assert!(!session.join(left).exists(), "{left}");
    }
    let config: Value = serde_json::from_str(&std::fs::read_to_string(session.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(config, serde_json::json!({"mcpServers": {"docs": {"command": "docs-server"}}, "userID": id}));
    assert_eq!(std::fs::metadata(session.join(".claude.json")).unwrap().mode() & 0o777, 0o600);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_host_config_over_the_cap_is_not_applied_and_each_session_is_told() {
    let root = fresh("cap");
    let host = root.join("host");
    put(&host, "settings.json", "{}");
    put(&host, "agents/big.md", &"x".repeat(200));
    let log = Log::quiet();
    let Some(Taken::NotApplied(not)) = capture_capped(&host, true, None, 100, &log) else { panic!("over the cap") };
    let message = "host config exceeds 100 bytes at agents/big.md \u{2014} reduce it or set SELF_HOSTED_RUNNER_HOST_CONFIG_DIR to a slimmer dir (the limit covers the whole directory with --host-config-snapshot memory, and only settings*.json, CLAUDE.md and hooks/ with --host-config-snapshot disk)";
    assert!(log.lines().contains(&format!("[runner:startup] host config snapshot from {} failed (sessions will start with empty config): HostConfigOverCapError: {message}", host.display())), "{:?}", log.lines());
    assert_eq!(
        not_applied_notice(&not),
        format!("Host config from {} was not applied: {message}. This session has none of the runner operator's user-level settings, skills, plugins or MCP servers. Operators: see --host-config-snapshot in the self-hosted runner guide; large plugin sets can also be pre-populated with CLAUDE_CODE_PLUGIN_SEED_DIR.", host.display())
    );
    let base = root.join("base");
    std::fs::create_dir_all(&base).unwrap();
    let snapshot = snapshot(capture_capped(&host, true, Some(&base), 100, &log));
    assert!(matches!(&snapshot.storage, Storage::Disk { manifest, .. } if manifest.contains_key("agents/big.md")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_disk_snapshot_changed_after_startup_refuses_this_and_every_later_session() {
    let root = fresh("tamper");
    let host = root.join("host");
    let base = root.join("base");
    std::fs::create_dir_all(&base).unwrap();
    put(&host, "settings.json", "{}");
    put(&host, "agents/review.md", "agent one\n");
    let log = Log::quiet();
    let snapshot = snapshot(capture(&host, true, Some(&base), &log));
    let Storage::Disk { dir, .. } = &snapshot.storage else { panic!("disk") };
    assert!(dir.starts_with(&base) && dir.file_name().unwrap().to_string_lossy().starts_with(PREFIX));
    assert!(log.lines().iter().any(|l| l.starts_with("[runner:startup] host config snapshot (disk): 2 file(s), ")), "{:?}", log.lines());

    let first = root.join("one");
    assert_eq!(seed(&first, &snapshot, "", None, &log), Ok(Seeded::Seeded));
    assert_eq!(std::fs::read_to_string(first.join("agents/review.md")).unwrap(), "agent one\n");

    std::fs::write(dir.join("agents/review.md"), "agent two\n").unwrap();
    let second = root.join("two");
    let refused = "Host config snapshot was modified after runner startup (agents/review.md: content changed) \u{2014} restart the runner; it will not start sessions until then";
    assert_eq!(seed(&second, &snapshot, "", None, &log), Err(refused.to_string()));
    assert!(!second.join("settings.json").exists(), "the seeded files are taken back");
    assert!(log.lines().contains(&format!("[runner:error] {refused}")));
    assert!(log.lines().contains(&"[runner:error] this runner now refuses to start sessions until it is restarted \u{2014} replace it".to_string()));

    std::fs::write(dir.join("agents/review.md"), "agent one\n").unwrap();
    let third = root.join("three");
    assert_eq!(
        seed(&third, &snapshot, "", None, &log),
        Err("Host config snapshot was modified after runner startup (agents/review.md: content changed; found by an earlier session on this runner) \u{2014} restart the runner; it will not start sessions until then".to_string())
    );

    let fresh_snapshot = snapshot_of(&host, &log);
    let blocked = root.join("blocked");
    put(&blocked, "agents", "a file\n");
    let Err(message) = seed(&blocked, &fresh_snapshot, "", None, &log) else { panic!("refused") };
    assert!(message.starts_with(&format!("Session path {} exists and is not a plain directory \u{2014} refusing to use it", blocked.join("agents").display())), "{message}");
    let _ = std::fs::remove_dir_all(&root);
}

fn snapshot_of(host: &Path, log: &Log) -> Snapshot {
    snapshot(capture(host, true, None, log))
}
