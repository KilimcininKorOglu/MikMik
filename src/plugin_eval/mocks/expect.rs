use serde_json::{Map, Value};

use super::js;

const DIALECT: &str = "expect: /regex/ guards use a small dialect \u{2014} literals, \".\", escapes, character classes, and quantifiers (* + ? {m,n}) on single atoms, with optional ^ and $; no groups \"(\u{2026})\", alternation \"|\", backreferences, or lookaround. Use a list of literals, a type name, or several simpler guards instead";
const SUBJECT_SEARCH: f64 = 8192.0;
const BUDGET: f64 = 5e7;
pub(crate) const MAX_GUARDS: usize = 32;
const TYPE_NAMES: [&str; 6] = ["string", "number", "bool", "boolean", "object", "array"];

pub(crate) fn dialect(source: &str) -> Result<usize, String> {
    let chars: Vec<char> = source.chars().collect();
    let (mut unbounded, mut bounded, mut atoms) = (0u32, 1f64, 0f64);
    let (mut anchored, mut atom, mut quantified) = (false, false, false);
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if matches!(ch, '(' | ')' | '|') {
            return Err(DIALECT.into());
        }
        if ch == '^' {
            if index != 0 {
                return Err(DIALECT.into());
            }
            anchored = true;
            atom = false;
            quantified = false;
            index += 1;
            continue;
        }
        if ch == '$' {
            if index != chars.len() - 1 {
                return Err(DIALECT.into());
            }
            index += 1;
            continue;
        }
        let mut range: Option<(f64, f64)> = None;
        match ch {
            '*' => range = Some((0.0, f64::INFINITY)),
            '+' => range = Some((1.0, f64::INFINITY)),
            '?' => {
                if quantified {
                    quantified = false;
                    index += 1;
                    continue;
                }
                range = Some((0.0, 1.0));
            }
            '{' => {
                let rest: String = chars[index..].iter().collect();
                if let Some(found) = QUANTIFIER.captures(&rest) {
                    let low: f64 = found[1].parse().unwrap_or(f64::INFINITY);
                    let high = match found.get(2) {
                        None => low,
                        Some(text) if text.as_str().is_empty() => f64::INFINITY,
                        Some(text) => text.as_str().parse().unwrap_or(f64::INFINITY),
                    };
                    if high < low {
                        return Err(format!("quantifier {} has max < min", &found[0]));
                    }
                    range = Some((low, high));
                    index += found[0].chars().count() - 1;
                }
            }
            _ => {}
        }
        if let Some((low, high)) = range {
            if !atom {
                return Err("a quantifier must follow a single character, escape, or class".into());
            }
            atoms += if high.is_infinite() { low } else { high } - 1.0;
            if high.is_infinite() {
                unbounded += 1;
            } else {
                bounded *= high - low + 1.0;
            }
            atom = false;
            quantified = true;
            index += 1;
            continue;
        }
        quantified = false;
        if ch == '\\' {
            let Some(&next) = chars.get(index + 1) else {
                return Err("pattern ends with a lone backslash".into());
            };
            if ('1'..='9').contains(&next) || next == 'k' {
                return Err(DIALECT.into());
            }
            atom = next != 'b' && next != 'B';
            if atom {
                atoms += 1.0;
            }
            index += 2;
            continue;
        }
        if ch == '[' {
            index += 1;
            while index < chars.len() && chars[index] != ']' {
                if chars[index] == '\\' {
                    index += 1;
                }
                index += 1;
            }
            if index >= chars.len() {
                return Err("unterminated character class".into());
            }
            atom = true;
            atoms += 1.0;
            index += 1;
            continue;
        }
        atom = true;
        atoms += 1.0;
        index += 1;
    }
    if bounded > BUDGET {
        return Err("too many optional/bounded repeats for an expect: guard".into());
    }
    let cost = |length: f64| {
        let mut product = 1.0;
        for step in 1..=unbounded {
            product = product * (length + step as f64) / step as f64;
        }
        (if anchored { 1.0 } else { length.max(1.0) }) * product * bounded * (length + atoms)
    };
    let (mut low, mut high) = (0f64, SUBJECT_SEARCH);
    while low < high {
        let middle = ((low + high) / 2.0).ceil();
        if cost(middle) <= BUDGET {
            low = middle;
        } else {
            high = middle - 1.0;
        }
    }
    if low < 16.0 {
        return Err("this combination of repeats leaves no useful subject length under the matching budget \u{2014} use fewer quantifiers".into());
    }
    Ok(low as usize)
}

