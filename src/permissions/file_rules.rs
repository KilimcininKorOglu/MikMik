use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use serde_json::Value;

use super::ignore::{self, Ignore};
use super::js_regex::is_space;
use super::{edit_target, is_file_tool, normalize, param_rule, resolve, rule_content_field, state_guard, tool_glob_matches, Rule};
use crate::editor_permissions::unescape_rule_content;

fn warn_pattern(pattern: &str, reason: &str, action: &str) {
    static WARNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
    let mut warned = WARNED.lock().unwrap_or_else(|error| error.into_inner());
    if !warned.contains(pattern) {
        warned.insert(pattern.to_owned());
        drop(warned);
        crate::skills::debug_log_at("WARN", &format!(
            "[permission_rules] gitignore-style pattern is unusable ({reason}); {action}: {pattern}"
        ));
    }
}

fn report_give_up(allow: bool) {
    static REPORTED: LazyLock<Mutex<HashSet<bool>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
    if REPORTED.lock().unwrap_or_else(|error| error.into_inner()).insert(allow) {
        crate::skills::debug_log_at("ERROR", "ignore() threw at a match of a path rule");
    }
}

fn space(c: char) -> bool {
    u16::try_from(u32::from(c)).is_ok_and(is_space)
}

fn content(rule: &Rule) -> Option<Cow<'_, str>> {
    rule.spec.as_ref()?;
    let (_, rest) = rule.raw.split_once('(')?;
    let written = rest.strip_suffix(')')?.trim();
    (!written.is_empty()).then(|| unescape_rule_content(written))
}

fn rooted<'c>(rule: &Rule, content: &'c str) -> Option<(Option<PathBuf>, Cow<'c, str>)> {
    if cfg!(windows) {
        let bytes = content.as_bytes();
        if content.starts_with("~\\") || (bytes.first() == Some(&b'\\') && !matches!(bytes.get(1), Some(b'!' | b'#'))) {
            let slashed = content.replace('\\', "/");
            return rooted(rule, &slashed).map(|(root, pattern)| (root, Cow::Owned(pattern.into_owned())));
        }
        let drive_root = |letter: u8| Some(PathBuf::from(format!("{}:\\", char::from(letter.to_ascii_uppercase()))));
        if let Some(rest) = content.strip_prefix("//") {
            if let [letter, b'/', ..] = rest.as_bytes() {
                if letter.is_ascii_alphabetic() {
                    return Some((drive_root(*letter), Cow::Borrowed(&rest[1..])));
                }
            }
        }
        if let [letter, b':', b'/' | b'\\', ..] = bytes {
            if letter.is_ascii_alphabetic() {
                return Some((drive_root(*letter), Cow::Owned(content[2..].replace('\\', "/"))));
            }
        }
    }
    Some(if let Some(rest) = content.strip_prefix("//") {
        (Some(PathBuf::from("/")), Cow::Owned(format!("/{rest}")))
    } else if let Some(rest) = content.strip_prefix('~').filter(|rest| rest.starts_with('/')) {
        (Some(crate::platform::home_dir()?), Cow::Borrowed(rest))
    } else if content.starts_with('/') {
        // Settled to the listing settings file's directory; unsettled, the
        // spelling names the absolute path.
        (Some(rule.base.clone().unwrap_or_else(|| PathBuf::from("/"))), Cow::Borrowed(content))
    } else {
        (None, Cow::Borrowed(content.strip_prefix("./").unwrap_or(content)))
    })
}

fn tidy(pattern: &str) -> String {
    let mut collapsed = String::with_capacity(pattern.len());
    for c in pattern.chars() {
        if !(c == '/' && collapsed.ends_with('/')) {
            collapsed.push(c);
        }
    }
    if collapsed.strip_suffix("/**").unwrap_or(&collapsed).chars().all(space) {
        return collapsed;
    }
    match collapsed.strip_prefix('\u{FEFF}') {
        Some(rest) if rest.starts_with(['!', '#']) => format!("\\{rest}"),
        Some(rest) => rest.to_owned(),
        None => collapsed,
    }
}

fn escaped_star_end(pattern: &str) -> bool {
    pattern.strip_suffix('*').is_some_and(|head| (head.len() - head.trim_end_matches('\\').len()) % 2 == 1)
}

fn open_class_at_end(pattern: &str) -> bool {
    let mut last = None;
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '[' | ']' => last = Some(c),
            _ => {}
        }
    }
    last == Some('[')
}

fn spelling(pattern: &str, allow: bool) -> String {
    let literal_star = allow != pattern.starts_with('!');
    let folder = pattern.strip_suffix("/**");
    let head = folder.unwrap_or(pattern);
    let spelled = if literal_star && escaped_star_end(head) && !open_class_at_end(head) {
        format!("{}[\\*]", &head[..head.len() - 2])
    } else {
        head.to_owned()
    };
    if folder.is_none() {
        return spelled;
    }
    if !spelled.chars().any(|c| c != '/') {
        "/**".to_owned()
    } else if spelled.contains('/') || !allow || spelled.starts_with(['!', '#']) {
        spelled
    } else {
        format!("/{spelled}")
    }
}

fn unescape_specials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(next) if "\\[]!#()|+^$*?".contains(next) || space(next) => out.push(next),
            Some(next) => {
                out.push('\\');
                out.push(next);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn escape_literal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len() + 4);
    for c in text.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '[' | ']' | '(' | ')' | '|' | '+' | '^' | '$' => {
                escaped.push('\\');
                escaped.push(c);
            }
            _ => escaped.push(c),
        }
    }
    if escaped.starts_with(['!', '#']) {
        escaped.insert(0, '\\');
    }
    let kept = escaped.trim_end_matches(space).len();
    let mut out = escaped[..kept].to_owned();
    for c in escaped[kept..].chars() {
        out.push('\\');
        out.push(c);
    }
    out
}

