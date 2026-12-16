use super::*;

const SID: &str = "6f0e2b1a-1c2d-4e3f-8a9b-0c1d2e3f4a5b";
const BOARD: &str = "11111111-2222-4333-8444-555555555555";
const DECK: &str = "22222222-3333-4444-8555-666666666666";
const NOTES: &str = "33333333-4444-4555-8666-777777777777";

fn line(artifacts: Value) -> Value {
    json!({"type": RECORD, "v": 1, "sessionId": SID, "artifacts": artifacts})
}

fn resume<'a>(records: &'a Map<String, Value>, holders: Holders, torn: &'a HashSet<String>) -> Resume<'a> {
    static NONE_FREED: std::sync::LazyLock<HashSet<String>> = std::sync::LazyLock::new(HashSet::new);
    Resume { records: Some(records), allowed: true, holders: Some(holders), torn_stops: torn, freed: &NONE_FREED, auto_replies_on: true, comments_on: true, tool: true, background: false, now: 1_800_000_000_000 }
}

#[test]
fn a_resumed_session_re_arms_its_monitors() {
    let mut written = Vec::new();
    let unwired = |_: &str| false;
    let mut store = Store::default();
    {
        let mut write = |record: Value| {
            written.push(record);
            true
        };
        let mut hooks = Hooks { wired: &unwired, latched: &unwired, latch: &|_| {}, write: &mut write };
        touch(&mut store, &mut hooks, SID, None, false);
        arm_in(&mut store, &mut hooks, NOTES, Some("Notes"), None);
        arm_in(&mut store, &mut hooks, DECK, None, None);
        arm_in(&mut store, &mut hooks, BOARD, Some("Board"), None);
        for (slug, at) in [(NOTES, 1000.0), (DECK, 2000.0), (BOARD, 3000.0)] {
            store.by_slug[slug]["writtenAtMs"] = json!(at);
        }
        stop_in(&mut store, &mut hooks, NOTES);
    }
    assert_eq!(written.len(), 4);
    assert_eq!(written[3]["artifacts"][NOTES]["state"], "stopped");
    assert_eq!(written[3]["artifacts"][NOTES]["title"], "Notes", "a stop keeps the title it was armed with");
    assert_eq!(written[3]["artifacts"].as_object().unwrap().keys().next().map(String::as_str), Some(NOTES));

    let mut rows = vec![json!({"type": "user", "sessionId": SID}), json!({"type": RECORD, "v": 1, "sessionId": "other", "artifacts": {DECK: {"state": "stopped", "writtenAtMs": 9e15}}})];
    rows.extend(written.iter().cloned());
    let restored = restore_rows(SID, &rows).expect("the record reads back");
    assert!(!restored.lossy);

    let latched = std::cell::RefCell::new(Vec::new());
    let latch = |slug: &str| latched.borrow_mut().push(slug.to_string());
    let mut rewritten = 0;
    let mut count = |_: Value| {
        rewritten += 1;
        true
    };
    let mut resumed = Store::default();
    let records = {
        let mut hooks = Hooks { wired: &unwired, latched: &unwired, latch: &latch, write: &mut count };
        touch(&mut resumed, &mut hooks, SID, None, false);
        seed(&mut resumed, &mut hooks, restored);
        take_restored(&mut resumed, &mut hooks, None)
    };
    assert_eq!(*latched.borrow(), [NOTES], "a recorded stop latches the watch");
    assert_eq!(rewritten, 0, "what was read back is not written again");
    assert_eq!(records.len(), 3);

    let torn = HashSet::new();
    let plan = plan(&resume(&records, Holders::None, &torn));
    assert_eq!(plan.rearm, [(BOARD.to_string(), Some("Board".to_string())), (DECK.to_string(), None)]);
    assert_eq!(plan.plain, None);
    assert!(plan.notices.is_empty(), "{:?}", plan.notices);

    let mut off = resume(&records, Holders::None, &torn);
    off.auto_replies_on = false;
    let plan = super::plan(&off);
    assert!(plan.rearm.is_empty());
    assert_eq!(plan.plain.as_deref(), Some(BOARD));
    assert_eq!(
        plan.notices,
        [
            (format!("Artifact comment monitor for https://claude.ai/code/artifact/{BOARD} didn't resume: automatic replies are turned off in this session."), true),
            (format!("Automatic replies were not resumed for https://claude.ai/code/artifact/{DECK}. Ask Claude to watch one of these, or publish it again, to turn its replies back on."), false),
        ]
    );
}

