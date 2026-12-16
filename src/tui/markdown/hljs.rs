mod data;
mod grammar;
mod run;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::LazyLock;

use data::{flag, get, Contained, ModeKey, SubLang, DATA};
use grammar::{raw, Grammar, PLAIN};
use run::{Child, Frame, Read, Runner, Tree};

pub(super) enum Fail {
    Illegal,
    Bound,
    Limit,
    Error,
}

impl From<String> for Fail {
    fn from(_: String) -> Fail {
        Fail::Error
    }
}

pub(super) struct Budget(Cell<f64>);

impl Budget {
    fn spend(&self, work: f64) -> Result<(), Fail> {
        let left = self.0.get() - work;
        self.0.set(left);
        if left < 0.0 {
            return Err(Fail::Bound);
        }
        Ok(())
    }
}

pub(super) fn is_js_space(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

const LONG: usize = 256;
const SQUARES: f64 = 16_000_000.0;
const LONGEST: usize = 50_000;
const SHORTER: [(&str, usize); 6] = [("asciidoc", 16_000), ("gcode", 20_000), ("http", 8_000), ("nestedtext", 8_000), ("sas", 20_000), ("wren", 20_000)];
const ANY_GRAMMAR: usize = 8_000;
const QUADRATIC: [&str; 125] = [
    "abnf", "accesslog", "ada", "angelscript", "applescript", "arcade", "arduino", "asciidoc", "aspectj", "autohotkey", "awk", "bash",
    "brainfuck", "c", "cal", "clojure", "clojure-repl", "coffeescript", "cos", "cpp", "crmsh", "crystal", "csharp", "css", "dart",
    "delphi", "django", "dns", "dockerfile", "dos", "dsconfig", "dts", "dust", "elixir", "erb", "erlang", "excel", "fsharp", "gams",
    "gauss", "gcode", "go", "graphql", "groovy", "haml", "handlebars", "haskell", "http", "ini", "java", "javascript", "jboss-cli",
    "julia", "julia-repl", "kotlin", "latex", "leaf", "less", "livecodeserver", "livescript", "llvm", "markdown", "matlab", "mipsasm",
    "mojolicious", "monkey", "moonscript", "nestedtext", "nginx", "nim", "nix", "node-repl", "nsis", "objectivec", "ocaml", "parser3",
    "perl", "pgsql", "php", "php-template", "pony", "powershell", "processing", "profile", "properties", "protobuf", "puppet", "python",
    "python-repl", "qml", "r", "reasonml", "roboconf", "routeros", "ruby", "rust", "sas", "scala", "scheme", "scilab", "scss", "shell",
    "smali", "smalltalk", "sml", "stan", "stata", "stylus", "swift", "tap", "tcl", "tp", "twig", "typescript", "vbnet", "vbscript",
    "vbscript-html", "verilog", "wren", "x86asm", "xl", "xml", "xquery", "yaml", "zephir",
];
const BASE_WORK: f64 = 4096.0;
const UNIT_WORK: f64 = 24.0;
const GUESS_WORK: f64 = 3.0;
const MOST_GUESSES: f64 = 64.0;

fn limited_ids() -> impl Iterator<Item = &'static str> {
    SHORTER.iter().map(|(id, _)| *id).chain(QUADRATIC.iter().copied().filter(|id| !SHORTER.iter().any(|(shorter, _)| shorter == id)))
}

fn quadratic(text: &[u16], chars: Option<&str>) -> f64 {
    if text.len() <= LONG {
        return 0.0;
    }
    let mut work = 0.0;
    let mut at = 0;
    while at < text.len() {
        let start = at;
        if is_js_space(text[at]) {
            while at < text.len() && is_js_space(text[at]) {
                at += 1;
            }
        } else {
            while at < text.len() && text[at] != u16::from(b'\n') {
                at += 1;
            }
        }
        let run = &text[start..at];
        if run.len() > LONG {
            let weight = match chars {
                None => run.len() as f64,
                Some(chars) => char::decode_utf16(run.iter().copied()).filter(|c| c.as_ref().is_ok_and(|c| chars.contains(*c))).count() as f64,
            };
            work += weight * run.len() as f64;
        }
    }
    work
}

