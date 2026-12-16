use parking_lot::Mutex;

use serde_json::{json, Value};

const FORMER_MIN_HELD_MS: i64 = 10_000;
const FORMER_MAX: usize = 3;

struct Registered {
    name: String,
    source: String,
    since: i64,
    session_id: String,
}

struct Former {
    name: String,
    until: i64,
    session_id: String,
}

struct Names {
    registered: Option<Registered>,
    former: Vec<Former>,
}

static NAMES: Mutex<Names> = parking_lot::const_mutex(Names { registered: None, former: Vec::new() });

fn key(name: &str) -> String {
    let normal = crate::unicode_norm::nfkc(name);
    let kept: String = normal
        .chars()
        .filter(|ch| ch.is_whitespace() || !(ch.is_control() || crate::agent_hooks::is_format_char(*ch)))
        .collect();
    kept.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join("-")
}

pub(crate) fn register(name: &str, source: &str, since: i64, session_id: &str) {
    let mut names = NAMES.lock();
    names.registered = Some(Registered { name: name.to_string(), source: source.to_string(), since, session_id: session_id.to_string() });
}

pub(crate) fn rename(name: &str, source: &str, session_id: &str, now: i64) -> Vec<(&'static str, Value)> {
    let mut names = NAMES.lock();
    let new_key = key(name);
    let previous = names.registered.take();
    match previous {
        Some(previous) if key(&previous.name) == new_key => {
            names.registered = Some(Registered { name: name.to_string(), source: source.to_string(), since: previous.since, session_id: session_id.to_string() });
        }
        previous => {
            names.former.retain(|former| key(&former.name) != new_key);
            if let Some(previous) = previous.filter(|previous| previous.source != "derived" && now - previous.since >= FORMER_MIN_HELD_MS) {
                let previous_key = key(&previous.name);
                names.former.retain(|former| key(&former.name) != previous_key);
                names.former.insert(0, Former { name: previous.name, until: now, session_id: previous.session_id });
                names.former.truncate(FORMER_MAX);
            }
            names.registered = Some(Registered { name: name.to_string(), source: source.to_string(), since: now, session_id: session_id.to_string() });
        }
    }
    let former = (!names.former.is_empty()).then(|| {
        Value::Array(names.former.iter().map(|former| json!({"name": former.name, "until": former.until, "sessionId": former.session_id})).collect())
    });
    vec![
        ("name", json!(name)),
        ("nameSource", json!(source)),
        ("formerNames", former.unwrap_or(Value::Null)),
        ("nameSince", json!(names.registered.as_ref().map_or(now, |registered| registered.since))),
    ]
}

pub(crate) fn holds(name: &str) -> bool {
    NAMES.lock().registered.as_ref().is_some_and(|registered| key(&registered.name) == key(name))
}

pub(crate) fn holds_given(name: &str) -> bool {
    NAMES.lock().registered.as_ref().is_some_and(|registered| {
        key(&registered.name) == key(name) && registered.source != "derived" && registered.source != "auto"
    })
}

pub(crate) fn same_name(a: &str, b: &str) -> bool {
    key(a) == key(b)
}

const NAME_MAX: usize = 200;
const SUFFIX_TRIES: usize = 16;
pub(crate) const SETTLED_RECHECK: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Moment {
    Startup,
    Recheck,
    Rename,
}

#[derive(Clone, Debug)]
pub(crate) struct LiveName {
    pub pid: i64,
    pub session_id: String,
    pub name: Option<String>,
    pub proc_start: Option<String>,
    pub started_at: i64,
    pub name_since: Option<i64>,
}

static LAST_YIELD: Mutex<Option<(String, String)>> = parking_lot::const_mutex(None);

fn uniqueness_enabled() -> bool {
    crate::config::growthbook_gate("tengu_session_name_uniqueness")
}

fn earlier(a: (i64, &str, i64), b: (i64, &str, i64)) -> bool {
    if a.0 != b.0 {
        return a.0 < b.0;
    }
    if a.1 != b.1 {
        return a.1 < b.1;
    }
    a.2 < b.2
}