fn literal(pattern: &str) -> String {
    let negation = if pattern.starts_with('!') { "!" } else { "" };
    let folder = if pattern.ends_with("/**") { "/**" } else { "" };
    let end = pattern.len() - folder.len();
    let middle = pattern.get(negation.len()..end).unwrap_or("");
    format!("{negation}{}{folder}", escape_literal(&unescape_specials(middle)))
}

fn literal_compiles(literal: &str) -> bool {
    ignore::compile_error(&spelling(literal, false)).is_none()
}

fn settle(pattern: &str, allow: bool) -> Option<String> {
    let spelled = spelling(pattern, allow);
    let negates_everything = !allow && spelled.strip_prefix('!').is_some_and(|rest| rest.chars().all(space));
    let reason = if negates_everything {
        "a negation of every path".to_owned()
    } else {
        match ignore::unusable(&spelled) {
            None => return Some(pattern.to_owned()),
            Some(reason) => reason,
        }
    };
    let negated = pattern.starts_with('!');
    let dropped = if negated { !allow } else { allow };
    let spelled_literally = literal(pattern);
    let literal_usable = !dropped && literal_compiles(&spelled_literally);
    warn_pattern(pattern, &reason, if dropped {
        "dropping it"
    } else if literal_usable {
        "matching the literal path it spells"
    } else {
        "matching everything below its root"
    });
    if dropped {
        None
    } else if literal_usable {
        Some(spelled_literally)
    } else {
        Some(format!("{}**", if negated { "!" } else { "" }))
    }
}

fn read_last(content: &str) -> bool {
    let content = content.strip_prefix("./").unwrap_or(content);
    content.starts_with('!') && {
        let tidied = tidy(content);
        ignore::unusable(&spelling(&tidied, false)).is_some() && !literal_compiles(&literal(&tidied))
    }
}

struct Matcher {
    source: &'static str,
    entries: Vec<(String, usize)>,
    by_pattern: HashMap<String, usize>,
    ignore: OnceLock<Ignore>,
}

enum Found {
    Rule(usize),
    Nothing,
    Next,
}

impl Matcher {
    fn get(&self, pattern: &str) -> Option<usize> {
        self.by_pattern.get(pattern).copied()
    }

    fn ignore(&self, allow: bool) -> &Ignore {
        self.ignore.get_or_init(|| {
            let spelled: Vec<String> = self.entries.iter().map(|(pattern, _)| spelling(pattern, allow)).collect();
            Ignore::new(spelled.iter().map(String::as_str))
        })
    }

    fn rule_for(&self, index: usize, allow: bool) -> Found {
        let Some((pattern, _)) = self.entries.get(index) else { return Found::Next };
        let matched = spelling(pattern, allow);
        let after_first = &matched[matched.chars().next().map_or(0, char::len_utf8)..];
        let named = matched.strip_suffix("[\\*]").filter(|_| {
            ![matched.clone(), format!("{matched}/**"), format!("{after_first}/**")].iter().any(|key| self.get(key).is_some())
        });
        let spelled = match named {
            Some(head) => format!("{head}\\*"),
            None => matched.clone(),
        };
        if let Some(rule) = self.get(&format!("{spelled}/**")).filter(|_| spelled.contains('/') || !allow) {
            return Found::Rule(rule);
        }
        if let Some(rule) = spelled.strip_prefix('/').and_then(|rest| self.get(&format!("{rest}/**"))) {
            return Found::Rule(rule);
        }
        match self.get(&spelled) {
            Some(rule) => Found::Rule(rule),
            None if allow => Found::Nothing,
            None => Found::Next,
        }
    }
}

struct MatcherDraft {
    source: &'static str,
    edit_scope: bool,
    entries: Vec<Option<(String, usize)>>,
    slot: HashMap<String, usize>,
}

impl MatcherDraft {
    fn add(&mut self, pattern: String, rule: usize, moves: bool) {
        if moves {
            if let Some(slot) = self.slot.remove(&pattern) {
                self.entries[slot] = None;
            }
        }
        match self.slot.entry(pattern) {
            Entry::Occupied(slot) => {
                if let Some(entry) = self.entries[*slot.get()].as_mut() {
                    entry.1 = rule;
                }
            }
            Entry::Vacant(slot) => {
                self.entries.push(Some((slot.key().clone(), rule)));
                slot.insert(self.entries.len() - 1);
            }
        }
    }

    fn finish(self) -> Matcher {
        let entries: Vec<(String, usize)> = self.entries.into_iter().flatten().collect();
        let by_pattern = entries.iter().map(|(pattern, rule)| (pattern.clone(), *rule)).collect();
        Matcher { source: self.source, entries, by_pattern, ignore: OnceLock::new() }
    }
}

struct Bucket {
    root: Option<PathBuf>,
    matchers: Vec<Matcher>,
}

struct Prepared {
    buckets: Vec<Bucket>,
    rules: Vec<usize>,
}

impl Prepared {
    fn find_index(&self, allow: bool, roots: &[&Path], candidate: &Path) -> Option<usize> {
        if !candidate.is_absolute() {
            return None;
        }
        let candidate = normalize(candidate);
        for bucket in &self.buckets {
            let own;
            let roots = match &bucket.root {
                Some(root) => {
                    own = [root.as_path()];
                    &own[..]
                }
                None => roots,
            };
            for root in roots {
                let Some(relative) = crate::platform::path_cmp::strip_root(&candidate, root).and_then(|relative| relative_text(&relative)) else { continue };
                for matcher in bucket.matchers.iter().rev() {
                    match matcher.ignore(allow).test(&relative) {
                        Err(_) => {
                            report_give_up(allow);
                            if !allow {
                                if let Some((_, rule)) = matcher.entries.iter().find(|(pattern, _)| !pattern.starts_with('!')) {
                                    return Some(*rule);
                                }
                            }
                        }
                        Ok(None) => {}
                        Ok(Some(index)) => match matcher.rule_for(index, allow) {
                            Found::Rule(rule) => return Some(rule),
                            Found::Nothing => return None,
                            Found::Next => {}
                        },
                    }
                }
            }
        }
        None
    }