#[test]
fn the_record_lines_merge_the_way_the_loader_merges_them() {
    let first = line(json!({BOARD: {"state": "armed", "writtenAtMs": 1000}, NOTES: {"state": "stopped", "writtenAtMs": 1500, "title": "Notes"}}));
    let second = line(json!({DECK: {"state": "armed", "writtenAtMs": 2000}}));
    let restored = restore_rows(SID, &[first, second]).unwrap();
    assert!(restored.lossy, "a merge across lines is a lossy read");
    assert_eq!(restored.records.keys().cloned().collect::<Vec<_>>(), [DECK, NOTES]);
    assert_eq!(restored.records[NOTES]["title"], "Notes");

    let stop = line(json!({BOARD: {"state": "stopped", "writtenAtMs": 3000}}));
    let newer = line(json!({BOARD: {"state": "armed", "writtenAtMs": 4000}}));
    let older = line(json!({BOARD: {"state": "armed", "writtenAtMs": 2000}}));
    assert_eq!(restore_rows(SID, &[stop.clone(), newer]).unwrap().records[BOARD]["state"], "armed");
    assert_eq!(restore_rows(SID, &[stop, older]).unwrap().records[BOARD]["state"], "stopped");

    let mut torn = line(json!({BOARD: {"state": "armed", "writtenAtMs": 1000, "title": "Board"}}));
    torn["tailTorn"] = json!(true);
    let restored = restore_rows(SID, &[torn]).unwrap();
    assert_eq!(restored.records[BOARD]["state"], "stopped");
    assert_eq!(restored.records[BOARD]["title"], "Board");
    assert_eq!(restored.torn_stops, [BOARD]);
    let stops: HashSet<String> = restored.torn_stops.iter().cloned().collect();
    let plan = plan(&resume(&restored.records, Holders::None, &stops));
    assert_eq!(plan.notices, [(format!("Automatic replies for https://claude.ai/code/artifact/{BOARD} were not resumed: this conversation's saved watch state was incomplete. Ask Claude to watch it again; replies come back with the next publish after that."), true)]);

    assert!(restore_rows("someone-else", &[line(json!({}))]).is_none());
    assert!(restore_rows(SID, &[json!({"type": RECORD, "v": 2, "sessionId": SID, "artifacts": {}})]).is_none());
}