static SCRIPT_OR_STYLE: LazyLock<regress::Regex> = LazyLock::new(|| regress::Regex::with_flags(r"<(?:script|style)(?=\s|>)", "iu").expect("pattern"));

fn quadratic_work(text: &[u16], language: &str) -> f64 {
    if !QUADRATIC.contains(&language) || text.len() <= LONG {
        return 0.0;
    }
    let chars = (language == "markdown" && SCRIPT_OR_STYLE.find_from_utf16(text, 0).next().is_none()).then_some("[`~<");
    quadratic(text, chars)
}

fn fits_any(text: &[u16]) -> bool {
    text.len() <= ANY_GRAMMAR && quadratic(text, None) <= SQUARES
}

fn fits(text: &[u16], language: &str) -> bool {
    let longest = SHORTER.iter().find(|(id, _)| *id == language).map_or(LONGEST, |(_, most)| *most);
    text.len() <= longest && quadratic_work(text, language) <= SQUARES
}

const STORAGE: [&str; 16] = [
    "const", "let", "var", "function", "class", "type", "interface", "enum", "namespace", "module", "def", "fn", "func", "struct",
    "trait", "impl",
];

pub(crate) type Pieces = Rc<Vec<(Option<String>, String)>>;

struct LineCache {
    entries: HashMap<String, (u64, Pieces)>,
    order: BTreeMap<u64, String>,
    size: usize,
    stamp: u64,
}

const CACHED_LINES: usize = 4096;
const CACHED_SIZE: usize = CACHED_LINES * 32;

impl LineCache {
    fn new() -> LineCache {
        LineCache { entries: HashMap::new(), order: BTreeMap::new(), size: 0, stamp: 0 }
    }

    fn get(&mut self, key: &str) -> Option<Pieces> {
        self.stamp += 1;
        let stamp = self.stamp;
        let (old, pieces) = self.entries.get_mut(key)?;
        let pieces = pieces.clone();
        self.order.remove(old);
        *old = stamp;
        self.order.insert(stamp, key.to_string());
        Some(pieces)
    }

    fn insert(&mut self, key: String, pieces: Pieces) {
        self.stamp += 1;
        if let Some((old, previous)) = self.entries.remove(&key) {
            self.order.remove(&old);
            self.size -= previous.len() + 1;
        }
        self.size += pieces.len() + 1;
        self.order.insert(self.stamp, key.clone());
        self.entries.insert(key, (self.stamp, pieces));
        while self.entries.len() > CACHED_LINES || self.size > CACHED_SIZE {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some((_, pieces)) = self.entries.remove(&oldest) {
                self.size -= pieces.len() + 1;
            }
        }
    }
}

pub(super) struct Highlighter {
    languages: RefCell<Vec<(String, ModeKey)>>,
    aliases: RefCell<Vec<(String, String)>>,
    grammars: RefCell<HashMap<ModeKey, Rc<Grammar>>>,
    tried: RefCell<HashSet<ModeKey>>,
    broken: RefCell<HashSet<ModeKey>>,
    budget: Budget,
    loaded: RefCell<HashSet<String>>,
    deps_ensured: RefCell<HashSet<ModeKey>>,
    guesses: RefCell<(usize, HashMap<ModeKey, f64>)>,
    cache: RefCell<LineCache>,
}

thread_local! {
    static HIGHLIGHTER: Highlighter = Highlighter::new();
}

fn with<R>(read: impl FnOnce(&Highlighter) -> R) -> R {
    HIGHLIGHTER.with(read)
}

fn lookup<'a>(list: &'a [(String, impl Clone)], key: &str) -> Option<usize> {
    list.iter().position(|(name, _)| name == key)
}