    fn build(listed: &[&Rule], allow: bool) -> Prepared {
        let contents: Vec<(usize, Cow<'_, str>)> =
            listed.iter().enumerate().filter_map(|(place, rule)| content(rule).map(|content| (place, content))).collect();
        let ordered: Vec<(usize, &str)> = if allow {
            // One rule per content (the last one listed, in the first one's
            // place); unusable negations go last.
            let mut deduped: Vec<(usize, &str)> = Vec::new();
            let mut slot: HashMap<&str, usize> = HashMap::new();
            for (place, content) in &contents {
                match slot.entry(content.as_ref()) {
                    Entry::Occupied(held) => deduped[*held.get()].0 = *place,
                    Entry::Vacant(free) => {
                        free.insert(deduped.len());
                        deduped.push((*place, content.as_ref()));
                    }
                }
            }
            let (last, first): (Vec<_>, Vec<_>) = deduped.into_iter().partition(|(_, content)| read_last(content));
            first.into_iter().chain(last).collect()
        } else {
            contents.iter().map(|(place, content)| (*place, content.as_ref())).collect()
        };
        let mut rules = Vec::new();
        let mut drafts: Vec<(Option<PathBuf>, Vec<MatcherDraft>)> = Vec::new();
        for (place, content) in ordered {
            let rule = listed[place];
            let Some((root, relative)) = rooted(rule, content) else { continue };
            let tidied = tidy(&relative);
            let Some(pattern) = settle(&tidied, allow) else { continue };
            rules.push(place);
            let source = if allow { "" } else { rule.source };
            let bucket = match drafts.iter().position(|(held, _)| *held == root) {
                Some(index) => &mut drafts[index].1,
                None => {
                    drafts.push((root, Vec::new()));
                    &mut drafts.last_mut().expect("just pushed").1
                }
            };
            // A Write(!...) exception must not cancel an Edit(...) deny
            // from the same settings file (or vice versa).
            let edit_scope = !allow && rule.tool == "Edit";
            let matcher = match bucket.iter().position(|matcher| matcher.source == source && matcher.edit_scope == edit_scope) {
                Some(index) => &mut bucket[index],
                None => {
                    bucket.push(MatcherDraft { source, edit_scope, entries: Vec::new(), slot: HashMap::new() });
                    bucket.last_mut().expect("just pushed")
                }
            };
            // A restriction listed again moves to its latest place.
            let moves = !allow || (pattern == "!**" && pattern != tidied);
            matcher.add(pattern, place, moves);
        }
        let buckets = drafts
            .into_iter()
            .map(|(root, matchers)| Bucket { root, matchers: matchers.into_iter().map(MatcherDraft::finish).collect() })
            .collect();
        Prepared { buckets, rules }
    }
}

fn same_rule(left: &Rule, right: &Rule) -> bool {
    left.raw == right.raw && left.tool == right.tool && left.spec == right.spec && left.source == right.source && left.base == right.base
}

struct PreparedKey {
    allow: bool,
    home: Option<PathBuf>,
    rules: Vec<Rule>,
}

impl PreparedKey {
    fn holds(&self, allow: bool, home: &Option<PathBuf>, listed: &[&Rule]) -> bool {
        self.allow == allow
            && self.home == *home
            && self.rules.len() == listed.len()
            && self.rules.iter().zip(listed).all(|(held, rule)| same_rule(held, rule))
    }
}

const PREPARED_LIMIT: usize = 512;

type PreparedMemo = HashMap<u64, Vec<(PreparedKey, Arc<Prepared>)>>;

fn prepared(listed: &[&Rule], allow: bool) -> Arc<Prepared> {
    static MEMO: LazyLock<Mutex<PreparedMemo>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    let home = crate::platform::home_dir();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (allow, &home, listed.len()).hash(&mut hasher);
    for rule in listed {
        (&rule.raw, &rule.tool, &rule.spec, rule.source, &rule.base).hash(&mut hasher);
    }
    let hash = hasher.finish();
    let held = MEMO.lock().unwrap_or_else(|error| error.into_inner()).get(&hash).and_then(|sets| {
        sets.iter().find(|(key, _)| key.holds(allow, &home, listed)).map(|(_, set)| set.clone())
    });
    if let Some(set) = held {
        return set;
    }
    let set = Arc::new(Prepared::build(listed, allow));
    let key = PreparedKey { allow, home, rules: listed.iter().map(|rule| (*rule).clone()).collect() };
    let mut memo = MEMO.lock().unwrap_or_else(|error| error.into_inner());
    if memo.values().map(Vec::len).sum::<usize>() >= PREPARED_LIMIT {
        memo.clear();
    }
    memo.entry(hash).or_default().push((key, set.clone()));
    set
}

pub(super) struct RuleSet<'r> {
    prepared: Arc<Prepared>,
    listed: Vec<&'r Rule>,
    allow: bool,
}