static QUANTIFIER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^\{(\d+)(?:,(\d*))?\}").unwrap());

pub(crate) struct Guard {
    pub(crate) body: String,
    pub(crate) flags: String,
}

pub(crate) fn guard_parts(text: &str) -> Option<Guard> {
    let rest = text.strip_prefix('/')?;
    let end = rest.rfind('/')?;
    let (body, flags) = (&rest[..end], &rest[end + 1..]);
    if body.is_empty() || !flags.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    Some(Guard { body: body.to_string(), flags: flags.to_string() })
}

pub(crate) fn compile(guard: &Guard) -> Result<regex::Regex, String> {
    let mut seen = String::new();
    for flag in guard.flags.chars() {
        if !"dgimsuvy".contains(flag) || seen.contains(flag) || (flag == 'u' && seen.contains('v')) || (flag == 'v' && seen.contains('u')) {
            return Err("Invalid flags supplied to RegExp constructor.".into());
        }
        seen.push(flag);
    }
    let syntax = |reason: &str| format!("Invalid regular expression: {reason}");
    let dot_all = guard.flags.contains('s');
    let chars: Vec<char> = guard.body.chars().collect();
    let mut out = String::new();
    if guard.flags.contains('i') {
        out.push_str("(?i)");
    }
    let (mut depth, mut grouped) = (0usize, false);
    // Whether the previous token may take a quantifier, and whether it was
    // itself a quantifier (a following `?` makes it lazy).
    let (mut repeatable, mut after_quantifier) = (false, false);
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '\\' => {
                let Some(&next) = chars.get(index + 1) else { return Err(syntax("\\ at end of pattern")) };
                out.push_str(&escape(next, &chars, &mut index, false));
                repeatable = !matches!(next, 'b' | 'B');
                after_quantifier = false;
                continue;
            }
            '[' => {
                let mut class = String::from("[");
                index += 1;
                if chars.get(index) == Some(&'^') {
                    class.push('^');
                    index += 1;
                }
                let start = class.len();
                let mut previous: Option<char> = None;
                loop {
                    let Some(&item) = chars.get(index) else { return Err(syntax("missing terminating ] for character class")) };
                    if item == ']' {
                        break;
                    }
                    if item == '\\' {
                        let Some(&next) = chars.get(index + 1) else { return Err(syntax("\\ at end of pattern")) };
                        class.push_str(&escape(next, &chars, &mut index, true));
                        previous = single_escape(next);
                        continue;
                    }
                    if item == '-' && previous.is_some() && chars.get(index + 1).is_some_and(|next| *next != ']') {
                        let low = previous.unwrap_or_default();
                        let high = match chars[index + 1] {
                            '\\' => chars.get(index + 2).and_then(|c| single_escape(*c)),
                            other => Some(other),
                        };
                        if high.is_some_and(|high| high < low) {
                            return Err(syntax("range out of order in character class"));
                        }
                        class.push('-');
                        previous = None;
                        index += 1;
                        continue;
                    }
                    class.push_str(&class_literal(item));
                    previous = Some(item);
                    index += 1;
                }
                if class.len() == start {
                    out.push_str(if class.ends_with('^') { "(?s:.)" } else { "[a&&b]" });
                } else {
                    class.push(']');
                    out.push_str(&class);
                }
                repeatable = true;
            }
            '(' => {
                // Groups compile in JavaScript; the dialect check refuses them
                // before any guard runs, so only their balance matters here.
                depth += 1;
                grouped = true;
                if chars.get(index + 1) == Some(&'?') {
                    index += 1;
                    if chars.get(index + 1) == Some(&'<') && !matches!(chars.get(index + 2), Some('=' | '!')) {
                        while index < chars.len() && chars[index] != '>' {
                            index += 1;
                        }
                    } else {
                        index += 1;
                    }
                }
                repeatable = false;
                after_quantifier = false;
                index += 1;
                continue;
            }
            ')' => {
                if depth == 0 {
                    return Err(syntax("unmatched parentheses"));
                }
                depth -= 1;
                repeatable = true;
            }
            '|' => repeatable = false,
            '*' | '+' | '?' => {
                if ch == '?' && after_quantifier {
                    out.push('?');
                    after_quantifier = false;
                    index += 1;
                    continue;
                }
                if !repeatable {
                    return Err(syntax("nothing to repeat"));
                }
                out.push(ch);
                repeatable = false;
                after_quantifier = true;
                index += 1;
                continue;
            }
            '{' => {
                let rest: String = chars[index..].iter().collect();
                if let Some(found) = QUANTIFIER.captures(&rest) {
                    let low: f64 = found[1].parse().unwrap_or(f64::INFINITY);
                    let high = found.get(2).map(|text| if text.as_str().is_empty() { f64::INFINITY } else { text.as_str().parse().unwrap_or(f64::INFINITY) });
                    if high.is_some_and(|high| high < low) {
                        return Err(syntax("numbers out of order in {} quantifier"));
                    }
                    if !repeatable {
                        return Err(syntax("nothing to repeat"));
                    }
                    out.push_str(&found[0]);
                    repeatable = false;
                    after_quantifier = true;
                    index += found[0].chars().count();
                    continue;
                }
                out.push_str("\\{");
                repeatable = true;
            }
            '.' => {
                out.push_str(if dot_all { "(?s:.)" } else { "[^\\n\\r\\u{2028}\\u{2029}]" });
                repeatable = true;
            }
            '^' => {
                out.push_str("\\A");
                repeatable = false;
            }
            '$' => {
                out.push_str("\\z");
                repeatable = false;
            }
            other => {
                out.push_str(&regex::escape(&other.to_string()));
                repeatable = true;
            }
        }
        after_quantifier = false;
        index += 1;
    }
    if depth > 0 {
        return Err(syntax("missing )"));
    }
    if grouped {
        // Never run: `dialect` refuses every grouped guard first.
        return regex::Regex::new("[a&&b]").map_err(|_| syntax("regular expression too large"));
    }
    regex::Regex::new(&out).map_err(|_| syntax("regular expression too large"))
}