fn sub_languages(root: ModeKey) -> Vec<String> {
    fn visit(key: ModeKey, seen: &mut HashSet<ModeKey>, names: &mut Vec<String>) {
        if !seen.insert(key) {
            return;
        }
        let mode = raw(key);
        let mut add = |name: &String| {
            if !names.contains(name) {
                names.push(name.clone());
            }
        };
        match get(&mode.sub_language) {
            Some(SubLang::Str(name)) => add(name),
            Some(SubLang::List(list)) => list.iter().for_each(add),
            _ => {}
        }
        for entry in get(&mode.contains).into_iter().flatten() {
            match entry {
                Contained::Mode(inner) => visit(*inner, seen, names),
                Contained::List(items) => {
                    for item in items {
                        if let Contained::Mode(inner) = item {
                            visit(*inner, seen, names);
                        }
                    }
                }
                Contained::SelfRef => {}
            }
        }
        if let Some(&starts) = get(&mode.starts) {
            visit(starts, seen, names);
        }
        for &variant in get(&mode.variants).into_iter().flatten() {
            visit(variant, seen, names);
        }
    }
    let mut names = Vec::new();
    visit(root, &mut HashSet::new(), &mut names);
    names
}

impl Highlighter {
    fn new() -> Highlighter {
        let highlighter = Highlighter {
            languages: RefCell::new(Vec::new()),
            aliases: RefCell::new(Vec::new()),
            grammars: RefCell::new(HashMap::new()),
            tried: RefCell::new(HashSet::new()),
            broken: RefCell::new(HashSet::new()),
            budget: Budget(Cell::new(f64::INFINITY)),
            loaded: RefCell::new(HashSet::new()),
            deps_ensured: RefCell::new(HashSet::new()),
            guesses: RefCell::new((0, HashMap::new())),
            cache: RefCell::new(LineCache::new()),
        };
        for id in &DATA.core {
            if highlighter.get_language(id).is_none() {
                highlighter.register(id);
            }
        }
        highlighter
    }

    fn register(&self, id: &str) {
        let Some(&root) = DATA.languages.get(id) else { return };
        {
            let mut languages = self.languages.borrow_mut();
            match lookup(&languages, id) {
                Some(at) => languages[at].1 = root,
                None => languages.push((id.to_string(), root)),
            }
        }
        let mut aliases = self.aliases.borrow_mut();
        for alias in get(&raw(root).aliases).into_iter().flatten() {
            let alias = alias.to_lowercase();
            match lookup(&aliases, &alias) {
                Some(at) => aliases[at].1 = id.to_string(),
                None => aliases.push((alias, id.to_string())),
            }
        }
    }

    fn get_language(&self, name: &str) -> Option<ModeKey> {
        let name = name.to_lowercase();
        let languages = self.languages.borrow();
        if let Some(at) = lookup(&languages, &name) {
            return Some(languages[at].1);
        }
        let aliases = self.aliases.borrow();
        let target = lookup(&aliases, &name).map_or(name.as_str(), |at| aliases[at].1.as_str());
        lookup(&languages, target).map(|at| languages[at].1)
    }

    fn language_by_id(&self, id: &str) -> Option<ModeKey> {
        let languages = self.languages.borrow();
        lookup(&languages, id).map(|at| languages[at].1)
    }

    fn ensure_language(&self, name: &str) -> Option<String> {
        let name = name.to_lowercase();
        if let Some(id) = resolve_id(&name) {
            if !self.loaded.borrow().contains(&id) {
                if !DATA.languages.contains_key(&id) {
                    return None;
                }
                self.register(&id);
                self.loaded.borrow_mut().insert(id.clone());
                for dep in DATA.deps.get(&id).into_iter().flatten() {
                    self.ensure_language(dep);
                }
            }
            return Some(id);
        }
        let root = self.get_language(&name)?;
        if self.deps_ensured.borrow_mut().insert(root) {
            for dep in sub_languages(root) {
                if dep != name {
                    self.ensure_language(&dep);
                }
            }
        }
        Some(name)
    }

