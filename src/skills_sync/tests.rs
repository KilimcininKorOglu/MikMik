use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

const ORG: &str = "11111111-2222-4333-8444-555555555555";
const ACCOUNT: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";

struct Fake {
    url: String,
    requests: Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>,
    list: Arc<Mutex<(u16, Vec<u8>)>>,
    zips: Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>>,
}

impl Fake {
    fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let list = Arc::new(Mutex::new((200, b"{\"skills\":[]}".to_vec())));
        let zips: Arc<Mutex<HashMap<String, (u16, Vec<u8>)>>> = Arc::new(Mutex::new(HashMap::new()));
        let (seen, listing, archives) = (Arc::clone(&requests), Arc::clone(&list), Arc::clone(&zips));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).map_or(false, |read| read == 1) {
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let mut lines = text.split("\r\n");
                let path = lines.next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string();
                let headers = lines.filter_map(|line| line.split_once(": ")).map(|(name, value)| (name.to_lowercase(), value.to_string())).collect();
                seen.lock().unwrap().push((path.clone(), headers));
                let (status, body) = if path.contains("/skills/list-skills") {
                    listing.lock().unwrap().clone()
                } else {
                    let id = path.split("/skills/").nth(1).and_then(|rest| rest.split('/').next()).unwrap_or("").to_string();
                    archives.lock().unwrap().get(&id).cloned().unwrap_or((404, b"{\"error\":{\"type\":\"not_found_error\"}}".to_vec()))
                };
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Fake { url, requests, list, zips }
    }

    fn list(&self, status: u16, body: Value) {
        *self.list.lock().unwrap() = (status, body.to_string().into_bytes());
    }

    fn zip(&self, id: &str, status: u16, body: Vec<u8>) {
        self.zips.lock().unwrap().insert(id.to_string(), (status, body));
    }

    fn paths(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|(path, _)| path.clone()).collect()
    }

    fn lists(&self) -> usize {
        self.paths().iter().filter(|path| path.contains("list-skills")).count()
    }
}

fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o644);
    for (name, text) in files {
        writer.start_file(*name, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn skill_zip(name: &str) -> Vec<u8> {
    zip_of(&[(&format!("{name}/SKILL.md"), &format!("---\nname: {name}\ndescription: {name} skill\n---\nDo {name}.\n")), (&format!("{name}/.hidden"), "x")])
}

fn listed(id: &str, name: &str, updated: &str) -> Value {
    json!({"id": id, "name": name, "description": format!("{name} skill"), "source": "custom", "updated_at": updated, "creator_type": "user", "partition_by": "account"})
}

struct TestProbe {
    gate: AtomicBool,
    shared: bool,
    flags: HashMap<String, Value>,
    idle: AtomicBool,
    work: AtomicBool,
    work_starts: AtomicU64,
    typed: Instant,
}

impl TestProbe {
    fn new(shared: bool) -> TestProbe {
        TestProbe {
            gate: AtomicBool::new(true),
            shared,
            flags: HashMap::new(),
            idle: AtomicBool::new(false),
            work: AtomicBool::new(false),
            work_starts: AtomicU64::new(0),
            typed: Instant::now(),
        }
    }
}

impl Probe for TestProbe {
    fn gate_open(&self) -> bool {
        self.gate.load(Ordering::SeqCst)
    }
    fn policy_pending(&self) -> bool {
        false
    }
    fn bucket(&self) -> Option<Bucket> {
        Some(Bucket { name: names::bucket(ORG, Some(ACCOUNT)), shared: self.shared })
    }
    fn credentials(&self) -> Option<Credentials> {
        Some(Credentials { token: "sk-ant-oat-fixture".into(), org: ORG.into() })
    }
    fn traffic_held(&self) -> Option<&'static str> {
        None
    }
    fn flag(&self, name: &str) -> Option<Value> {
        self.flags.get(name).cloned()
    }
    fn idle_for(&self, _ms: i64) -> bool {
        self.idle.load(Ordering::SeqCst)
    }
    fn background_work(&self) -> bool {
        self.work.load(Ordering::SeqCst)
    }
    fn activity(&self) -> (Instant, u64) {
        (self.typed, self.work_starts.load(Ordering::SeqCst))
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        let dir = std::env::temp_dir().join(format!("skills-sync-test-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn engine_for(config: &Path, fake: &Fake, interactive: bool, shared: bool) -> Arc<Engine> {
    engine_with(config, fake, interactive, Arc::new(TestProbe::new(shared)))
}

fn engine_with(config: &Path, fake: &Fake, interactive: bool, probe: Arc<TestProbe>) -> Arc<Engine> {
    Engine::new(Ctx {
        config_home: config.to_path_buf(),
        client: api::Client { base_url: fake.url.clone(), interactive, entrypoint: Some(if interactive { "cli" } else { "sdk-cli" }.into()) },
        env_sync: true,
        reuse_within_ms: None,
        headless: !interactive,
        remote_interactive: false,
        probe,
    })
}

fn bucket_root(config: &Path) -> PathBuf {
    store::synced_root(config).join(names::bucket(ORG, Some(ACCOUNT)))
}

fn manifest_names(config: &Path) -> Vec<String> {
    store::read_manifest(&bucket_root(config)).map(|manifest| manifest.skills.into_iter().map(|row| row.name).collect()).unwrap_or_default()
}

fn round(engine: &Arc<Engine>, trigger: Trigger) -> Report {
    engine.run(RoundRequest::new(trigger));
    engine.last_report().unwrap()
}

#[test]
fn a_first_round_lands_the_listed_skills_and_stamps_the_bucket() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "2026-01-01"), listed("skill_b", "beta", "2026-01-02"), json!({"id": "skill_off", "name": "off", "enabled": false})]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    fake.zip("skill_b", 200, skill_zip("beta"));
    let engine = engine_for(&scratch.0, &fake, true, true);

    let report = round(&engine, Trigger::Startup);
    assert_eq!((report.outcome, report.downloaded, report.total), ("success", 2, 2));
    let root = bucket_root(&scratch.0);
    assert!(root.join("alpha/SKILL.md").is_file());
    assert!(root.join("beta/SKILL.md").is_file());
    assert!(!root.join("alpha/.hidden").exists());
    assert!(store::synced_root(&scratch.0).join(format!(".bucket-{ORG}_{ACCOUNT}")).is_file());
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(root.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["skills"][0],
        json!({"skillId": "skill_a", "name": "alpha", "description": "alpha skill", "source": "custom", "updatedAt": "2026-01-01", "isOwn": true})
    );
    assert!(manifest.get("pendingClaims").is_none());
    let stamp = store::read_stamp(&root).expect("a complete round is stamped");
    assert_eq!(stamp.listed_for, ["cli"]);
    assert!(engine.lock().first_listed);
    assert!(!root.join(".staging").join(std::process::id().to_string()).exists());

    let requests = fake.requests.lock().unwrap().clone();
    let (path, headers) = &requests[0];
    assert_eq!(path, &format!("/api/oauth/organizations/{ORG}/skills/list-skills?include_wiggle_skills=true&entrypoint=cli"));
    let header = |name: &str| headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
    assert_eq!(header("authorization").as_deref(), Some("Bearer sk-ant-oat-fixture"));
    assert_eq!(header("x-organization-uuid").as_deref(), Some(ORG));
    assert_eq!(header("anthropic-client-platform").as_deref(), Some("claude_code_cli"));
    assert!(fake.paths().contains(&format!("/api/oauth/organizations/{ORG}/skills/skill_a/download?entrypoint=cli")));
}

#[test]
fn another_session_reuses_a_fresh_stamp_and_an_unchanged_list_keeps_its_token() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "2026-01-01")]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    let first = engine_for(&scratch.0, &fake, true, true);
    assert_eq!(round(&first, Trigger::Startup).downloaded, 1);
    let token = store::read_stamp(&bucket_root(&scratch.0)).unwrap().token;
    assert_eq!(fake.lists(), 1);

    let print = engine_for(&scratch.0, &fake, false, true);
    let listed_for_cli_only = round(&print, Trigger::Startup);
    assert!(!listed_for_cli_only.reused);
    assert_eq!(fake.lists(), 2);
    let again = engine_for(&scratch.0, &fake, false, true);
    let reused = round(&again, Trigger::Startup);
    assert!(reused.reused);
    assert_eq!(fake.lists(), 2);

    let reload = round(&first, Trigger::Reload);
    assert_eq!((reload.outcome, reload.no_changes, reload.downloaded), ("success", true, 0));
    assert_eq!(fake.lists(), 3);
    let stamp = store::read_stamp(&bucket_root(&scratch.0)).unwrap();
    assert_eq!(stamp.token, token);
    assert_eq!(stamp.listed_for, ["cli", "sdk-cli"]);
    assert_eq!(first.lock().last_round_no_changes, Some(true));
}