fn class_literal(ch: char) -> String {
    match ch {
        '[' | ']' | '\\' | '&' | '-' | '~' | '^' => format!("\\{ch}"),
        other => other.to_string(),
    }
}

fn single_escape(next: char) -> Option<char> {
    match next {
        'd' | 'D' | 'w' | 'W' | 's' | 'S' => None,
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\u{b}'),
        'f' => Some('\u{c}'),
        '0' => Some('\0'),
        'b' => Some('\u{8}'),
        other => Some(other),
    }
}

const JS_SPACE: &str = "\\t\\n\\x0B\\x0C\\r \\u{a0}\\u{1680}\\u{2000}-\\u{200a}\\u{2028}\\u{2029}\\u{202f}\\u{205f}\\u{3000}\\u{feff}";

fn escape(next: char, chars: &[char], index: &mut usize, in_class: bool) -> String {
    *index += 2;
    let hex = |count: usize, index: &mut usize| -> Option<char> {
        let digits: String = chars.get(*index..*index + count)?.iter().collect();
        if digits.len() != count || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *index += count;
        char::from_u32(u32::from_str_radix(&digits, 16).ok()?)
    };
    let literal = |ch: char| if in_class { class_literal(ch) } else { regex::escape(&ch.to_string()) };
    match next {
        'd' => "[0-9]".into(),
        'D' => "[^0-9]".into(),
        'w' => "[0-9A-Za-z_]".into(),
        'W' => "[^0-9A-Za-z_]".into(),
        's' => format!("[{JS_SPACE}]"),
        'S' => format!("[^{JS_SPACE}]"),
        'b' if !in_class => "(?-u:\\b)".into(),
        'B' if !in_class => "(?-u:\\B)".into(),
        'b' => literal('\u{8}'),
        'x' => match hex(2, index) {
            Some(ch) => literal(ch),
            None => literal('x'),
        },
        'u' => match hex(4, index) {
            Some(ch) => literal(ch),
            None => literal('u'),
        },
        'c' => match chars.get(*index).filter(|c| c.is_ascii_alphabetic()) {
            Some(letter) => {
                *index += 1;
                literal(char::from((*letter as u8) % 32))
            }
            None => format!("{}{}", literal('\\'), literal('c')),
        },
        other => literal(single_escape(other).unwrap_or(other)),
    }
}