    fn grammar_of(&self, language: ModeKey) -> Result<Rc<Grammar>, Fail> {
        if let Some(grammar) = self.grammars.borrow().get(&language) {
            return Ok(grammar.clone());
        }
        let grammar = Rc::new(Grammar::new(language)?);
        self.grammars.borrow_mut().insert(language, grammar.clone());
        Ok(grammar)
    }

    fn limited_language(&self, language: &str) -> String {
        let mut known: Vec<(ModeKey, &'static str)> = Vec::new();
        for id in limited_ids() {
            if let Some(root) = self.get_language(id) {
                match known.iter_mut().find(|(key, _)| *key == root) {
                    Some(entry) => entry.1 = id,
                    None => known.push((root, id)),
                }
            }
        }
        let mut seen = HashSet::new();
        let mut stack: Vec<Option<ModeKey>> = if limited_ids().any(|id| id == language) { Vec::new() } else { vec![self.get_language(language)] };
        let mut found = language.to_string();
        while let Some(key) = stack.pop() {
            let Some(key) = key else { continue };
            if seen.contains(&key) {
                continue;
            }
            let mode = raw(key);
            let limited = match get(&mode.sub_language) {
                Some(SubLang::List(list)) if list.is_empty() => {
                    known.iter().map(|(_, id)| *id).find(|id| *id != "markdown").or_else(|| known.first().map(|(_, id)| *id))
                }
                _ => known.iter().find(|(root, _)| *root == key).map(|(_, id)| *id),
            };
            if let Some(limited) = limited {
                if limited != "markdown" {
                    return limited.to_string();
                }
                found = limited.to_string();
            }
            seen.insert(key);
            if limited.is_none() {
                match get(&mode.sub_language) {
                    Some(SubLang::Str(name)) => stack.push(self.get_language(name)),
                    Some(SubLang::List(list)) => stack.extend(list.iter().map(|name| self.get_language(name))),
                    _ => {}
                }
                for entry in get(&mode.contains).into_iter().flatten() {
                    match entry {
                        Contained::Mode(inner) => stack.push(Some(*inner)),
                        Contained::List(items) => stack.extend(items.iter().map(|item| match item {
                            Contained::Mode(inner) => Some(*inner),
                            _ => None,
                        })),
                        Contained::SelfRef => stack.push(None),
                    }
                }
                stack.extend(get(&mode.variants).into_iter().flatten().map(|&variant| Some(variant)));
                stack.push(get(&mode.starts).copied());
            }
        }
        found
    }

    fn guesses(&self, root: ModeKey) -> f64 {
        let mut most: f64 = 0.0;
        let mut seen = HashSet::new();
        let mut stack = vec![Some(root)];
        while let Some(key) = stack.pop() {
            let Some(key) = key else { continue };
            if !seen.insert(key) {
                continue;
            }
            let mode = raw(key);
            let sub = get(&mode.sub_language);
            if let Some(SubLang::List(list)) = sub {
                most = most.max(if list.is_empty() { f64::INFINITY } else { list.len() as f64 });
            }
            match sub {
                Some(SubLang::Str(name)) => stack.push(self.get_language(name)),
                Some(SubLang::List(list)) => stack.extend(list.iter().map(|name| self.get_language(name))),
                _ => {}
            }
            for entry in get(&mode.contains).into_iter().flatten() {
                match entry {
                    Contained::Mode(inner) => stack.push(Some(*inner)),
                    Contained::List(items) => stack.extend(items.iter().map(|item| match item {
                        Contained::Mode(inner) => Some(*inner),
                        _ => None,
                    })),
                    Contained::SelfRef => {}
                }
            }
            stack.extend(get(&mode.variants).into_iter().flatten().map(|&variant| Some(variant)));
            stack.push(get(&mode.starts).copied());
        }
        most
    }

    fn allowance(&self, language: &str, units: usize) -> f64 {
        let count = self.languages.borrow().len();
        let guesses = match self.get_language(language) {
            None => 0.0,
            Some(root) => {
                let mut cache = self.guesses.borrow_mut();
                if cache.0 != count {
                    *cache = (count, HashMap::new());
                }
                let most = match cache.1.get(&root) {
                    Some(&most) => most,
                    None => {
                        let most = self.guesses(root);
                        cache.1.insert(root, most);
                        most
                    }
                };
                most.min(count as f64).min(MOST_GUESSES)
            }
        };
        BASE_WORK + units as f64 * (UNIT_WORK + GUESS_WORK * guesses)
    }

    fn highlight(&self, code: &[u16], language: &str) -> Result<Tree, Fail> {
        self.highlight_counted(code, language).0
    }

    fn highlight_counted(&self, code: &[u16], language: &str) -> (Result<Tree, Fail>, f64) {
        if !fits_any(code) && !fits(code, &self.limited_language(language)) {
            return (Err(Fail::Limit), 0.0);
        }
        let allowance = self.allowance(language, code.len());
        self.budget.0.set(allowance);
        let read = self.get_language(language).ok_or(Fail::Error).and_then(|root| self.read(code, Some(language), root, true, false, None));
        let left = self.budget.0.get();
        self.budget.0.set(f64::INFINITY);
        match read {
            Ok(_) if left < 0.0 => (Err(Fail::Bound), allowance),
            Ok(read) => (Ok(read.tree), allowance - left),
            Err(error) => (Err(error), allowance),
        }
    }

    fn read(&self, code: &[u16], language: Option<&str>, root: ModeKey, ignore_illegals: bool, nested: bool, frame: Option<Rc<Frame>>) -> Result<Read, Fail> {
        let first = self.tried.borrow_mut().insert(root);
        let mut grammar = self.grammar_of(PLAIN)?;
        let mut failed = self.broken.borrow().contains(&root);
        if !failed {
            match self.grammar_of(root) {
                Ok(built) => grammar = built,
                Err(error) => {
                    self.broken.borrow_mut().insert(root);
                    if first && nested {
                        return Err(error);
                    }
                    failed = true;
                }
            }
        }
        let tree = Tree::new(&self.budget)?;
        let mut runner = Runner::new(self, language.map(str::to_string), code, tree, grammar.clone(), frame);
        if failed || grammar.is_plain {
            runner.tree.add(code, &self.budget)?;
            return Ok(runner.into_read());
        }
        if let Err(error) = runner.run(ignore_illegals) {
            if grammar.is_broken.get() && !self.broken.borrow().contains(&root) {
                self.broken.borrow_mut().insert(root);
                if nested {
                    return Err(error);
                }
            }
            runner.relevance = 0.0;
            runner.tree.keep_text(code);
        }
        Ok(runner.into_read())
    }

    fn read_sub(&self, code: &[u16], sub: &SubLang, frame: Option<Rc<Frame>>) -> Result<Option<Read>, Fail> {
        match sub {
            SubLang::List(list) => {
                let mut reads = self.guess(code, if list.is_empty() { None } else { Some(list) }, true)?;
                Ok(Some(reads.remove(0)))
            }
            SubLang::Str(name) => match self.language_by_id(name) {
                Some(root) => Ok(Some(self.read(code, Some(name), root, true, true, frame)?)),
                None => Ok(None),
            },
            SubLang::Null => Ok(None),
        }
    }

    fn guess(&self, code: &[u16], among: Option<&[String]>, nested: bool) -> Result<Vec<Read>, Fail> {
        let names: Vec<String> = match among {
            Some(list) => list.to_vec(),
            None => self.languages.borrow().iter().map(|(name, _)| name.clone()).collect(),
        };
        let mut reads = vec![self.read(code, None, PLAIN, true, nested, None)?];
        for name in names {
            if let Some(root) = self.get_language(&name) {
                if !flag(&raw(root).disable_autodetect) {
                    reads.push(self.read(code, Some(&name), root, false, nested, None)?);
                }
            }
        }
        let widens = |wide: &Read, narrow: &Read| {
            narrow.language.is_some()
                && self.get_language(wide.language.as_deref().unwrap_or("")).is_some_and(|root| get(&raw(root).superset_of) == narrow.language.as_ref())
        };
        let order = |before: &Read, after: &Read| {
            let difference = after.relevance - before.relevance;
            if difference != 0.0 && !difference.is_nan() {
                difference
            } else if widens(before, after) {
                1.0
            } else if widens(after, before) {
                -1.0
            } else {
                0.0
            }
        };
        for at in 1..reads.len() {
            let mut place = at;
            while place > 0 && order(&reads[place - 1], &reads[place]) > 0.0 {
                reads.swap(place - 1, place);
                place -= 1;
            }
        }
        Ok(reads)
    }

    fn line_pieces(&self, language: &str, text: &str) -> Option<Vec<(Option<String>, String)>> {
        let code: Vec<u16> = text.encode_utf16().collect();
        let tree = self.highlight(&code, language).ok()?;
        let mut flat = Vec::new();
        flatten(&tree, 0, None, &mut flat);
        let (scopes, texts): (Vec<_>, Vec<_>) = flat.into_iter().unzip();
        let texts = regroup(texts);
        Some(
            scopes
                .into_iter()
                .zip(texts)
                .filter(|(_, text)| !text.is_empty())
                .map(|(scope, text)| (scope, String::from_utf16_lossy(&text)))
                .collect(),
        )
    }

    fn detect(&self, path: &str, first_line: Option<&str>) -> Option<String> {
        let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let stem = base.split('.').next().unwrap_or("");
        let extension = match base.rfind('.') {
            Some(at) if at > 0 => &base[at + 1..],
            _ => "",
        };
        let named = |name: &str| match name {
            "Dockerfile" => Some("dockerfile"),
            "Makefile" => Some("makefile"),
            "Rakefile" | "Gemfile" => Some("ruby"),
            "CMakeLists" => Some("cmake"),
            _ => None,
        };
        if let Some(language) = named(base).or_else(|| named(stem)) {
            if let Some(id) = self.ensure_language(language) {
                return Some(id);
            }
        }
        if !extension.is_empty() {
            if let Some(id) = self.ensure_language(extension) {
                return Some(id);
            }
        }
        let line = first_line?;
        let line = line.strip_prefix('\u{feff}').unwrap_or(line);
        if line.starts_with("#!") {
            let interpreter = if line.contains("bash") || line.contains("/sh") {
                Some("bash")
            } else if line.contains("python") {
                Some("python")
            } else if line.contains("node") {
                Some("javascript")
            } else if line.contains("ruby") {
                Some("ruby")
            } else if line.contains("perl") {
                Some("perl")
            } else {
                None
            };
            if let Some(interpreter) = interpreter {
                return self.ensure_language(interpreter);
            }
        }
        if line.starts_with("<?php") {
            return self.ensure_language("php");
        }
        if line.starts_with("<?xml") {
            return self.ensure_language("xml");
        }
        None
    }
}

fn flatten(tree: &Tree, node: usize, inherited: Option<&str>, out: &mut Vec<(Option<String>, Vec<u16>)>) {
    let scope = tree.nodes[node].scope.as_deref().or(inherited);
    for child in &tree.nodes[node].children {
        match child {
            Child::Text(text) => {
                let declares = scope == Some("keyword") && STORAGE.contains(&js_trim(text).as_str());
                out.push((if declares { Some("_storage".to_string()) } else { scope.map(str::to_string) }, text.clone()));
            }
            Child::Node(id) => flatten(tree, *id, scope, out),
        }
    }
}

fn js_trim(text: &[u16]) -> String {
    let is_space = |unit: &&u16| is_js_space(**unit);
    let start = text.iter().take_while(is_space).count();
    let end = text.len() - text[start..].iter().rev().take_while(is_space).count();
    String::from_utf16_lossy(&text[start..end])
}

fn simple(unit: u16) -> bool {
    let unit = u32::from(unit);
    unit < 768
        || (19968..=40959).contains(&unit)
        || (12353..=12438).contains(&unit)
        || (12443..=12543).contains(&unit)
        || (12288..=12329).contains(&unit)
        || (44032..=55203).contains(&unit)
        || (65281..=65437).contains(&unit)
        || (931..=1154).contains(&unit)
        || (910..=929).contains(&unit)
        || (1162..=1327).contains(&unit)
        || (7680..=7935).contains(&unit)
        || (8208..=8231).contains(&unit)
        || (8592..=8703).contains(&unit)
        || (9472..=9727).contains(&unit)
}

fn surely_between(text: &[u16], at: usize) -> bool {
    if at == 0 || at >= text.len() {
        return true;
    }
    let (before, after) = (text[at - 1], text[at]);
    if before < 32 || after < 32 {
        return before != 13 || after != 10;
    }
    simple(before) && simple(after)
}

fn regroup(pieces: Vec<Vec<u16>>) -> Vec<Vec<u16>> {
    if pieces.len() < 2 {
        return pieces;
    }
    let joined: Vec<u16> = pieces.concat();
    let mut end = 0;
    if pieces.iter().all(|piece| {
        end += piece.len();
        surely_between(&joined, end)
    }) {
        return pieces;
    }
    let text = String::from_utf16_lossy(&joined);
    let mut out = Vec::with_capacity(pieces.len());
    let mut current = Vec::new();
    let mut piece = 0;
    let mut piece_end = pieces[0].len();
    let mut at = 0;
    for grapheme in bun_width::graphemes::graphemes(&text) {
        while at >= piece_end && piece < pieces.len() - 1 {
            out.push(std::mem::take(&mut current));
            piece += 1;
            piece_end += pieces[piece].len();
        }
        let units: Vec<u16> = grapheme.encode_utf16().collect();
        at += units.len();
        current.extend(units);
    }
    out.push(current);
    while out.len() < pieces.len() {
        out.push(Vec::new());
    }
    out
}

pub(crate) struct FileLines {
    language: Option<String>,
    limited: Option<String>,
    squares: f64,
}

impl FileLines {
    pub(crate) fn new(path: &str, first_line: Option<&str>) -> FileLines {
        FileLines { language: with(|highlighter| highlighter.detect(path, first_line)), limited: None, squares: 0.0 }
    }