#[test]
fn a_skill_no_longer_listed_moves_to_the_trash() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "1"), listed("skill_b", "beta", "1")]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    fake.zip("skill_b", 200, skill_zip("beta"));
    let engine = engine_for(&scratch.0, &fake, true, false);
    assert_eq!(round(&engine, Trigger::Startup).downloaded, 2);

    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "1")]}));
    let report = round(&engine, Trigger::Reload);
    assert_eq!((report.outcome, report.removed, report.downloaded), ("success", 1, 0));
    let root = bucket_root(&scratch.0);
    assert!(!root.join("beta").exists());
    assert_eq!(manifest_names(&scratch.0), ["alpha"]);
    let trashed: Vec<PathBuf> = std::fs::read_dir(store::trash_root(&scratch.0)).unwrap().flatten().map(|batch| batch.path().join("beta")).collect();
    assert!(trashed.iter().any(|dir| dir.join("SKILL.md").is_file()));

    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "2")]}));
    fake.zip("skill_a", 200, zip_of(&[("SKILL.md", "---\nname: alpha\n---\nversion two\n")]));
    let report = round(&engine, Trigger::Reload);
    assert_eq!(report.downloaded, 1);
    assert!(std::fs::read_to_string(root.join("alpha/SKILL.md")).unwrap().contains("version two"));
}

#[test]
fn failed_lists_back_off_and_an_unentitled_account_lists_nothing() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(500, json!({"error": {"type": "api_error", "message": "boom"}}));
    let engine = engine_for(&scratch.0, &fake, true, false);
    assert_eq!(round(&engine, Trigger::Startup).outcome, "list_failed");
    assert_eq!(engine.lock().consecutive_failed_rounds, 1);
    fake.list(200, json!({"unexpected": true}));
    assert_eq!(round(&engine, Trigger::Resync).outcome, "list_failed");
    assert_eq!(engine.lock().consecutive_failed_rounds, 2);
    let interval = schedule::interval_ms(None);
    assert_eq!(interval, 600_000);
    assert_eq!([0, 1, 2, 3, 4, 9].map(|failures| schedule::backoff_ms(interval, failures)), [600_000, 600_000, 1_200_000, 2_400_000, 2_400_000, 2_400_000]);
    assert_eq!(schedule::interval_ms(Some(&json!(1))), 300_000);
    assert_eq!(schedule::interval_ms(Some(&json!("x"))), 600_000);
    assert_eq!(schedule::idle_interval_ms(600_000, None), 2_400_000);
    assert_eq!(schedule::idle_interval_ms(600_000, Some(&json!(9))), 2_400_000);

    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "1")]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    assert_eq!(round(&engine, Trigger::Resync).outcome, "success");
    assert_eq!(engine.lock().consecutive_failed_rounds, 0);

    let before = fake.lists();
    fake.list(404, json!({"error": {"type": "not_found_error", "message": "no"}}));
    let report = round(&engine, Trigger::Reload);
    assert_eq!(report.outcome, "not_entitled");
    assert_eq!(fake.lists(), before + 2);
    assert!(!bucket_root(&scratch.0).join("alpha").exists());
    assert_eq!(engine.lock().consecutive_failed_rounds, 1);
}