#[test]
fn a_monitor_another_live_session_holds_is_not_doubled() {
    let now = 1_800_000_000_000_i64;
    let holder = json!({
        "pid": 4242, "sessionId": SID, "procStart": "Thu Dec 10 01:00:00 2026", "kind": "interactive", "entrypoint": "cli",
        "name": "review", "nameSource": "user", "cwd": "/work/site", "status": "idle",
        "statusUpdatedAt": now - 5 * 60_000, "startedAt": now - 2 * 3_600_000,
    });
    let stale = json!({"pid": 5151, "sessionId": SID, "procStart": "Wed Dec  9 01:00:00 2026", "kind": "interactive"});
    let elsewhere = json!({"pid": 6262, "sessionId": "another-conversation", "procStart": "x"});
    let me = json!({"pid": 99, "sessionId": SID, "procStart": "mine"});
    let running = |pid: u64| matches!(pid, 4242 | 5151 | 6262 | 99);
    let same = |pid: u64, start: &str| Some(pid == 4242 && start == "Thu Dec 10 01:00:00 2026");
    let records = [holder.clone(), stale.clone(), elsewhere, me];
    let holders = probe(&records, SID, 99, &running, &same);
    assert_eq!(holders, Holders::Live { holder: holder.clone(), others: 0 });
    assert_eq!(probe(&[stale.clone()], SID, 99, &running, &same), Holders::None);
    assert_eq!(probe(&[stale], SID, 99, &running, &|_, _| None), Holders::Unknown);
    assert_eq!(probe(&[json!({"pid": 4242, "sessionId": SID})], SID, 99, &running, &same), Holders::Unknown);

    let artifacts: Map<String, Value> = [
        (BOARD.to_string(), json!({"state": "armed", "writtenAtMs": 2000, "title": "Board"})),
        (DECK.to_string(), json!({"state": "armed", "writtenAtMs": 1000})),
    ]
    .into_iter()
    .collect();
    let torn = HashSet::new();
    let plan = plan(&resume(&artifacts, holders, &torn));
    assert!(plan.rearm.is_empty(), "no monitor is armed a second time");
    assert_eq!(plan.plain.as_deref(), Some(BOARD), "the newest is watched without replies");
    assert_eq!(
        plan.notices,
        [(
            format!("Artifact comment monitor for https://claude.ai/code/artifact/{BOARD} didn't resume its automatic replies here: this conversation is also open in another terminal (\"review\", /work/site, idle for 5m), which may already be replying to this Artifact's comments. Close that session and resume again here to move the replies, or keep using it there."),
            true
        )]
    );

    let mut agent = holder;
    agent["kind"] = json!("bg");
    let plan = super::plan(&resume(&artifacts, Holders::Live { holder: agent, others: 1 }, &torn));
    assert_eq!(plan.notices[0].0, format!("Artifact comment monitor for https://claude.ai/code/artifact/{BOARD} didn't resume its automatic replies here: this conversation is also open in a background agent (\"review\", /work/site, idle for 5m) and 1 other session, which may already be replying to this Artifact's comments. Stop it with `claude agents` and close the other session, then publish the Artifact again here to turn them back on."));

    let plan = super::plan(&resume(&artifacts, Holders::Unknown, &torn));
    assert!(plan.rearm.is_empty());
    assert_eq!(
        plan.notices,
        [
            (format!("Artifact comment monitor for https://claude.ai/code/artifact/{BOARD} didn't resume its automatic replies: this session couldn't confirm that no other session of this conversation is already replying for it. If no other session is running, publish the Artifact again here to turn them back on."), true),
            (format!("Automatic replies were not resumed for https://claude.ai/code/artifact/{DECK}. Ask Claude to watch one of these, or publish it again, to turn its replies back on."), false),
        ]
    );
}

#[test]
fn a_monitor_in_another_organization_says_where_it_may_be() {
    assert_eq!(
        carried_text(&format!("https://claude.ai/code/artifact/{BOARD}"), "other_org", false, None, false),
        format!("Artifact comment monitor for https://claude.ai/code/artifact/{BOARD} didn't resume: this artifact is in another organization. If it's one of yours, run /login and sign in there, then publish it again here to turn automatic replies back on. If it's in an account whose data you moved, look in your artifacts for a copy.")
    );
    assert!(notice_level("other_org"));
    assert!(!notice_level("recorded_stop"));
}

const OTHER: &str = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";

fn keys(artifacts: &Map<String, Value>) -> Vec<&str> {
    artifacts.keys().map(String::as_str).collect()
}