impl<'r> RuleSet<'r> {
    pub(super) fn new(rules: impl IntoIterator<Item = &'r Rule>, allow: bool) -> RuleSet<'r> {
        let listed: Vec<&'r Rule> = rules.into_iter().collect();
        RuleSet { prepared: prepared(&listed, allow), listed, allow }
    }

    fn rules(&self) -> impl Iterator<Item = &'r Rule> + '_ {
        self.prepared.rules.iter().map(|place| self.listed[*place])
    }

    pub(super) fn find(&self, roots: &[&Path], candidate: &Path) -> Option<&'r Rule> {
        self.prepared.find_index(self.allow, roots, candidate).map(|place| self.listed[place])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RuleBehavior {
    Allow = 0,
    Deny = 1,
    Ask = 2,
}

// Edit(path) restricts the operation, not just the tool named Edit. Keep
// grants and bare tool names separate: neither grants a sibling tool.
fn file_rule_applies(rule: &Rule, tool: &str, restriction: bool) -> bool {
    rule.name_matches(tool) || (restriction && rule.tool == "Edit" && super::edits(tool) && !rule.denies_entire_tool("Edit"))
}

fn file_tool_slot(tool: &str) -> Option<usize> {
    match tool {
        "Read" => Some(0),
        "Write" => Some(1),
        "Edit" => Some(2),
        "MultiEdit" => Some(3),
        "NotebookEdit" => Some(4),
        _ => None,
    }
}

struct CachedToolSet {
    source: Vec<Rule>,
    uses_home: bool,
    home: Option<PathBuf>,
    direct_indices: Vec<usize>,
    listed_indices: Vec<usize>,
    prepared: Arc<Prepared>,
}

impl CachedToolSet {
    fn build(behavior: RuleBehavior, tool: &str, rules: &[Rule]) -> Self {
        let allow = behavior == RuleBehavior::Allow;
        let mut direct_indices = Vec::new();
        let mut listed_indices = Vec::new();
        let mut listed: Vec<&Rule> = Vec::new();
        let mut uses_home = false;
        for (idx, rule) in rules.iter().enumerate() {
            if allow {
                if rule.spec.is_none() && rule.name_matches(tool) {
                    if direct_indices.is_empty() {
                        direct_indices.push(idx);
                    }
                }
            } else {
                let whole = rule.spec.is_none()
                    && ((rule.tool.contains('*') && tool_glob_matches(&rule.tool, tool)) || rule.name_matches(tool));
                let param = rule.tool == tool
                    && rule.spec.as_deref().and_then(param_rule).is_some_and(|(key, _)| rule_content_field(tool) != Some(key));
                if whole || param {
                    direct_indices.push(idx);
                }
            }
            if file_rule_applies(rule, tool, !allow) {
                if let Some(raw) = content(rule) {
                    if raw.starts_with("~/") || (cfg!(windows) && raw.starts_with("~\\")) {
                        uses_home = true;
                    }
                }
                listed_indices.push(idx);
                listed.push(rule);
            }
        }
        let home = uses_home.then(crate::platform::home_dir).flatten();
        let prepared = prepared(&listed, allow);
        Self { source: rules.to_vec(), uses_home, home, direct_indices, listed_indices, prepared }
    }

    fn matches_source(&self, rules: &[Rule]) -> bool {
        self.source.len() == rules.len()
            && self.source.iter().zip(rules).all(|(held, rule)| same_rule(held, rule))
            && (!self.uses_home || self.home == crate::platform::home_dir())
    }

    fn find<'a>(&self, rules: &'a [Rule], allow: bool, roots: &[&Path], candidate: &Path) -> Option<&'a Rule> {
        self.prepared.find_index(allow, roots, candidate).map(|place| &rules[self.listed_indices[place]])
    }
}

pub(super) struct PolicyRuleCache {
    slots: parking_lot::Mutex<[Option<Arc<CachedToolSet>>; 15]>,
    #[cfg(test)]
    pub(super) builds: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) invalidations: std::sync::atomic::AtomicUsize,
}

impl PolicyRuleCache {
    pub(super) fn new() -> Self {
        Self {
            slots: parking_lot::Mutex::new([const { None }; 15]),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            invalidations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(super) fn invalidate(&self) {
        let mut slots = self.slots.lock();
        for slot in slots.iter_mut() {
            *slot = None;
        }
        #[cfg(test)]
        self.invalidations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn get_or_build(&self, behavior: RuleBehavior, tool: &str, rules: &[Rule]) -> Option<Arc<CachedToolSet>> {
        let slot_idx = (behavior as usize) * 5 + file_tool_slot(tool)?;
        if let Some(hit) = self.slots.lock()[slot_idx].as_ref().filter(|held| held.matches_source(rules)) {
            return Some(Arc::clone(hit));
        }
        let built = Arc::new(CachedToolSet::build(behavior, tool, rules));
        #[cfg(test)]
        self.builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.slots.lock()[slot_idx] = Some(Arc::clone(&built));
        Some(built)
    }
}

fn relative_text(relative: &Path) -> Option<String> {
    let mut text = String::new();
    for component in relative.components() {
        let Component::Normal(part) = component else { return None };
        if !text.is_empty() {
            text.push('/');
        }
        text.push_str(&part.to_string_lossy());
    }
    (!text.is_empty()).then_some(text)
}

fn literal_path(spec: &str) -> PathBuf {
    if let Some(relative) = spec.strip_prefix("~/") {
        if let Some(home) = crate::platform::home_dir() {
            return home.join(relative);
        }
    }
    PathBuf::from(spec.strip_prefix('/').filter(|rest| rest.starts_with('/')).unwrap_or(spec))
}

pub(super) fn rule_matches(rule: &Rule, candidate: &str, allow: bool) -> bool {
    let candidate = match candidate.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with('/')) {
        Some(rest) => match crate::platform::home_dir() {
            Some(home) => home.join(rest.trim_start_matches('/')),
            None => return false,
        },
        None => PathBuf::from(candidate),
    };
    let base = rule.base.clone().or_else(|| std::env::current_dir().ok());
    let roots: Vec<&Path> = base.as_deref().into_iter().collect();
    RuleSet::new([rule], allow).find(&roots, &candidate).is_some()
}

pub(super) fn matching_grant<'a>(rules: &'a [Rule], tool: &str, input: &Value, cwd: &Path, root: &Path) -> Option<&'a Rule> {
    let raw = if is_file_tool(tool) { edit_target(input).filter(|raw| !raw.is_empty()) } else { None };
    let Some(raw) = raw else { return rules.iter().find(|rule| rule.matches_allow(tool, input)) };
    if let Some(rule) = rules.iter().find(|rule| rule.spec.is_none() && rule.name_matches(tool)) {
        return Some(rule);
    }
    let base = crate::session::start_folder::as_root(cwd, root);
    RuleSet::new(rules.iter().filter(|rule| rule.name_matches(tool)), true).find(&[base.as_path()], &resolve(cwd, raw))
}