#[test]
fn an_unusable_archive_is_held_back_until_its_backoff_passes() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "1")]}));
    fake.zip("skill_a", 200, zip_of(&[("README.md", "no skill here")]));
    let engine = engine_for(&scratch.0, &fake, true, false);
    let report = round(&engine, Trigger::Startup);
    assert_eq!((report.outcome, report.failed), ("download_failed", 1));
    assert_eq!(engine.lock().failed_landings["skill_a"].failures, 1);
    assert!(store::read_stamp(&bucket_root(&scratch.0)).is_none());
    assert_eq!(engine.await_download("alpha", std::time::Duration::from_millis(10)), Err("archive unusable".into()));

    let downloads = || fake.paths().iter().filter(|path| path.contains("/download")).count();
    let before = downloads();
    let report = round(&engine, Trigger::Resync);
    assert_eq!((report.outcome, report.held_back), ("landing_held_back", 1));
    assert_eq!(downloads(), before);

    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "2")]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    assert_eq!(round(&engine, Trigger::Resync).downloaded, 1);
    assert!(engine.lock().failed_landings.is_empty());
}

#[test]
fn a_closed_gate_lists_nothing_and_the_launch_gate_needs_no_socket() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    let engine = engine_for(&scratch.0, &fake, true, false);
    let probe = Arc::new(TestProbe { gate: AtomicBool::new(false), ..TestProbe::new(false) });
    let closed = Engine::new(Ctx { probe, ..ctx_like(&engine) });
    assert_eq!(round(&closed, Trigger::Startup).outcome, "gate_closed");
    assert!(fake.paths().is_empty());
    assert!(!store::synced_root(&scratch.0).exists());

    let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
    assert!(gates::launch_allows(&env(&[("CLAUDE_CODE_SYNC_SKILLS", "1")])));
    assert!(!gates::launch_allows(&env(&[])));
    assert!(!gates::launch_allows(&env(&[("CLAUDE_CODE_SYNC_SKILLS", "0")])));
    assert!(!gates::launch_allows(&env(&[("CLAUDE_CODE_SYNC_SKILLS", "1"), ("ANTHROPIC_UNIX_SOCKET", "/tmp/s.sock")])));
    assert!(!gates::launch_allows(&env(&[("CLAUDE_CODE_SYNC_SKILLS", "1"), ("CLAUDE_CODE_REMOTE", "1")])));
}

fn ctx_like(engine: &Engine) -> Ctx {
    Ctx {
        config_home: engine.ctx.config_home.clone(),
        client: api::Client { base_url: engine.ctx.client.base_url.clone(), interactive: true, entrypoint: Some("cli".into()) },
        env_sync: true,
        reuse_within_ms: None,
        headless: false,
        remote_interactive: false,
        probe: Arc::clone(&engine.ctx.probe),
    }
}

#[test]
fn a_print_session_waits_for_the_first_list_within_its_timeout() {
    let scratch = Scratch::new();
    let fake = Fake::start();
    fake.list(200, json!({"skills": [listed("skill_a", "alpha", "1")]}));
    fake.zip("skill_a", 200, skill_zip("alpha"));
    let engine = engine_for(&scratch.0, &fake, false, true);
    let started = Instant::now();
    engine.start_print();
    assert!(engine.wait_first_list(started, std::time::Duration::from_secs(20)));
    let mut state = engine.lock();
    while !state.first_round_settled {
        state = engine.wait(state, Some(std::time::Duration::from_millis(50)));
    }
    assert!(state.resync.is_none());
    drop(state);
    assert_eq!(engine.last_report().unwrap().downloaded, 1);
    assert_eq!(fake.paths()[0], format!("/api/oauth/organizations/{ORG}/skills/list-skills?include_wiggle_skills=true&entrypoint=sdk-cli"));
    assert!(bucket_root(&scratch.0).join("alpha/SKILL.md").is_file());

    let idle = engine_for(&scratch.0, &fake, false, true);
    assert!(!idle.wait_first_list(Instant::now(), std::time::Duration::from_millis(30)));
    engine.stop();
}