fn kind(value: Option<&Value>) -> &'static str {
    match value {
        Some(Value::Array(_)) => "array",
        None | Some(Value::Null) => "missing",
        Some(Value::Bool(_)) => "bool",
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Object(_)) => "object",
    }
}

fn shown(value: Option<&Value>) -> String {
    let Some(value) = value else { return "(missing)".into() };
    let text = js::stringify(value);
    if js::units(&text) > 80 { format!("{}...", js::cut(&text, 77)) } else { text }
}

fn equals(value: Option<&Value>, literal: &str) -> bool {
    match value {
        Some(Value::String(text)) => text == literal,
        Some(value @ (Value::Number(_) | Value::Bool(_))) => js::string_of(value) == literal,
        _ => false,
    }
}

pub(crate) fn check(input: &Value, expect: &Map<String, Value>) -> Option<String> {
    check_at(input, expect, "")
}

fn check_at(root: &Value, expect: &Map<String, Value>, prefix: &str) -> Option<String> {
    for (key, wanted) in expect {
        let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
        let actual = js::lookup(root, &path);
        if let Some(problem) = check_one(actual, wanted, &path, root) {
            return Some(problem);
        }
    }
    None
}

fn check_one(actual: Option<&Value>, wanted: &Value, path: &str, root: &Value) -> Option<String> {
    match wanted {
        Value::Array(options) => {
            let literals: Vec<String> = options.iter().map(js::string_of).collect();
            if literals.iter().any(|literal| equals(actual, literal)) {
                None
            } else {
                Some(format!("{path} = {} is not one of [{}]", shown(actual), literals.join(", ")))
            }
        }
        Value::Object(nested) => check_at(root, nested, path),
        other => {
            let wanted = js::string_of(other);
            if let Some(guard) = guard_parts(&wanted) {
                let subject = match actual {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(value @ (Value::Number(_) | Value::Bool(_))) => Some(js::string_of(value)),
                    _ => None,
                };
                let limit = match dialect(&guard.body) {
                    Ok(limit) => limit,
                    Err(problem) => return Some(format!("{path}: {wanted} is not a usable guard ({problem})")),
                };
                if let Some(subject) = &subject {
                    let length = js::units(subject);
                    if length > limit {
                        return Some(format!("{path} is {length} characters, more than this /regex/ guard checks ({limit})"));
                    }
                }
                let matched = subject.is_some_and(|subject| compile(&guard).is_ok_and(|regex| regex.is_match(&subject)));
                return if matched { None } else { Some(format!("{path} = {} does not match {wanted}", shown(actual))) };
            }
            if TYPE_NAMES.contains(&wanted.as_str()) {
                let expected = if wanted == "boolean" { "bool" } else { wanted.as_str() };
                return if kind(actual) == expected { None } else { Some(format!("{path} = {} is not a {wanted}", shown(actual))) };
            }
            if equals(actual, &wanted) { None } else { Some(format!("{path} = {} is not \"{wanted}\"", shown(actual))) }
        }
    }
}

fn count(expect: &Map<String, Value>) -> usize {
    let mut total = 0;
    for value in expect.values() {
        total += match value {
            Value::Object(nested) => count(nested),
            _ => 1,
        };
        if total > MAX_GUARDS {
            break;
        }
    }
    total
}

pub(crate) fn validate(expect: &Map<String, Value>) -> Vec<String> {
    validate_at(expect, "")
}

fn validate_at(expect: &Map<String, Value>, prefix: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if prefix.is_empty() {
        let total = count(expect);
        if total > MAX_GUARDS {
            problems.push(format!("expect: {total} guards is more than the {MAX_GUARDS} one responder may carry \u{2014} every call checks each of them; keep the ones that catch a wrong call"));
            return problems;
        }
    }
    for (key, value) in expect {
        let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
        match value {
            Value::Array(items) => {
                if items.is_empty() {
                    problems.push(format!("expect.{path}: an empty list of allowed values can never be satisfied \u{2014} list at least one"));
                }
            }
            Value::Object(nested) => problems.extend(validate_at(nested, &path)),
            other => {
                let text = js::string_of(other);
                if !looks_like_regex(&text) {
                    continue;
                }
                let Some(guard) = guard_parts(&text) else { continue };
                match compile(&guard) {
                    Err(error) => problems.push(format!("expect.{path}: invalid regular expression {text} ({error}) \u{2014} a value written /like this/ is read as a regex; for a literal that starts and ends with a slash, write a one-element list: [\"{text}\"]")),
                    Ok(_) => {
                        if !guard.flags.chars().all(|flag| flag == 'i' || flag == 's') {
                            problems.push(format!("expect.{path}: {text} \u{2014} only the i and s flags are supported in expect: guards"));
                        } else if let Err(problem) = dialect(&guard.body) {
                            problems.push(format!("expect.{path}: {text} \u{2014} {problem}"));
                        }
                    }
                }
            }
        }
    }
    problems
}