pub(super) fn matching_grant_cached<'a>(
    cache: &PolicyRuleCache, rules: &'a [Rule], tool: &str, input: &Value, cwd: &Path, root: &Path,
) -> Option<&'a Rule> {
    let raw = if is_file_tool(tool) { edit_target(input).filter(|raw| !raw.is_empty()) } else { None };
    let Some(raw) = raw else { return rules.iter().find(|rule| rule.matches_allow(tool, input)) };
    let Some(set) = cache.get_or_build(RuleBehavior::Allow, tool, rules) else {
        return matching_grant(rules, tool, input, cwd, root);
    };
    if let Some(&idx) = set.direct_indices.first() {
        return Some(&rules[idx]);
    }
    let base = crate::session::start_folder::as_root(cwd, root);
    set.find(rules, true, &[base.as_path()], &resolve(cwd, raw))
}

pub(super) struct FileRulePath<'a> {
    cwd: &'a Path,
    launch: &'a Path,
    added: &'a [PathBuf],
    raw: &'a str,
    paths: OnceCell<(PathBuf, Option<PathBuf>)>,
}

impl super::PermissionPolicy {
    // Validation checks the path the model named before inspecting the file.
    // Resolved aliases are checked separately at authorization time.
    pub(crate) fn denies_file_input(&self, cwd: &Path, tool: &str, input: &Value) -> bool {
        if self.deny.is_empty() {
            return false;
        }
        let Some(file) = FileRulePath::new(cwd, &self.root, &self.additional_dirs, tool, input) else { return false };
        let Some(set) = self.rule_cache.get_or_build(RuleBehavior::Deny, tool, &self.deny) else { return false };
        !set.prepared.rules.is_empty() && set.find(&self.deny, false, &file.roots(), &resolve(cwd, file.raw)).is_some()
    }
}

impl<'a> FileRulePath<'a> {
    pub(super) fn new(cwd: &'a Path, launch: &'a Path, added: &'a [PathBuf], tool: &str, input: &'a Value) -> Option<Self> {
        let raw = match tool {
            "Grep" | "Glob" => input.get("path")?.as_str(),
            _ if is_file_tool(tool) => edit_target(input),
            _ => None,
        }.filter(|raw| !raw.is_empty())?;
        Some(Self { cwd, launch, added, raw, paths: OnceCell::new() })
    }

    pub(super) fn named_path(&self) -> Cow<'_, Path> {
        match self.paths.get() {
            Some((spelled, _)) => Cow::Borrowed(spelled),
            None => Cow::Owned(resolve(self.cwd, self.raw)),
        }
    }

    fn paths(&self) -> &(PathBuf, Option<PathBuf>) {
        self.paths.get_or_init(|| {
            let spelled = resolve(self.cwd, self.raw);
            let resolved = fits_native_path(&spelled).then(|| restriction_target(&spelled));
            (spelled, resolved)
        })
    }

    fn roots(&self) -> Vec<&Path> {
        let cwd = (crate::session::start_folder::as_root(self.cwd, self.launch) == self.cwd).then_some(self.cwd);
        cwd.into_iter().chain([self.launch]).chain(self.added.iter().map(PathBuf::as_path)).collect()
    }

    fn matches_aliases<'r>(&self, set: &RuleSet<'r>) -> Option<&'r Rule> {
        let roots = self.roots();
        let (spelled, resolved) = self.paths();
        if spelled.as_os_str() != self.raw {
            if let Some(rule) = set.find(&roots, spelled) {
                return Some(rule);
            }
        }
        let resolved = resolved.as_ref()?;
        if resolved != spelled {
            if let Some(rule) = set.find(&roots, resolved) {
                return Some(rule);
            }
        }
        set.rules().find_map(|rule| {
            let alias = rule_alias(rule.spec.as_deref()?, resolved)?;
            set.find(&roots, &alias)
        })
    }

    fn matches_aliases_cached<'r>(&self, set: &CachedToolSet, rules: &'r [Rule]) -> Option<&'r Rule> {
        let roots = self.roots();
        let (spelled, resolved) = self.paths();
        if spelled.as_os_str() != self.raw {
            if let Some(rule) = set.find(rules, false, &roots, spelled) {
                return Some(rule);
            }
        }
        let resolved = resolved.as_ref()?;
        if resolved != spelled {
            if let Some(rule) = set.find(rules, false, &roots, resolved) {
                return Some(rule);
            }
        }
        set.prepared.rules.iter().find_map(|&place| {
            let rule = &rules[set.listed_indices[place]];
            let alias = rule_alias(rule.spec.as_deref()?, resolved)?;
            set.find(rules, false, &roots, &alias)
        })
    }
}

pub(super) fn matching_restriction<'a>(
    rules: &'a [Rule], tool: &str, input: &Value, file: Option<&FileRulePath<'_>>, deny: bool,
) -> Option<&'a Rule> {
    let matches = if deny { Rule::matches_deny } else { Rule::matches };
    let Some(file) = file else { return rules.iter().find(|rule| matches(rule, tool, input)) };
    if let Some(rule) = rules.iter().find(|rule| (rule.spec.is_none() && matches(rule, tool, input)) || rule.param_matches(tool, input)) {
        return Some(rule);
    }
    let set = RuleSet::new(rules.iter().filter(|rule| file_rule_applies(rule, tool, true)), false);
    if set.prepared.rules.is_empty() {
        return None;
    }
    set.find(&file.roots(), Path::new(file.raw)).or_else(|| file.matches_aliases(&set))
}