#[test]
fn listed_names_that_cannot_be_folders_are_refused() {
    let root = Path::new("/cfg/skills/synced/b");
    assert!(names::dir_for(root, "my skill").is_ok());
    assert_eq!(names::dir_for(root, "a/b").unwrap(), root.join("a_b"));
    for name in [".hidden", "x.meta.json", "tool~g2", "...", "manifest.json", ".staging", "bad\u{7}name", &format!("{ORG}_unbound")] {
        assert!(names::dir_for(root, name).is_err(), "{name}");
    }
    assert_eq!(names::listed_dir("Manifest.json ", root), Err(names::NameError::Invalid("synced item name resolves to reserved path")));
    assert_eq!(names::listed_dir("con", root), Err(names::NameError::Invalid("synced item name resolves to reserved path")));
    let claim = names::parse_claim(&names::claim("alpha", 42, Some("Mon Jan  1")));
    assert_eq!((claim.name.as_str(), claim.owner_pid, claim.owner_start.as_deref()), ("alpha", Some(42), Some("Mon Jan  1")));
}

#[test]
fn an_idle_session_counts_api_answers_and_work_and_wakes_when_work_starts() {
    let now = 10_000_000_000;
    assert!(activity::idle_for(600_000, false, 700_000, None, now));
    assert!(!activity::idle_for(600_000, false, 700_000, Some(now - 100_000), now));
    assert!(activity::idle_for(600_000, false, 700_000, Some(now - 650_000), now));
    assert!(!activity::idle_for(600_000, false, 500_000, None, now));
    assert!(!activity::idle_for(600_000, true, 700_000, None, now));

    let scratch = Scratch::new();
    let fake = Fake::start();
    let probe = Arc::new(TestProbe::new(true));
    let engine = engine_with(&scratch.0, &fake, true, Arc::clone(&probe));
    assert!(!engine.idle_now());
    probe.idle.store(true, Ordering::SeqCst);
    assert!(engine.idle_now());
    probe.work.store(true, Ordering::SeqCst);
    assert!(!engine.idle_now());

    {
        let mut state = engine.lock();
        engine.await_activity(&mut state);
    }
    probe.work_starts.fetch_add(1, Ordering::SeqCst);
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while engine.lock().awaiting_activity.is_some() {
        assert!(Instant::now() < deadline, "work starting ends the wait");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    engine.stop();
}

#[test]
fn the_trash_keeps_each_paths_newest_batches_and_removes_old_unused_ones() {
    let scratch = Scratch::new();
    let trash = scratch.0.join("trash");
    let day = 86_400_000;
    let now = store::now_ms();
    let hash = "0123456789abcdef0123456789abcdef";
    let batch = |age_days: i64, suffix: &str, filled: bool| {
        let name = format!("{}-1-{hash}-{suffix}", now - age_days * day);
        let dir = trash.join(&name);
        std::fs::create_dir_all(if filled { dir.join("alpha") } else { dir }).unwrap();
        name
    };
    let fresh = batch(0, "aaaaaa", true);
    let empty = batch(1, "ffffff", false);
    let two = batch(2, "bbbbbb", true);
    let three = batch(3, "cccccc", true);
    let ten = batch(10, "dddddd", true);
    let twenty = batch(20, "eeeeee", true);
    let held = batch(30, "gggggg", true);
    let leases = trash.join(&held).join("alpha").join(".in_use");
    std::fs::create_dir_all(&leases).unwrap();
    std::fs::write(leases.join(std::process::id().to_string()), json!({"pid": std::process::id()}).to_string()).unwrap();
    let other = format!("{}-1-{}-hhhhhh", now - 40 * day, "f".repeat(32));
    std::fs::create_dir_all(trash.join(&other).join("beta")).unwrap();
    let untagged = format!("{}-1-iiiiii", now - 50 * day);
    std::fs::create_dir_all(trash.join(&untagged)).unwrap();

    let trimmed = store::trim(&trash, &std::collections::HashSet::from([fresh.clone()]));
    assert_eq!(trimmed, store::Trimmed { removed: 2, errors: 0, failure: None });
    let mut left: Vec<String> = std::fs::read_dir(&trash).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    let mut expected = vec![fresh, empty, two, three, held, other, untagged];
    expected.sort();
    assert_eq!(left, expected);
    assert!(!trash.join(ten).exists() && !trash.join(twenty).exists());
}
