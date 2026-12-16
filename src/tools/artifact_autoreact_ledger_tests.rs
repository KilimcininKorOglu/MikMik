use super::*;

const SID: &str = "6f0e2b1a-1c2d-4e3f-8a9b-0c1d2e3f4a5b";
const BOARD: &str = "11111111-2222-4333-8444-555555555555";
const DECK: &str = "22222222-3333-4444-8555-666666666666";
const ACCOUNT: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn scanned(now: i64) -> ArtifactState {
    let mut artifact = ArtifactState {
        turn_timestamps: vec![now - 2 * HOUR_MS, now - 60_000],
        baselined: true,
        ever_baselined: true,
        ever_had_threads: true,
        stamp_high_water: Some("2026-12-10T03:00:00.000Z".into()),
        last_scan_at: Some(now - 5_000),
        account: Some(ACCOUNT.into()),
        ..ArtifactState::default()
    };
    artifact.threads.insert(
        "t1".into(),
        ThreadState {
            activated_at: Some("2026-12-10T02:00:00.000Z".into()),
            activated_observed: true,
            seen: ["c1".to_string(), "c2".to_string()].into_iter().collect(),
            sent: [("c2".to_string(), Some("2026-12-10T02:30:00.000Z".to_string())), ("c1".to_string(), None)].into_iter().collect(),
            own_reply_ids: ["r1".to_string()].into_iter().collect(),
            consecutive_auto: 2,
            ..ThreadState::default()
        },
    );
    artifact
}

#[test]
fn a_resumed_conversation_takes_the_scan_state_back_from_its_ledger() {
    let now = chrono::Utc::now().timestamp_millis();
    let mut live = State::default();
    live.artifacts.insert(BOARD.into(), scanned(now));
    let written = record(&live, SID, now, Some(ACCOUNT)).expect("a scanned artifact is written");
    assert_eq!(written["type"], RECORD);
    assert_eq!(written["accountUuid"], ACCOUNT);
    let entry = &written["artifacts"][BOARD];
    assert_eq!(entry["savedAt"], now - 5_000, "the entry is dated by the last read");
    assert_eq!(entry["turnTimestamps"], json!([now - 60_000]), "a turn over an hour old is not kept");
    assert_eq!(entry["threads"][0], json!({"id": "t1", "activatedAt": "2026-12-10T02:00:00.000Z", "activatedAtObserved": true, "seen": ["c1", "c2"], "sent": [["c2", "2026-12-10T02:30:00.000Z"], ["c1", null]], "ownReplyIds": ["r1"]}));

    let older = json!({"type": RECORD, "v": 1, "sessionId": SID, "accountUuid": ACCOUNT, "artifacts": {DECK: entry.clone()}});
    let other = json!({"type": RECORD, "v": 1, "sessionId": "other", "accountUuid": ACCOUNT, "artifacts": {DECK: entry.clone()}});
    let rows = vec![older, written.clone(), other];

    let mut resumed = Ledger::default();
    take_up(&mut resumed, &mut Latches::default(), SID, Some(ACCOUNT), Some(&rows), None);
    assert!(take(&mut resumed, SID, DECK, Some(ACCOUNT), now).is_none());
    let taken = take(&mut resumed, SID, BOARD, Some(ACCOUNT), now).expect("the artifact's entry");
    assert!(take(&mut resumed, SID, BOARD, Some(ACCOUNT), now).is_none(), "an entry is taken up once");
    let mut artifact = ArtifactState::default();
    rehydrate(&mut artifact, &taken);
    assert_eq!(artifact.stamp_high_water.as_deref(), Some("2026-12-10T03:00:00.000Z"));
    assert!(artifact.ever_baselined && artifact.ever_had_threads);
    assert!(!artifact.baselined, "a fresh state reads the artifact once before it acts");
    assert_eq!(artifact.turn_timestamps, [now - 60_000]);
    assert_eq!(artifact.last_scan_at, Some(now - 5_000));
    let thread = &artifact.threads["t1"];
    assert!(thread.seen.contains("c2") && thread.own_reply_ids.contains("r1"));
    assert_eq!(thread.sent.get("c2"), Some(&Some("2026-12-10T02:30:00.000Z".to_string())));
    assert_eq!(thread.consecutive_auto, 0);

    let mut foreign_ledger = Ledger::default();
    take_up(&mut foreign_ledger, &mut Latches::default(), SID, Some("ffffffff-0000-4000-8000-000000000000"), Some(&rows), None);
    let foreign = take(&mut foreign_ledger, SID, BOARD, Some("ffffffff-0000-4000-8000-000000000000"), now).unwrap();
    assert_eq!(foreign["threads"], json!([]));
    assert_eq!(foreign["stampHighWater"], Value::Null);
    assert_eq!(foreign["everBaselined"], false);

    let mut late = Ledger::default();
    take_up(&mut late, &mut Latches::default(), SID, Some(ACCOUNT), Some(&rows), None);
    assert!(take(&mut late, SID, BOARD, Some(ACCOUNT), now + MAX_AGE_MS).is_none());
}