pub(super) fn matching_restriction_cached<'a>(
    cache: &PolicyRuleCache, rules: &'a [Rule], tool: &str, input: &Value, file: Option<&FileRulePath<'_>>, deny: bool,
) -> Option<&'a Rule> {
    let matches = if deny { Rule::matches_deny } else { Rule::matches };
    let Some(file) = file else { return rules.iter().find(|rule| matches(rule, tool, input)) };
    if matches!(tool, "Grep" | "Glob") {
        if let Some(rule) = rules.iter().find(|rule| matches(rule, tool, input)) {
            return Some(rule);
        }
        if !deny || rules.is_empty() {
            return None;
        }
        // A search of an explicitly named path is itself a read. Bare
        // tool-selection rules do not restrict other tools.
        let set = cache.get_or_build(RuleBehavior::Deny, "Read", rules)?;
        if set.prepared.rules.is_empty() {
            return None;
        }
        return set.find(rules, false, &file.roots(), Path::new(file.raw)).or_else(|| file.matches_aliases_cached(&set, rules));
    }
    let behavior = if deny { RuleBehavior::Deny } else { RuleBehavior::Ask };
    let Some(set) = cache.get_or_build(behavior, tool, rules) else {
        return matching_restriction(rules, tool, input, Some(file), deny);
    };
    for &idx in &set.direct_indices {
        let rule = &rules[idx];
        if (rule.spec.is_none() && matches(rule, tool, input)) || rule.param_matches(tool, input) {
            return Some(rule);
        }
    }
    if set.prepared.rules.is_empty() {
        return None;
    }
    set.find(rules, false, &file.roots(), Path::new(file.raw)).or_else(|| file.matches_aliases_cached(&set, rules))
}

// Canonicalizing a dangling link fails, but a redirect can still create
// its target. Resolve the parent before interpreting each relative link.
fn restriction_target(path: &Path) -> PathBuf {
    let mut target = state_guard::resolved(path);
    for _ in 0..40 {
        let Ok(next) = std::fs::read_link(&target) else { break };
        target.pop();
        target.push(next);
        target = normalize(&state_guard::resolved(&target));
    }
    target
}

fn fits_native_path(path: &Path) -> bool {
    #[cfg(unix)]
    const PATH_MAX: usize = libc::PATH_MAX as usize;
    // The longest path a Windows call takes (a `UNICODE_STRING`'s count).
    #[cfg(windows)]
    const PATH_MAX: usize = 32_767;
    path.as_os_str().len() < PATH_MAX
}