fn split_suffix(name: &str) -> Option<(&str, &str)> {
    static SUFFIX: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)-([a-z]+-[a-z]+)(-\d{1,4})?$").expect("valid regex"));
    let found = SUFFIX.captures(name)?;
    let pair = found.get(1)?.as_str().to_lowercase();
    let (adjective, noun) = pair.split_once('-')?;
    if !crate::tools::worktree::ADJECTIVES.contains(&adjective) || !crate::tools::worktree::GERUNDS.contains(&noun) {
        return None;
    }
    let whole = found.get(0)?;
    let base = &name[..whole.start()];
    (!base.is_empty()).then(|| (base, &whole.as_str()[1..]))
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn suffixed(base: &str, taken: &std::collections::HashSet<String>, slug: &mut dyn FnMut() -> String) -> String {
    let with = |suffix: String| format!("{}-{suffix}", clip(base, NAME_MAX - suffix.chars().count() - 1));
    for _ in 0..SUFFIX_TRIES {
        let name = with(slug());
        if !taken.contains(&key(&name)) {
            return name;
        }
    }
    (2..)
        .map(|n| with(format!("{}-{n}", slug())))
        .find(|name| !taken.contains(&key(name)))
        .expect("an unbounded search ends")
}

fn decide(desired: &str, base: &str, me: &LiveName, live: &[LiveName], moment: Moment, slug: &mut dyn FnMut() -> String) -> Option<String> {
    let wanted = key(desired);
    if wanted.is_empty() {
        return None;
    }
    let holders = live.iter().filter(|other| {
        other.pid != me.pid
            && other.proc_start.is_some()
            && other.name.as_deref().is_some_and(|name| key(name) == wanted)
            && match moment {
                Moment::Rename => true,
                Moment::Startup => earlier(
                    (other.started_at, other.proc_start.as_deref().unwrap_or(""), other.pid),
                    (me.started_at, me.proc_start.as_deref().unwrap_or(""), me.pid),
                ),
                Moment::Recheck => earlier(
                    (other.name_since.unwrap_or(other.started_at), other.proc_start.as_deref().unwrap_or(""), other.pid),
                    (me.name_since.unwrap_or(me.started_at), me.proc_start.as_deref().unwrap_or(""), me.pid),
                ),
            }
    });
    if holders.count() == 0 {
        return None;
    }
    let taken: std::collections::HashSet<String> = live.iter().filter_map(|other| other.name.as_deref().map(key)).collect();
    Some(suffixed(base, &taken, slug))
}

fn earlier_yield(desired: &str, current: Option<&str>) -> Option<String> {
    let current = current?;
    let base = split_suffix(desired).map_or(desired, |(base, _)| base);
    if LAST_YIELD.lock().as_ref().is_some_and(|(last_base, last_name)| key(last_name) == key(current) && *last_base == key(base)) {
        return Some(current.to_string());
    }
    let (current_base, suffix) = split_suffix(current)?;
    let clipped = clip(base, NAME_MAX - suffix.chars().count() - 1);
    (current_base.to_lowercase() == clipped.to_lowercase()).then(|| current.to_string())
}

pub(crate) fn claim_unique(desired: &str, moment: Moment, suffix_base: Option<&str>) -> Option<String> {
    if !uniqueness_enabled() {
        return None;
    }
    let own_session = NAMES.lock().registered.as_ref().map(|registered| registered.session_id.clone());
    let me = i64::from(std::process::id());
    let live: Vec<LiveName> = live_names()
        .into_iter()
        .filter(|session| session.pid == me || own_session.as_deref() != Some(session.session_id.as_str()))
        .collect();
    let own = live.iter().find(|session| session.pid == me)?.clone();
    let base = suffix_base.unwrap_or(desired);
    let base = split_suffix(base).map_or(base, |(base, _)| base).to_string();
    let yielded = decide(desired, &base, &own, &live, moment, &mut crate::tools::worktree::short_word_slug)?;
    let reused = earlier_yield(desired, own.name.as_deref()).filter(|name| key(name) != key(desired));
    let name = reused.unwrap_or(yielded);
    crate::skills::debug_log_line(&format!("[session-name] \"{desired}\" is held by another live session; this session takes \"{name}\""));
    *LAST_YIELD.lock() = Some((key(&base), name.clone()));
    Some(name)
}