    pub(crate) fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    pub(crate) fn line(&mut self, line: &str) -> Option<Pieces> {
        let language = self.language.clone()?;
        let text = format!("{line}\n");
        let code: Vec<u16> = text.encode_utf16().collect();
        with(|highlighter| {
            if code.len() > LONG && self.limited.is_none() {
                self.limited = Some(highlighter.limited_language(&language));
            }
            let work = quadratic_work(&code, self.limited.as_deref().unwrap_or(&language));
            self.squares += work;
            if work > 0.0 && self.squares > SQUARES {
                return None;
            }
            let key = format!("0\0{language}\0{text}");
            if let Some(pieces) = highlighter.cache.borrow_mut().get(&key) {
                return Some(pieces);
            }
            let Some(pieces) = highlighter.line_pieces(&language, &text) else {
                self.language = None;
                return None;
            };
            let pieces = Rc::new(pieces);
            if code.len() <= LONG {
                highlighter.cache.borrow_mut().insert(key, pieces.clone());
            }
            Some(pieces)
        })
    }
}

pub(crate) enum Block {
    Text(String),
    Scope(Option<String>, Vec<Block>),
}

pub(crate) fn resolve_id(name: &str) -> Option<String> {
    let name = name.to_lowercase();
    if DATA.ids.contains(&name) {
        return Some(name);
    }
    DATA.aliases.get(&name).cloned()
}

pub(crate) fn supports(name: &str) -> bool {
    with(|highlighter| highlighter.ensure_language(name).is_some())
}

pub(crate) fn highlight_block(code: &str, language: &str, work: &mut f64) -> Option<Vec<Block>> {
    with(|highlighter| {
        let id = highlighter.ensure_language(language)?;
        let units: Vec<u16> = code.encode_utf16().collect();
        let (tree, spent) = highlighter.highlight_counted(&units, &id);
        *work -= spent;
        let tree = tree.ok()?;
        fn leaves(tree: &Tree, node: usize, out: &mut Vec<Vec<u16>>) {
            for child in &tree.nodes[node].children {
                match child {
                    Child::Text(text) => out.push(text.clone()),
                    Child::Node(id) => leaves(tree, *id, out),
                }
            }
        }
        fn build(tree: &Tree, node: usize, texts: &mut std::vec::IntoIter<Vec<u16>>) -> Vec<Block> {
            tree.nodes[node]
                .children
                .iter()
                .map(|child| match child {
                    Child::Text(_) => Block::Text(String::from_utf16_lossy(&texts.next().unwrap_or_default())),
                    Child::Node(id) => Block::Scope(tree.nodes[*id].scope.clone(), build(tree, *id, texts)),
                })
                .collect()
        }
        let mut texts = Vec::new();
        leaves(&tree, 0, &mut texts);
        Some(build(&tree, 0, &mut regroup(texts).into_iter()))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Default,
    Rgb(u8, u8, u8),
    Ansi(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    Dark,
    DarkAdded256,
    Light,
    Ansi { light: bool },
}

impl Scheme {
    fn foreground(self) -> Tone {
        match self {
            Scheme::Dark | Scheme::DarkAdded256 | Scheme::Light => Tone::Default,
            Scheme::Ansi { light } => Tone::Ansi(if light { 0 } else { 7 }),
        }
    }

    fn table(self, scope: &str) -> Option<Tone> {
        use Tone::{Ansi, Default, Rgb};
        match self {
            Scheme::DarkAdded256 => Some(match scope {
                "keyword" | "operator" => Ansi(218),
                "literal" | "number" | "symbol" => Ansi(183),
                "params" => Ansi(215),
                "comment" | "meta" => Ansi(250),
                _ => return Scheme::Dark.table(scope),
            }),
            Scheme::Dark => Some(match scope {
                "keyword" | "operator" => Rgb(249, 38, 114),
                "_storage" => Rgb(102, 217, 239),
                "built_in" | "type" | "title" | "title.function" | "title.class" | "title.class.inherited" | "attr" | "attribute" => {
                    Rgb(166, 226, 46)
                }
                "literal" | "number" | "symbol" => Rgb(190, 132, 255),
                "string" | "regexp" => Rgb(230, 219, 116),
                "params" => Rgb(253, 151, 31),
                "comment" | "meta" => Rgb(117, 113, 94),
                "variable" | "variable.language" | "property" | "punctuation" | "subst" => Default,
                _ => return None,
            }),
            Scheme::Light => Some(match scope {
                "keyword" | "_storage" | "operator" => Rgb(167, 29, 93),
                "built_in" | "type" | "literal" | "number" | "params" | "attr" | "attribute" | "variable" | "variable.language" | "property"
                | "symbol" => Rgb(0, 134, 179),
                "string" | "regexp" => Rgb(24, 54, 145),
                "title" | "title.function" => Rgb(121, 93, 163),
                "comment" | "meta" => Rgb(150, 152, 150),
                "title.class" | "title.class.inherited" | "punctuation" | "subst" => Default,
                _ => return None,
            }),
            Scheme::Ansi { .. } => Some(match scope {
                "keyword" => Ansi(13),
                "_storage" | "built_in" | "type" => Ansi(14),
                "literal" | "number" => Ansi(12),
                "string" => Ansi(10),
                "title" | "title.function" | "title.class" => Ansi(11),
                "comment" | "meta" => Ansi(8),
                _ => return None,
            }),
        }
    }

    pub(crate) fn tone(self, scope: Option<&str>) -> Tone {
        let Some(scope) = scope.filter(|scope| !scope.is_empty()) else { return self.foreground() };
        let head = scope.split('.').next().unwrap_or(scope);
        self.table(scope).or_else(|| self.table(head)).unwrap_or_else(|| self.foreground())
    }
}