fn rule_alias(spec: &str, resolved: &Path) -> Option<PathBuf> {
    let prefix_spec = match spec.find(['*', '?', '[', '\\']) {
        Some(first) => &spec[..=spec[..first].rfind('/')?],
        None => spec,
    };
    let mut prefix = literal_path(prefix_spec);
    if !prefix.is_absolute() || !fits_native_path(&prefix) {
        return None;
    }
    let real_prefix = state_guard::resolved(&prefix);
    if real_prefix == prefix {
        return None;
    }
    let tail = resolved.strip_prefix(real_prefix).ok()?;
    // Keep the glob as written; only translate the target under its literal prefix.
    if !tail.as_os_str().is_empty() {
        prefix.push(tail);
    }
    Some(prefix)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{Decision, Mode, PermissionPolicy};
    use super::*;
    use serde_json::json;

    fn deny_policy(deny: &[&str]) -> PermissionPolicy {
        let deny: Vec<String> = deny.iter().map(|rule| rule.to_string()).collect();
        PermissionPolicy::new(Mode::Default, &["Read".into()], &deny, &[], PathBuf::from("/fixture/proj"), vec![PathBuf::from("/fixture/added")], false)
    }

    fn denied(policy: &PermissionPolicy, path: &str) -> bool {
        policy.rule_floor(Path::new("/fixture/proj"), "Read", &json!({"file_path": path})) == Some(Decision::Deny)
    }

    #[test]
    fn edit_deny_precedes_every_mode_and_file_grant_even_for_creation() {
        let cwd = Path::new("/fixture/proj");
        let home = dirs::home_dir().unwrap();
        for mode in [Mode::Default, Mode::Manual, Mode::AcceptEdits, Mode::BypassPermissions, Mode::Auto, Mode::Plan, Mode::DontAsk] {
            let mut policy = deny_policy(&["Edit(./private.txt)", "Write(!private.txt)", "Edit(//fixture/proj/abs.txt)", "Edit(~/home.txt)"]);
            policy.mode = mode;
            for tool in ["Write", "Edit", "MultiEdit", "NotebookEdit"] {
                policy.add_rule(&Decision::Allow, tool.into(), "session");
                let key = if tool == "NotebookEdit" { "notebook_path" } else { "file_path" };
                for path in ["private.txt", "./private.txt", "sub/../private.txt", "/fixture/proj/PRIVATE.txt", "/fixture/proj/abs.txt",
                             "~/home.txt", home.join("home.txt").to_str().unwrap()] {
                    let input = json!({(key): path});
                    let file = FileRulePath::new(cwd, cwd, &[], tool, &input);
                    assert!(matching_restriction(&policy.deny, tool, &input, file.as_ref(), true).is_some());
                    assert_eq!(policy.rule_floor(cwd, tool, &input), Some(Decision::Deny), "{mode:?} {tool} {path}");
                    assert!(matches!(policy.judge_at(cwd, tool, &input), super::super::Verdict::Deny(_)));
                }
                assert_eq!(policy.rule_floor(cwd, tool, &json!({(key): "public.txt"})), None);
            }
            assert_eq!(policy.rule_floor(cwd, "Read", &json!({"file_path": "private.txt"})), None);
        }
    }

    #[test]
    fn scoped_edit_asks_cover_other_file_editors_before_auto_approval() {
        let cwd = Path::new("/fixture/proj");
        let policy = PermissionPolicy::new(Mode::Auto, &[], &[], &["Edit(./private.txt)".into()], cwd.into(), vec![], true);
        for (tool, key) in [("Write", "file_path"), ("NotebookEdit", "notebook_path")] {
            let input = json!({(key): "private.txt"});
            let file = FileRulePath::new(cwd, cwd, &[], tool, &input);
            assert!(matching_restriction(&policy.ask, tool, &input, file.as_ref(), false).is_some());
            assert!(matches!(policy.judge(tool, &input), super::super::Verdict::Ask));
            assert!(matches!(policy.judge(tool, &json!({(key): "public.txt"})), super::super::Verdict::Allow(_)));
        }
    }

    #[test]
    fn edit_tool_selection_and_grants_do_not_transfer_to_write() {
        let cwd = Path::new("/fixture/proj");
        let input = json!({"file_path": "private.txt"});
        for rule in ["Edit", "Edit(*)"] {
            let mut policy = deny_policy(&[rule]);
            policy.mode = Mode::AcceptEdits;
            assert!(policy.deny[0].denies_entire_tool("Edit"));
            assert_eq!(policy.rule_floor(cwd, "Write", &input), None);
            let shell = json!({"command": "echo x > private.txt"});
            assert!(matches!(policy.judge_at(cwd, "Bash", &shell), super::super::Verdict::Deny(_)), "{rule}");
        }
        let grants = [Rule::parse("Edit(./private.txt)").resolve_cwd(cwd)];
        assert!(matching_grant(&grants, "Write", &input, cwd, cwd).is_none());
    }

    #[test]
    fn write_specific_denial_still_protects_the_file_despite_the_advisory() {
        let rules = ["Write(./x)".to_string()];
        let notices = crate::tool_list_lint::rule_advisories(&[], &[], &rules);
        assert_eq!(notices[0].line, "Permission deny rule (--disallowed-tools): Write(./x) is not matched by file permission checks — only Edit(path) rules are. Use Edit(./x) instead (Edit rules cover all file-editing tools).");
        let cwd = Path::new("/fixture/proj");
        let policy = PermissionPolicy::new(Mode::AcceptEdits, &[], &rules, &[], cwd.into(), vec![], false);
        assert_eq!(policy.rule_floor(cwd, "Write", &json!({"file_path":"x"})), Some(Decision::Deny));
    }

    #[test]
    fn edit_deny_on_a_link_also_protects_its_target() {
        let cwd = std::env::temp_dir().join(format!("deny-alias-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join("real")).unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        std::os::unix::fs::symlink("real", cwd.join("alias")).unwrap();
        let policy = PermissionPolicy::new(Mode::AcceptEdits, &[], &["Edit(./alias/**)".into()], &[], cwd.clone(), vec![], false);
        assert_eq!(policy.rule_floor(&cwd, "Write", &json!({"file_path":"real/file"})), Some(Decision::Deny));
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn read_denials_cover_explicit_search_paths_before_mode_shortcuts() {
        let cwd = Path::new("/fixture/proj");
        let mut policy = deny_policy(&["Read(./hidden/**)"]);
        policy.mode = Mode::BypassPermissions;
        for (tool, field) in [("Read", "file_path"), ("Grep", "path"), ("Glob", "path")] {
            for path in ["hidden", "./hidden/key", "/fixture/proj/HIDDEN/key"] {
                let input = json!({(field):path});
                assert_eq!(policy.rule_floor(cwd, tool, &input), Some(Decision::Deny), "{tool} {path}");
                assert!(matches!(policy.judge_at(cwd, tool, &input), super::super::Verdict::Deny(_)));
            }
        }
    }

    #[test]
    fn edit_deny_follows_links_to_missing_targets_and_shell_redirections() {
        let cwd = std::env::temp_dir().join(format!("deny-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(cwd.join("locked")).unwrap();
        let cwd = crate::platform::canonicalize(&cwd).unwrap();
        std::os::unix::fs::symlink("locked", cwd.join("dir")).unwrap();
        std::os::unix::fs::symlink("dir/private.txt", cwd.join("leaf")).unwrap();
        let mut policy = PermissionPolicy::new(Mode::AcceptEdits, &["Bash".into()], &["Edit(./locked/**)".into()], &[], cwd.clone(), vec![], false);
        for path in ["dir/private.txt", "leaf"] {
            assert_eq!(policy.rule_floor(&cwd, "Write", &json!({"file_path": path})), Some(Decision::Deny));
        }
        for command in ["echo x > locked/private.txt", "echo x >> ./locked/private.txt"] {
            let input = json!({"command":command});
            assert!(matches!(policy.judge_at(&cwd, "Bash", &input), super::super::Verdict::Deny(_)));
            assert_eq!(policy.hook_allow_floor(&cwd, "Bash", &input), Some(Decision::Deny));
        }
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn rootless_rules_match_at_any_depth_under_the_working_directories() {
        let policy = deny_policy(&["Read(secrets/**)", "Read(*.pem)", "Read(build/)"]);
        for path in [
            "/fixture/proj/secrets",
            "/fixture/proj/secrets/key",
            "/fixture/proj/a/b/secrets/key",
            "/fixture/proj/a/SECRETS/key",
            "/fixture/added/x/secrets/key",
            "/fixture/proj/deep/dir/cert.pem",
            "/fixture/proj/out/build/artifact",
        ] {
            assert!(denied(&policy, path), "{path}");
        }
        for path in [
            "/fixture/proj/secrets-copy/key",
            "/fixture/elsewhere/secrets/key",
            "/fixture/proj/cert.pem.txt",
            "/fixture/proj/out/build",
        ] {
            assert!(!denied(&policy, path), "{path}");
        }
    }

    #[test]
    fn a_rule_with_an_inner_slash_is_anchored_and_its_stars_stay_in_one_folder() {
        let policy = deny_policy(&["Read(src/*.key)", "Read(config/prod/**)"]);
        assert!(denied(&policy, "/fixture/proj/src/a.key"));
        assert!(!denied(&policy, "/fixture/proj/src/nested/a.key"));
        assert!(!denied(&policy, "/fixture/proj/lib/src/a.key"));
        assert!(denied(&policy, "/fixture/proj/config/prod"));
        assert!(denied(&policy, "/fixture/proj/config/prod/db.yml"));
        assert!(!denied(&policy, "/fixture/proj/x/config/prod/db.yml"));
    }

    #[test]
    fn rooted_rules_keep_their_root() {
        let policy = deny_policy(&["Read(//fixture/etc/**)", "Read(//fixture/logs/*.log)"]);
        assert!(denied(&policy, "/fixture/etc"));
        assert!(denied(&policy, "/fixture/etc/passwd"));
        assert!(denied(&policy, "/fixture/logs/a.log"));
        assert!(!denied(&policy, "/fixture/logs/old/a.log"));
        assert!(!denied(&policy, "/fixture/proj/fixture/etc/passwd"));
    }

    #[test]
    fn allow_rules_anchor_a_rootless_folder_pattern() {
        let rule = Rule::parse("Read(docs/**)").resolve_cwd(Path::new("/fixture/proj"));
        let input = |path: &str| json!({"file_path": path});
        assert!(rule.matches_allow("Read", &input("/fixture/proj/docs/a.md")));
        assert!(!rule.matches_allow("Read", &input("/fixture/proj/sub/docs/a.md")));
        assert!(rule.matches("Read", &input("/fixture/proj/sub/docs/a.md")));
        assert!(!rule.matches("Read", &input("/fixture/other/docs/a.md")));
    }

    #[test]
    fn braces_and_negations_are_not_patterns() {
        let policy = deny_policy(&["Read({a,b}.txt)", "Read(!keep.txt)"]);
        assert!(denied(&policy, "/fixture/proj/{a,b}.txt"));
        assert!(!denied(&policy, "/fixture/proj/a.txt"));
        assert!(!denied(&policy, "/fixture/proj/keep.txt"));
        assert!(!denied(&policy, "/fixture/proj/!keep.txt"));
    }

    #[test]
    fn a_later_negation_takes_back_an_earlier_restriction_in_order() {
        let policy = deny_policy(&["Read(*.env)", "Read(!example.env)", "Read(secrets/**)", "Read(!secrets/public.txt)"]);
        assert!(denied(&policy, "/fixture/proj/prod.env"));
        assert!(!denied(&policy, "/fixture/proj/config/example.env"));
        assert!(denied(&policy, "/fixture/proj/secrets/public.txt"));
        let reordered = deny_policy(&["Read(!example.env)", "Read(*.env)"]);
        assert!(denied(&reordered, "/fixture/proj/example.env"));
    }

    #[test]
    fn a_negation_takes_back_a_grant_under_the_working_directory() {
        let grants: Vec<Rule> = ["Edit(*.txt)", "Edit(!secret.txt)", "Edit(notes/**)"]
            .iter()
            .map(|raw| Rule::parse(raw).resolve_cwd(Path::new("/fixture/proj")))
            .collect();
        let cwd = Path::new("/fixture/proj");
        let granted = |path: &str| matching_grant(&grants, "Edit", &json!({"file_path": path}), cwd, cwd).map(|rule| rule.raw.as_str());
        assert_eq!(granted("/fixture/proj/a/readme.txt"), Some("Edit(*.txt)"));
        assert_eq!(granted("/fixture/proj/a/secret.txt"), None);
        assert_eq!(granted("notes/todo.md"), Some("Edit(notes/**)"));
        assert_eq!(granted("/fixture/other/readme.txt"), None);
    }

    #[test]
    fn case_folds_beyond_ascii_the_way_the_reference_does() {
        let policy = deny_policy(&["Read(Ünterlagen/**)", "Read(key)"]);
        assert!(denied(&policy, "/fixture/proj/a/ünterlagen/plan.md"));
        assert!(denied(&policy, "/fixture/proj/KEY"));
        assert!(!denied(&policy, "/fixture/proj/\u{212A}ey"));
    }

    #[test]
    fn an_invalid_glob_restricts_the_literal_path_and_an_invalid_grant_is_dropped() {
        let policy = deny_policy(&["Read([é-a].txt)"]);
        assert!(denied(&policy, "/fixture/proj/[é-a].txt"));
        assert!(!denied(&policy, "/fixture/proj/b.txt"));
        let grant = Rule::parse("Read([é-a].txt)").resolve_cwd(Path::new("/fixture/proj"));
        assert!(!grant.matches_allow("Read", &json!({"file_path": "/fixture/proj/[é-a].txt"})));
    }

    #[test]
    fn an_unreadable_restriction_covers_everything_below_its_root() {
        let rule = format!("Read({}x)", "*".repeat(1_000_002));
        let policy = deny_policy(&[rule.as_str()]);
        assert!(denied(&policy, "/fixture/proj/anything"));
        assert!(!denied(&policy, "/fixture/elsewhere/anything"));
    }

    #[test]
    fn a_path_below_too_many_folders_is_refused_by_the_first_restriction() {
        let policy = deny_policy(&["Read(!x)", "Read(unrelated.key)"]);
        let deep = format!("/fixture/proj/{}leaf", "d/".repeat(20_000));
        assert!(denied(&policy, &deep));
        assert!(!denied(&policy, "/fixture/proj/d/leaf"));
    }
}