#[test]
fn a_switch_inside_the_session_leaves_the_other_monitors_with_their_conversation() {
    let dir = std::env::temp_dir().join(format!("artifact-monitor-switch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (first, second) = (dir.join("first.jsonl"), dir.join("second.jsonl"));
    std::fs::write(&first, "{\"type\":\"user\"}\n").unwrap();
    std::fs::write(&second, "{\"type\":\"user\"}").unwrap();
    let wired = |slug: &str| slug == BOARD;
    let latched = std::cell::RefCell::new(Vec::new());
    let latch = |slug: &str| latched.borrow_mut().push(slug.to_string());
    let mut written: Vec<Value> = Vec::new();
    let mut store = Store::default();
    let mut write = |record: Value| {
        written.push(record);
        true
    };
    let mut hooks = Hooks { wired: &wired, latched: &|_| false, latch: &latch, write: &mut write };
    touch(&mut store, &mut hooks, SID, Some(first.clone()), true);
    arm_in(&mut store, &mut hooks, BOARD, Some("Board"), None);
    arm_in(&mut store, &mut hooks, DECK, None, None);
    leaving(&mut store, &hooks, OTHER);
    touch(&mut store, &mut hooks, OTHER, Some(second.clone()), true);

    let owed: Vec<Line> = store.pending.drain(..).map(|(_, line)| line).collect();
    assert_eq!(owed.len(), 1);
    assert_eq!((owed[0].sid.as_str(), &owed[0].path), (SID, &first));
    assert_eq!(keys(&owed[0].line), [DECK]);
    assert!(append_line(&owed[0]));
    let left = std::fs::read_to_string(&first).unwrap();
    let rows: Vec<Value> = left.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let restored = restore_rows(SID, &rows).unwrap();
    assert_eq!(keys(&restored.records), [DECK]);
    assert_eq!(restored.records[DECK]["state"], "armed", "a monitor that did not run here stays with its conversation");

    stop_in(&mut store, &mut hooks, DECK);
    let owed: Vec<Line> = store.pending.drain(..).map(|(_, line)| line).collect();
    assert_eq!((owed.len(), owed[0].sid.as_str()), (1, SID));
    assert_eq!(owed[0].line[DECK]["state"], "stopped");

    touch(&mut store, &mut hooks, SID, Some(first.clone()), true);
    assert_eq!(store.by_slug[DECK]["state"], "stopped");
    assert_eq!(store.by_slug[BOARD]["state"], "armed");
    let back: Vec<Line> = store.pending.drain(..).map(|(_, line)| line).collect();
    assert_eq!((back.len(), back[0].sid.as_str(), &back[0].path), (1, OTHER, &second));
    assert_eq!(keys(&back[0].line), [DECK]);

    let (lines, stamp) = exit_in(&mut store, &mut hooks, SID, true);
    drop(hooks);
    assert!(lines.is_empty());
    let stamp = stamp.expect("the session wrote this conversation's record");
    assert_eq!(stamp["sessionId"], SID);
    let artifacts = stamp["artifacts"].as_object().unwrap();
    assert_eq!(keys(artifacts), [DECK, BOARD]);
    assert_eq!(artifacts[BOARD]["state"], "armed");
    assert_eq!(*latched.borrow(), [DECK]);
    assert_eq!(written.last().unwrap()["sessionId"], SID);

    let torn = Line { sid: OTHER.to_string(), path: second.clone(), line: [(BOARD.to_string(), json!({"state": "armed", "writtenAtMs": 5}))].into_iter().collect() };
    assert!(append_line(&torn));
    let text = std::fs::read_to_string(&second).unwrap();
    let appended: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert!(text.starts_with("{\"type\":\"user\"}\n{"));
    assert_eq!(appended["artifacts"][BOARD]["state"], "stopped");
    assert!(!append_line(&Line { path: dir.join("gone.jsonl"), ..torn }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_switch_inside_the_session_says_its_monitors_did_not_come_back() {
    let board = format!("https://claude.ai/code/artifact/{BOARD}");
    let deck = format!("https://claude.ai/code/artifact/{DECK}");
    assert_eq!(
        switch_notices(&[BOARD.to_string(), DECK.to_string(), NOTES.to_string()], &[DECK.to_string()], &Holders::None, 0),
        [
            (format!("Automatic replies were not resumed for {board}, {deck} and 1 more: this conversation's saved watch state was incomplete. Ask Claude to watch one of these; replies come back with the next publish after that."), true),
            (format!("Automatic replies were not resumed for {deck} \u{2014} switching conversations inside a session doesn't bring comment monitors back. Publish the Artifact again, or ask Claude to watch it, to turn its replies back on."), false),
        ]
    );
    assert!(switch_notices(&[], &[], &Holders::None, 0).is_empty());
    let now = 1_800_000_000_000_i64;
    let holder = json!({"pid": 4242, "sessionId": SID, "kind": "interactive", "name": "review", "nameSource": "user", "cwd": "/work/site", "status": "idle", "statusUpdatedAt": now - 5 * 60_000});
    assert_eq!(
        switch_notices(&[], &[DECK.to_string()], &Holders::Live { holder: holder.clone(), others: 0 }, now)[0].0,
        format!("Automatic replies were not resumed for {deck} in this conversation \u{2014} it is also open in another terminal (\"review\", /work/site, idle for 5m). If that session holds these monitors, replies continue there, and publishing again here while it does would make both sessions reply; close that session first, then publish the Artifact again here to move them.")
    );
    let mut agent = holder;
    agent["kind"] = json!("bg");
    let notices = switch_notices(&[], &[BOARD.to_string(), DECK.to_string()], &Holders::Live { holder: agent, others: 2 }, now);
    assert!(notices[0].0.ends_with("If one of those sessions holds these monitors, replies continue there, and publishing again here while it does would make two sessions reply; stop that agent with `claude agents` and close the other sessions first, then publish the Artifact again here to move them."), "{}", notices[0].0);
    assert!(!notices[0].1);
}