fn looks_like_regex(text: &str) -> bool {
    text.strip_prefix('/').and_then(|rest| rest.rfind('/').map(|end| &rest[end + 1..])).is_some_and(|flags| flags.bytes().all(|b| b.is_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn guards_check_literals_lists_types_and_nested_paths() {
        let input = json!({"repo": "acme/web", "limit": 5, "opts": {"draft": false}, "tags": ["a"]});
        assert_eq!(check(&input, &map(json!({"repo": "acme/web", "limit": "5"}))), None);
        assert_eq!(check(&input, &map(json!({"repo": "acme/api"}))).unwrap(), "repo = \"acme/web\" is not \"acme/api\"");
        assert_eq!(check(&input, &map(json!({"limit": ["1", "2"]}))).unwrap(), "limit = 5 is not one of [1, 2]");
        assert_eq!(check(&input, &map(json!({"opts": {"draft": "true"}}))).unwrap(), "opts.draft = false is not \"true\"");
        assert_eq!(check(&input, &map(json!({"tags": "array", "opts": "object", "missing": "string"}))).unwrap(), "missing = (missing) is not a string");
        assert_eq!(check(&input, &map(json!({"opts.draft": "boolean"}))), None);
    }

    #[test]
    fn regex_guards_match_with_their_budget() {
        let input = json!({"repo": "acme/web", "n": 12});
        assert_eq!(check(&input, &map(json!({"repo": "/^acme\\/[a-z]+$/"}))), None);
        assert_eq!(check(&input, &map(json!({"repo": "/^ACME/i"}))), None);
        assert_eq!(check(&input, &map(json!({"n": "/^\\d+$/"}))), None);
        assert_eq!(check(&input, &map(json!({"repo": "/^x/"}))).unwrap(), "repo = \"acme/web\" does not match /^x/");
        let long = json!({"repo": "a".repeat(9000)});
        let problem = check(&long, &map(json!({"repo": "/a*b*c*d*/"}))).unwrap();
        assert!(problem.starts_with("repo is 9000 characters, more than this /regex/ guard checks ("), "{problem}");
    }

    #[test]
    fn validation_names_the_first_bad_guard() {
        assert_eq!(validate(&map(json!({"a": []}))), ["expect.a: an empty list of allowed values can never be satisfied \u{2014} list at least one"]);
        assert_eq!(validate(&map(json!({"a": "/x/g"}))), ["expect.a: /x/g \u{2014} only the i and s flags are supported in expect: guards"]);
        assert_eq!(validate(&map(json!({"a": "/(x)/"})))[0], format!("expect.a: /(x)/ \u{2014} {DIALECT}"));
        assert!(validate(&map(json!({"a": "/[x/"})))[0].starts_with("expect.a: invalid regular expression /[x/ (Invalid regular expression: missing terminating ] for character class)"));
        assert_eq!(validate(&map(json!({"a": "/x{3,1}/"})))[0], "expect.a: invalid regular expression /x{3,1}/ (Invalid regular expression: numbers out of order in {} quantifier) \u{2014} a value written /like this/ is read as a regex; for a literal that starts and ends with a slash, write a one-element list: [\"/x{3,1}/\"]");
        let many: Map<String, Value> = (0..33).map(|i| (format!("k{i}"), json!("v"))).collect();
        assert_eq!(validate(&many), ["expect: 33 guards is more than the 32 one responder may carry \u{2014} every call checks each of them; keep the ones that catch a wrong call"]);
        assert_eq!(dialect("^abc$").unwrap(), 8192);
        assert_eq!(dialect("a{2,3}b?").unwrap(), 3533);
        assert_eq!(dialect("+").unwrap_err(), "a quantifier must follow a single character, escape, or class");
    }
}