#[test]
fn the_ledger_is_written_when_it_changes_and_at_exit() {
    let now = chrono::Utc::now().timestamp_millis();
    let mut state = State::default();
    state.artifacts.insert(BOARD.into(), ArtifactState { account: None, ..scanned(now) });
    state.ledger.pending = Some(Pending {
        sid: SID.into(),
        account: None,
        slugs: [
            (DECK.to_string(), json!({"savedAt": now - 60_000, "stampHighWater": null, "everBaselined": true, "everHadThreads": false, "turnTimestamps": [], "interrupted": true})),
            ("33333333-4444-4555-8666-777777777777".to_string(), json!({"savedAt": now - 2 * MAX_AGE_MS, "stampHighWater": null, "everBaselined": true, "everHadThreads": false, "turnTimestamps": []})),
        ]
        .into_iter()
        .collect(),
    });
    let first = due(&mut state, SID, now, false).expect("the first ledger is written");
    let artifacts = first["artifacts"].as_object().unwrap();
    assert_eq!(artifacts.keys().map(String::as_str).collect::<Vec<_>>(), [BOARD, DECK]);
    assert_eq!(artifacts[DECK], json!({"savedAt": now - 60_000, "stampHighWater": null, "everBaselined": true, "everHadThreads": false, "turnTimestamps": []}));
    assert!(due(&mut state, SID, now + 1_000, false).is_none(), "nothing changed");
    assert!(due(&mut state, SID, now + 1_000, true).is_some(), "the exit writes it regardless");
    state.artifacts[BOARD].threads["t1"].seen.insert("c3".into());
    assert!(due(&mut state, SID, now + 1_500, false).is_none());
    state.artifacts[BOARD].turn_timestamps.push(now + 2_000);
    assert!(due(&mut state, SID, now + 2_000, false).is_some(), "a new comment turn is written");
    state.artifacts[BOARD].last_scan_at = Some(now + 3_000);
    assert!(due(&mut state, SID, now + 3_000, false).is_none(), "a later read alone is not");
    assert!(due(&mut state, SID, now + 3_000 + REWRITE_MS, false).is_some(), "after an hour it is written again");
}

#[test]
fn an_interrupted_artifact_is_paused_again_on_resume_and_a_handoff_retires_the_ledger() {
    let now = chrono::Utc::now().timestamp_millis();
    let mut state = State::default();
    state.artifacts.insert(BOARD.into(), ArtifactState { account: None, ..scanned(now) });
    state.latches.pause(BOARD);
    state.latches.pause(DECK);
    let written = due(&mut state, SID, now, false).expect("a paused artifact is written");
    let artifacts = written["artifacts"].as_object().unwrap();
    assert_eq!(artifacts.keys().map(String::as_str).collect::<Vec<_>>(), [BOARD, DECK]);
    assert_eq!(artifacts[BOARD]["interrupted"], true);
    assert_eq!(artifacts[BOARD]["threads"][0]["id"], "t1", "a pause keeps what the scan knew");
    assert_eq!(artifacts[DECK]["interrupted"], true);
    assert_eq!(artifacts[DECK]["threads"], json!([]));

    let mut latches = Latches::default();
    let mut ledger = Ledger::default();
    take_up(&mut ledger, &mut latches, SID, None, Some(std::slice::from_ref(&written)), None);
    assert!(latches.swept.contains(BOARD) && latches.swept.contains(DECK));
    assert!(latches.stopped.contains(BOARD), "a pause stops the scans until it lifts");
    assert_eq!(latches.latch_changed_at.get(DECK).copied(), artifacts[DECK]["savedAt"].as_i64(), "the latch is dated by the ledger");
    assert_eq!(ledger.owner.as_ref().map(|(sid, _)| sid.as_str()), Some(SID));
    latches.lift(BOARD);
    assert!(!latches.stopped.contains(BOARD) && !latches.swept.contains(BOARD));

    retire_in(&mut state, Some(SID.to_string()));
    assert!(due(&mut state, SID, now + 1_000, true).is_none(), "the background session keeps the ledger now");
    assert!(state.artifacts.is_empty());
    assert!(state.latches.left_behind(DECK), "the pause stays with the conversation it was in");
}
