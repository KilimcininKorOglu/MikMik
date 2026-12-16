pub const GERUNDS: [&str; 187] = [
    "Accomplishing", "Actioning", "Actualizing", "Architecting", "Baking", "Beaming",
    "Beboppin'", "Befuddling", "Billowing", "Blanching", "Bloviating", "Boogieing",
    "Boondoggling", "Booping", "Bootstrapping", "Brewing", "Bunning", "Burrowing",
    "Calculating", "Caramelizing", "Cascading", "Catapulting", "Cerebrating", "Channeling",
    "Choreographing", "Churning", "Clauding", "Coalescing", "Cogitating", "Combobulating",
    "Composing", "Computing", "Concocting", "Considering", "Contemplating", "Cooking",
    "Crafting", "Creating", "Crunching", "Crystallizing", "Cultivating", "Deciphering",
    "Deliberating", "Determining", "Dilly-dallying", "Discombobulating", "Doing", "Doodling",
    "Drizzling", "Ebbing", "Effecting", "Elucidating", "Embellishing", "Enchanting",
    "Envisioning", "Fermenting", "Fiddle-faddling", "Finagling", "Flambéing",
    "Flibbertigibbeting", "Flowing", "Flummoxing", "Fluttering", "Forging", "Forming",
    "Frolicking", "Frosting", "Gallivanting", "Galloping", "Garnishing", "Generating",
    "Gesticulating", "Germinating", "Gitifying", "Grooving", "Gusting", "Harmonizing",
    "Hashing", "Hatching", "Herding", "Honking", "Hullaballooing", "Hyperspacing", "Ideating",
    "Imagining", "Improvising", "Incubating", "Inferring", "Infusing", "Ionizing",
    "Jitterbugging", "Julienning", "Kerfuffling", "Kneading", "Leavening", "Levitating",
    "Lollygagging", "Manifesting", "Marinating", "Meandering", "Metamorphosing", "Misting",
    "Moonwalking", "Moseying", "Mulling", "Mustering", "Nebulizing", "Nesting", "Newspapering",
    "Noodling", "Nucleating", "Onioning", "Orbiting", "Orchestrating", "Osmosing",
    "Perambulating", "Percolating", "Perusing", "Philosophizing", "Photosynthesizing",
    "Polishing", "Pollinating", "Pondering", "Pontificating", "Pouncing", "Precipitating",
    "Prestidigitating", "Processing", "Proofing", "Propagating", "Puttering", "Puzzling",
    "Quantumizing", "Razzle-dazzling", "Razzmatazzing", "Recombobulating", "Reticulating",
    "Roosting", "Ruminating", "Sautéing", "Scampering", "Schlepping", "Scurrying", "Seasoning",
    "Shenaniganing", "Shimmying", "Simmering", "Skedaddling", "Sketching", "Slithering",
    "Smooshing", "Sock-hopping", "Spelunking", "Spinning", "Sprouting", "Stewing",
    "Sublimating", "Swirling", "Swooping", "Symbioting", "Synthesizing", "Tempering",
    "Thinking", "Thundering", "Tinkering", "Tomfoolering", "Topsy-turvying", "Transfiguring",
    "Transmogrifying", "Transmuting", "Twisting", "Undulating", "Unfurling", "Unraveling",
    "Vibing", "Waddling", "Wandering", "Warping", "Whatchamacalliting", "Whirlpooling",
    "Whirring", "Whisking", "Wibbling", "Working", "Wrangling", "Zesting", "Zigzagging",
];