pub(crate) fn live_names() -> Vec<LiveName> {
    let Ok(entries) = std::fs::read_dir(crate::config::config_dir().join("sessions")) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let pid: i64 = name.strip_suffix(".json")?.parse().ok()?;
            let record: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).ok()?).ok()?;
            let alive = i32::try_from(pid).is_ok_and(|pid| pid > 0 && crate::platform::process_exists(pid));
            alive.then(|| LiveName {
                pid,
                session_id: record.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_string(),
                name: record.get("name").and_then(Value::as_str).map(str::to_string),
                proc_start: record.get("procStart").and_then(Value::as_str).map(str::to_string),
                started_at: record.get("startedAt").and_then(Value::as_i64).unwrap_or(0),
                name_since: record.get("nameSince").and_then(Value::as_i64),
            })
        })
        .collect()
}

pub(crate) fn rename_notice(former: &str, name: &str, contested: &str) -> String {
    format!(
        "This session was renamed from \"{former}\" to \"{name}\" (\"{contested}\" is held by another live session on this machine). Address this one as \"{name}\" from now on."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn former(fields: &[(&'static str, Value)]) -> Value {
        fields.iter().find(|(field, _)| *field == "formerNames").map(|(_, value)| value.clone()).unwrap()
    }

    #[test]
    fn names_held_ten_seconds_become_former_names() {
        register("tuicwd-da", "derived", 0, "s1");
        assert_eq!(former(&rename("alpha", "user", "s1", 60_000)), Value::Null);
        assert_eq!(former(&rename("beta", "user", "s1", 65_000)), Value::Null);
        assert_eq!(former(&rename("gamma", "user", "s1", 80_000)), json!([{"name": "beta", "until": 80_000, "sessionId": "s1"}]));
        let same = rename("GAMMA", "user", "s1", 95_000);
        assert_eq!(same.iter().find(|(field, _)| *field == "nameSince").unwrap().1, json!(80_000));
        assert_eq!(key("  Foo  Bar\u{200b} "), "foo-bar");
    }

    #[test]
    fn a_name_another_live_session_holds_first_is_suffixed() {
        let session = |pid: i64, name: &str, started_at: i64, name_since: Option<i64>| LiveName {
            pid,
            session_id: format!("s{pid}"),
            name: Some(name.to_string()),
            proc_start: Some("p".into()),
            started_at,
            name_since,
        };
        let me = session(2, "Review", 200, Some(500));
        let older = session(1, "review", 100, Some(900));
        let mut slugs = ["calm-aurora", "calm-aurora", "keen-breeze"].into_iter().map(str::to_string);
        let live = [me.clone(), older.clone(), session(3, "Review-calm-aurora", 50, None)];
        assert_eq!(decide("Review", "Review", &me, &live, Moment::Startup, &mut || slugs.next().unwrap()), Some("Review-keen-breeze".into()));
        let newer = session(1, "review", 300, None);
        assert_eq!(decide("Review", "Review", &me, &[me.clone(), newer.clone()], Moment::Startup, &mut || unreachable!()), None);
        assert!(decide("Review", "Review", &me, &[me.clone(), newer], Moment::Rename, &mut || "calm-aurora".into()).is_some());
        assert_eq!(decide("Review", "Review", &me, &[me.clone(), older], Moment::Recheck, &mut || unreachable!()), None);
        assert_eq!(split_suffix("Review-Calm-Aurora-3"), Some(("Review", "Calm-Aurora-3")));
        assert_eq!(split_suffix("Review-plain-words"), None);
        assert_eq!(
            rename_notice("Review", "Review-calm-aurora", "Review"),
            "This session was renamed from \"Review\" to \"Review-calm-aurora\" (\"Review\" is held by another live session on this machine). Address this one as \"Review-calm-aurora\" from now on."
        );
    }
}