const PAST: &[(&str, &'static str)] = &[
    ("begin", "began"), ("bind", "bound"), ("bring", "brought"), ("build", "built"),
    ("buy", "bought"), ("catch", "caught"), ("choose", "chose"), ("come", "came"),
    ("cut", "cut"), ("debug", "debugged"), ("dig", "dug"), ("do", "did"), ("draw", "drew"),
    ("feed", "fed"), ("feel", "felt"), ("fight", "fought"), ("find", "found"), ("fly", "flew"),
    ("forget", "forgot"), ("freeze", "froze"), ("get", "got"), ("give", "gave"), ("go", "went"),
    ("have", "had"), ("hide", "hid"), ("hit", "hit"), ("hold", "held"), ("input", "input"),
    ("keep", "kept"), ("know", "knew"), ("lead", "led"), ("leave", "left"), ("let", "let"),
    ("lose", "lost"), ("make", "made"), ("mean", "meant"), ("meet", "met"),
    ("override", "overrode"), ("overwrite", "overwrote"), ("pay", "paid"), ("put", "put"),
    ("quit", "quit"), ("read", "read"), ("rebuild", "rebuilt"), ("redo", "redid"),
    ("rerun", "reran"), ("reset", "reset"), ("rewrite", "rewrote"), ("run", "ran"),
    ("see", "saw"), ("seek", "sought"), ("send", "sent"), ("set", "set"), ("show", "showed"),
    ("shut", "shut"), ("sit", "sat"), ("sleep", "slept"), ("spend", "spent"), ("spin", "spun"),
    ("split", "split"), ("spread", "spread"), ("stand", "stood"), ("sweep", "swept"),
    ("sync", "synced"), ("take", "took"), ("teach", "taught"), ("tear", "tore"),
    ("tell", "told"), ("think", "thought"), ("throw", "threw"), ("understand", "understood"),
    ("undo", "undid"), ("unset", "unset"), ("win", "won"), ("unwrap", "unwrapped"),
    ("unzip", "unzipped"), ("write", "wrote"),
];

const RUNNING: &[(&str, &'static str)] = &[
    ("begin", "beginning"), ("commit", "committing"), ("control", "controlling"),
    ("debug", "debugging"), ("emit", "emitting"), ("equip", "equipping"),
    ("forget", "forgetting"), ("format", "formatting"), ("input", "inputting"),
    ("occur", "occurring"), ("omit", "omitting"), ("output", "outputting"),
    ("permit", "permitting"), ("prefer", "preferring"), ("quit", "quitting"),
    ("refer", "referring"), ("rerun", "rerunning"), ("reset", "resetting"),
    ("screenshot", "screenshotting"), ("snapshot", "snapshotting"), ("submit", "submitting"),
    ("sync", "syncing"), ("transfer", "transferring"), ("unset", "unsetting"),
    ("unwrap", "unwrapping"), ("unzip", "unzipping"),
];

const PARTICIPLES: &[&str] = &[
    "been", "broken", "chosen", "done", "drawn", "driven", "eaten", "fallen", "forgotten",
    "given", "gone", "grown", "hidden", "known", "ridden", "risen", "seen", "shown", "spoken",
    "taken", "thrown", "torn", "worn", "written",
];

const NOT_CHAINED: &[&str] = &[
    "output", "input", "lead", "feed", "spread", "set", "cut", "split", "hit", "let", "put",
    "quit", "shut", "read", "go", "make", "dig", "tear", "win", "fly", "spin", "control",
    "permit", "have", "hold", "keep", "mean", "feel", "do", "see", "know", "think",
    "understand",
];

const VERBS: &[&str] = &[
    "add", "analyze", "append", "apply", "archive", "assert", "attempt", "autofix", "await",
    "benchmark", "bisect", "call", "capture", "check", "clone", "collect", "compare",
    "compile", "compute", "confirm", "connect", "convert", "copy", "count", "create", "curl",
    "decode", "delete", "deploy", "detect", "discard", "dismiss", "display", "download",
    "dump", "edit", "emit", "enable", "encode", "ensure", "enumerate", "evaluate", "execute",
    "expand", "expect", "export", "extract", "fetch", "fill", "filter", "fix", "flush",
    "focus", "follow", "generate", "grep", "identify", "ignore", "import", "include",
    "inject", "insert", "inspect", "install", "invoke", "kill", "launch", "lint", "list",
    "load", "locate", "loop", "measure", "merge", "monitor", "move", "navigate", "normalize",
    "parse", "patch", "pick", "ping", "pipe", "poll", "post", "prepare", "preview", "print",
    "probe", "profile", "prune", "publish", "pull", "push", "queue", "rebase", "recheck",
    "record", "recover", "redirect", "reduce", "refresh", "regenerate", "reinstall",
    "relaunch", "reload", "remove", "rename", "render", "reopen", "repeat", "replay", "reply",
    "report", "request", "resolve", "restart", "restore", "retry", "revert", "save", "scan",
    "screenshot", "scroll", "search", "select", "serialize", "serve", "settle", "skip",
    "snapshot", "sort", "spawn", "squash", "stage", "start", "stash", "stop", "strip",
    "summarize", "switch", "sync", "tail", "tally", "test", "toggle", "touch", "trace",
    "track", "trigger", "trim", "truncate", "try", "typecheck", "unblock", "uninstall",
    "unlink", "unmount", "unpack", "update", "upgrade", "upload", "validate", "verify",
    "visit", "wait", "walk", "warn", "wipe",
];

fn lookup(table: &[(&str, &'static str)], word: &str) -> Option<&'static str> {
    table.iter().find(|(key, _)| *key == word).map(|(_, value)| *value)
}

fn vowel(c: char) -> bool {
    matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u')
}

fn doubles_final(word: &str) -> bool {
    let tail: Vec<char> = word.chars().rev().take(3).collect();
    if tail.len() < 3 {
        return false;
    }
    let (last, mid, first) = (tail[0].to_ascii_lowercase(), tail[1], tail[2]);
    !vowel(first) && vowel(mid) && "bcdfghjklmnpqrstvz".contains(last)
        && word.chars().filter(|c| vowel(*c)).count() == 1
}

fn running_form(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if let Some(irregular) = lookup(RUNNING, &lower) {
        return irregular.to_string();
    }
    if lower.ends_with("ie") {
        return format!("{}ying", &word[..word.len() - 2]);
    }
    if lower.ends_with('e') && !lower.ends_with("ee") && !lower.ends_with("oe") && !lower.ends_with("ye")
        && lower.len() > 1
    {
        return format!("{}ing", &word[..word.len() - 1]);
    }
    if doubles_final(word) {
        let last = &word[word.len() - 1..];
        return format!("{word}{last}ing");
    }
    if lower.ends_with('c') {
        return format!("{word}king");
    }
    format!("{word}ing")
}

fn match_case(original: &str, form: String) -> String {
    if original.starts_with(|c: char| c.is_ascii_uppercase()) {
        let mut chars = form.chars();
        chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default()
    } else {
        form
    }
}

fn verb_like(word: &str) -> bool {
    let len = word.chars().count();
    if !(2..=16).contains(&len) || !word.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if word == word.to_ascii_uppercase() {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    if PARTICIPLES.contains(&lower.as_str()) || PAST.iter().any(|(key, past)| key != past && *past == lower) {
        return false;
    }
    if lookup(PAST, &lower).is_some() {
        return true;
    }
    if lower.ends_with("ing") && len > 4 {
        return false;
    }
    if lower.ends_with("ed") && !lower.ends_with("eed") && len > 3 {
        return false;
    }
    if lower.ends_with('s') && !lower.ends_with("ss") && !lower.ends_with("us") && len > 3 {
        return false;
    }
    lower.chars().any(|c| vowel(c) || c == 'y')
}

fn chainable(word: &str) -> bool {
    (VERBS.contains(&word) || PAST.iter().any(|(key, _)| *key == word) || RUNNING.iter().any(|(key, _)| *key == word))
        && !NOT_CHAINED.contains(&word)
}

const CLAUSE_STOP: &[&str] = &[
    "is", "are", "was", "were", "has", "have", "do", "does", "did", "will", "would", "should",
    "can", "could", "passes", "passed", "fails", "failed", "exists", "works", "worked",
    "succeeds", "succeeded", "stays", "remains", "looks", "runs", "ran", "not", "if",
];
const CLAUSE_STOP_MORE: &[&str] = &["when", "unless", "whether"];

fn subject_follows(rest: &str) -> bool {
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut tail = rest;
    for _ in 0..=2 {
        let trimmed = tail.trim_start();
        if trimmed.len() == tail.len() {
            return false;
        }
        let word_len = trimmed.find(|c: char| !word_char(c)).unwrap_or(trimmed.len());
        let word = &trimmed[..word_len];
        let after = &trimmed[word_len..];
        if CLAUSE_STOP.contains(&word) || CLAUSE_STOP_MORE.contains(&word) {
            return true;
        }
        // `doesn't`: the stop word plus an `n't` the `\w+` scan stops before.
        for stop in CLAUSE_STOP.iter().chain(CLAUSE_STOP_MORE) {
            if let Some(rest) = trimmed.strip_prefix(stop) {
                if let Some(rest) = rest.strip_prefix("n't").or_else(|| rest.strip_prefix("n\u{2019}t")) {
                    if !rest.starts_with(word_char) {
                        return true;
                    }
                }
            }
        }
        if word.is_empty() {
            return false;
        }
        tail = after;
    }
    false
}

fn chain(rest: &str, form: fn(&str) -> String) -> String {
    let mut out = String::with_capacity(rest.len() + 8);
    let bytes: Vec<char> = rest.chars().collect();
    let mut index = 0;
    let mut previous_word_char = false;
    while index < bytes.len() {
        let start = index;
        // A joiner is ", " (optionally with and/then words) or a free-standing
        // "and "/"then " sequence.
        let mut cursor = index;
        let mut joined = false;
        if bytes[cursor] == ',' {
            cursor += 1;
            let ws = cursor;
            while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                cursor += 1;
            }
            if cursor > ws {
                joined = true;
                loop {
                    let word: String = bytes[cursor..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
                    if (word == "and" || word == "then")
                        && bytes.get(cursor + word.len()).is_some_and(|c| c.is_whitespace())
                    {
                        cursor += word.len();
                        while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                            cursor += 1;
                        }
                    } else {
                        break;
                    }
                }
            }
        } else if !previous_word_char {
            let mut probe = cursor;
            loop {
                let word: String = bytes[probe..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
                let lower = word.to_ascii_lowercase();
                if (lower == "and" || lower == "then") && word[1..] == lower[1..]
                    && bytes.get(probe + word.len()).is_some_and(|c| c.is_whitespace())
                {
                    probe += word.len();
                    while probe < bytes.len() && bytes[probe].is_whitespace() {
                        probe += 1;
                    }
                    joined = true;
                } else {
                    break;
                }
            }
            if joined {
                cursor = probe;
            }
        }
        if joined {
            let verb: String = bytes[cursor..].iter().take_while(|c| c.is_ascii_lowercase()).collect();
            let after = cursor + verb.chars().count();
            let boundary = match bytes.get(after) {
                None => true,
                Some(c) if c.is_whitespace() || matches!(c, ',' | ';' | '!' | '?') => true,
                Some('.') => bytes.get(after + 1).is_none_or(|c| c.is_whitespace()),
                _ => false,
            };
            let tail: String = bytes[after..].iter().collect();
            if (2..=16).contains(&verb.len()) && boundary && chainable(&verb) && !subject_follows(&tail) {
                out.extend(&bytes[start..cursor]);
                out.push_str(&form(&verb));
                index = after;
                previous_word_char = true;
                continue;
            }
        }
        let c = bytes[index];
        out.push(c);
        previous_word_char = c.is_ascii_alphanumeric() || c == '_' || c == '-';
        index += 1;
    }
    out
}

fn past_form(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    if let Some(irregular) = lookup(PAST, &lower) {
        return irregular.to_string();
    }
    if lower.ends_with('e') {
        return format!("{word}d");
    }
    if lower.ends_with('y') && lower.chars().rev().nth(1).is_some_and(|c| !vowel(c)) {
        return format!("{}ied", &word[..word.len() - 1]);
    }
    if doubles_final(word) {
        let last = &word[word.len() - 1..];
        return format!("{word}{last}ed");
    }
    if lower.ends_with('c') {
        return format!("{word}ked");
    }
    if let Some(running) = lookup(RUNNING, &lower) {
        return format!("{}ed", &running[..running.len() - 3]);
    }
    format!("{word}ed")
}

pub fn done_description(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let lead = &text[..text.len() - trimmed.len()];
    let first = trimmed.split_whitespace().next()?;
    let rest = &trimmed[first.len()..];
    let prefixed = ["re", "un", "de", "pre", "co", "sub", "over", "out", "mis", "auto", "post"]
        .iter()
        .find_map(|prefix| {
            let head = first.get(..prefix.len())?;
            (head.eq_ignore_ascii_case(prefix) && first[prefix.len()..].starts_with('-'))
                .then(|| (&first[..prefix.len()], &first[prefix.len() + 1..]))
        })
        .filter(|(_, stem)| !stem.is_empty() && verb_like(stem));
    if let Some((prefix, stem)) = prefixed {
        let joined = format!("{prefix}{stem}").to_ascii_lowercase();
        let lower = stem.to_ascii_lowercase();
        let participle = |word: &str| PARTICIPLES.contains(&word) || PAST.iter().any(|(key, past)| key != past && *past == word);
        if participle(&joined) || participle(&lower) {
            return None;
        }
        let form = match lookup(PAST, &joined) {
            Some(irregular) => irregular[prefix.len()..].to_string(),
            None => past_form(stem),
        };
        return Some(format!("{lead}{prefix}-{}{}", match_case(stem, form), chain(rest, past_form)));
    }
    if !verb_like(first) {
        return None;
    }
    Some(format!("{lead}{}{}", match_case(first, past_form(first)), chain(rest, past_form)))
}

pub fn running_description(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let lead = &text[..text.len() - trimmed.len()];
    let first = trimmed.split_whitespace().next()?;
    let rest = &trimmed[first.len()..];
    let prefixed = ["re", "un", "de", "pre", "co", "sub", "over", "out", "mis", "auto", "post"]
        .iter()
        .find_map(|prefix| {
            let head = first.get(..prefix.len())?;
            (head.eq_ignore_ascii_case(prefix) && first[prefix.len()..].starts_with('-'))
                .then(|| (&first[..prefix.len()], &first[prefix.len() + 1..]))
        })
        .filter(|(_, stem)| !stem.is_empty());
    let known_stem = prefixed.map(|(_, stem)| stem).unwrap_or(first).to_ascii_lowercase();
    if !(VERBS.contains(&known_stem.as_str())
        || lookup(PAST, &known_stem).is_some()
        || lookup(RUNNING, &known_stem).is_some())
    {
        return None;
    }
    if let Some((prefix, stem)) = prefixed.filter(|(_, stem)| verb_like(stem)) {
        let joined = format!("{prefix}{stem}").to_ascii_lowercase();
        let lower = stem.to_ascii_lowercase();
        if PARTICIPLES.contains(&joined.as_str()) || PARTICIPLES.contains(&lower.as_str()) {
            return None;
        }
        let form = match lookup(RUNNING, &joined) {
            Some(irregular) => irregular[prefix.len()..].to_string(),
            None => running_form(stem),
        };
        return Some(format!("{lead}{prefix}-{}{}", match_case(stem, form), chain(rest, running_form)));
    }
    if !verb_like(first) {
        return None;
    }
    Some(format!("{lead}{}{}", match_case(first, running_form(first)), chain(rest, running_form)))
}

#[cfg(test)]
mod running_description_tests {
    use super::{done_description, running_description};

    #[test]
    fn opens_with_the_present_participle() {
        assert_eq!(running_description("Create empty file a.txt").as_deref(), Some("Creating empty file a.txt"));
        assert_eq!(running_description("Build the core package").as_deref(), Some("Building the core package"));
        assert_eq!(running_description("wait").as_deref(), Some("waiting"));
        assert_eq!(running_description("Push").as_deref(), Some("Pushing"));
        assert_eq!(running_description("Show outside file").as_deref(), Some("Showing outside file"));
        assert_eq!(running_description("Run tests").as_deref(), Some("Running tests"));
        assert_eq!(running_description("Build and test the app").as_deref(), Some("Building and testing the app"));
        assert_eq!(running_description("Quickly list files"), None);
    }

    #[test]
    fn opens_with_the_simple_past() {
        assert_eq!(done_description("Explore the codebase").as_deref(), Some("Explored the codebase"));
        assert_eq!(done_description("Run tests and fix failures").as_deref(), Some("Ran tests and fixed failures"));
        assert_eq!(done_description("Copy files").as_deref(), Some("Copied files"));
        assert_eq!(done_description("Debug the parser").as_deref(), Some("Debugged the parser"));
        assert_eq!(done_description("re-run the suite").as_deref(), Some("re-ran the suite"));
        assert_eq!(done_description("Investigating flakes"), None);
    }
}
