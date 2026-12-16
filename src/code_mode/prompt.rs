use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

const BASH_ASYNC: &str = include_str!("prompt_assets/core.bash.async.d.ts");
const BASH_SYNC: &str = include_str!("prompt_assets/core.bash.sync.d.ts");
const POWERSHELL_ASYNC: &str = include_str!("prompt_assets/core.powershell.async.d.ts");
const POWERSHELL_SYNC: &str = include_str!("prompt_assets/core.powershell.sync.d.ts");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    #[default]
    Bash,
    PowerShell,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDecl {
    pub name: String,
    #[serde(default)]
    pub schema: Option<Value>,
    #[serde(default)]
    pub doc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptInputs {
    pub code_mode: bool,
    pub engine_active: bool,
    pub shell: Shell,
    pub mcp_throws: bool,
    pub repl_in_tools: bool,
    pub async_gate: bool,
    pub long_lane: bool,
    pub poll_tool_present: bool,
    pub json_events: bool,
    pub background_tasks_disabled: bool,
    pub background_deadline: bool,
    pub background_default_ms: u64,
    pub background_max_ms: u64,
    pub tool_aliases: BTreeMap<String, String>,
    pub escape_partial: bool,
    pub cost_form: bool,
    pub tools: Vec<ToolDecl>,
    pub unavailable_globals: Vec<String>,
    pub output_types: bool,
    pub fl_note: bool,
    pub webfetch_ccr_proxy: bool,
    pub webfetch_cache_ttl_ms: u64,
    pub trailing_section: String,
    pub agent: bool,
    pub u8_flag: bool,
}

impl Default for PromptInputs {
    fn default() -> Self {
        Self {
            code_mode: true,
            engine_active: true,
            shell: Shell::Bash,
            mcp_throws: false,
            repl_in_tools: true,
            async_gate: false,
            long_lane: false,
            poll_tool_present: false,
            json_events: false,
            background_tasks_disabled: false,
            background_deadline: false,
            background_default_ms: 600_000,
            background_max_ms: 7_200_000,
            tool_aliases: BTreeMap::new(),
            escape_partial: false,
            cost_form: false,
            tools: Vec::new(),
            unavailable_globals: Vec::new(),
            output_types: false,
            fl_note: false,
            webfetch_ccr_proxy: false,
            webfetch_cache_ttl_ms: 900_000,
            trailing_section: String::new(),
            agent: false,
            u8_flag: false,
        }
    }
}

const DEFAULT_SCRIPT_MS: u64 = 600_000;
const LONG_SCRIPT_MS: u64 = 7_200_000;
const OUTPUT_PART_CHARS: &str = "30,000"; // NIt() = 30000, shown with toLocaleString("en-US")
const ASYNC_WAIT_SECONDS: u64 = 30; // Math.round(p2n() / 1000) and Math.round(cps() / 1000)

pub(super) fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

fn is_js_ws_unit(u: u16) -> bool {
    char::from_u32(u as u32).is_some_and(is_js_ws)
}

fn trim_end_js(s: &str) -> &str {
    s.trim_end_matches(is_js_ws)
}

pub(super) fn squeeze_units(units: &[u16]) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut in_ws = false;
    for &u in units {
        if is_js_ws_unit(u) {
            if !in_ws {
                out.push(b' ' as u16);
            }
            in_ws = true;
        } else {
            out.push(u);
            in_ws = false;
        }
    }
    let start = out.iter().position(|&u| !is_js_ws_unit(u)).unwrap_or(out.len());
    let end = out.iter().rposition(|&u| !is_js_ws_unit(u)).map_or(start, |p| p + 1);
    out[start..end].to_vec()
}

fn units_replace_all(units: &[u16], from: &str, to: &str) -> Vec<u16> {
    let from: Vec<u16> = from.encode_utf16().collect();
    let to: Vec<u16> = to.encode_utf16().collect();
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        if units[i..].starts_with(&from) {
            out.extend_from_slice(&to);
            i += from.len();
        } else {
            out.push(units[i]);
            i += 1;
        }
    }
    out
}

pub(super) fn string_from_units(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

pub(super) fn truncate_units(units: &[u16], n: usize) -> Vec<u16> {
    if units.len() <= n {
        return units.to_vec();
    }
    let cut = &units[..n];
    match cut.last() {
        Some(&last) if (0xd800..=0xdbff).contains(&last) => cut[..n - 1].to_vec(),
        _ => cut.to_vec(),
    }
}

fn squeeze_comment_text(s: &str) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    string_from_units(&squeeze_units(&units)).replace("*/", "* /")
}

pub(super) fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn js_number(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return if x.is_nan() { "NaN".into() } else if x > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let e = n - 1;
        let sign_e = if e < 0 { "-" } else { "+" };
        if k == 1 {
            format!("{digits}e{sign_e}{}", e.abs())
        } else {
            format!("{}.{}e{sign_e}{}", &digits[..1], &digits[1..], e.abs())
        }
    };
    format!("{sign}{body}")
}

fn json_number(n: &serde_json::Number) -> String {
    js_number(n.as_f64().unwrap_or(f64::NAN))
}

pub(super) fn literal_text(v: &Value) -> String {
    match v {
        Value::String(s) => json_string(s),
        Value::Number(n) => json_number(n),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        _ => "unknown".into(),
    }
}

fn js_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => json_number(n),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::Array(a) => a
            .iter()
            .map(|e| if e.is_null() { String::new() } else { js_to_string(e) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub(super) fn js_keys(m: &Map<String, Value>) -> Vec<&String> {
    fn index(k: &str) -> Option<u32> {
        if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        k.parse::<u64>().ok().filter(|v| *v < u32::MAX as u64).map(|v| v as u32)
    }
    let mut indexed: Vec<(u32, &String)> = Vec::new();
    let mut named: Vec<&String> = Vec::new();
    for k in m.keys() {
        match index(k) {
            Some(i) => indexed.push((i, k)),
            None => named.push(k),
        }
    }
    indexed.sort_by_key(|(i, _)| *i);
    indexed.into_iter().map(|(_, k)| k).chain(named).collect()
}

pub(super) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn dedupe(list: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    list.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

pub(super) const DOC_CHARS: usize = 120;
const MAX_SCHEMAS: i64 = 1000;
const MAX_REF_CHARS: usize = 300;
const MAX_PROPERTY_DEPTH: usize = 3;
const MAX_TYPE_DEPTH: usize = 32;
const KEPT_KEYS: [&str; 11] = [
    "description", "properties", "prefixItems", "items", "type", "anyOf", "oneOf", "allOf", "const", "enum", "required",
];
const SCHEMA_KEYS: [&str; 9] = ["type", "properties", "items", "anyOf", "oneOf", "allOf", "const", "enum", "$ref"];

fn is_object(v: &Value) -> bool {
    v.is_object()
}

fn is_schema_like(v: &Value) -> bool {
    v.as_object().is_some_and(|m| SCHEMA_KEYS.iter().any(|k| m.contains_key(*k)))
}

struct Walk<'a> {
    defs: &'a Map<String, Value>,
    definitions: &'a Map<String, Value>,
    doc_chars: usize,
    facts: bool,
    left: i64,
    chars_left: i64,
    whole: bool,
}

struct Over;

impl Walk<'_> {
    fn charge(&mut self, n: usize) -> Result<(), Over> {
        self.chars_left = self.chars_left.saturating_sub(n as i64);
        if self.chars_left < 0 { Err(Over) } else { Ok(()) }
    }
}

fn literal_cost(v: &Value) -> usize {
    match v {
        Value::String(s) => utf16_len(s) + 2,
        _ => 1,
    }
}

fn trim_doc(text: &str, walk: &mut Walk) -> Result<String, Over> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let long = units.len() > walk.doc_chars.saturating_mul(4);
    let head: &[u16] = if long { &units[..units.len().min(4 * DOC_CHARS)] } else { &units };
    let mut t = squeeze_units(head);
    t = units_replace_all(&t, "```", "'''");
    t = units_replace_all(&t, "*/", "*\\/");
    if !long && t.len() <= walk.doc_chars {
        walk.charge(t.len())?;
        return Ok(string_from_units(&t));
    }
    walk.whole = false;
    walk.charge(DOC_CHARS / 2)?;
    let r = truncate_units(&t, DOC_CHARS);
    // The last sentence end `(\S*)\. (?=["'(\[]?[A-Z])` whose word is not an abbreviation.
    let mut last: Option<usize> = None;
    let mut i = 0;
    while i < r.len() {
        if is_js_ws_unit(r[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < r.len() && !is_js_ws_unit(r[i]) {
            i += 1;
        }
        let end = i;
        if end - start >= 1 && r[end - 1] == b'.' as u16 && end < r.len() && r[end] == b' ' as u16 {
            let next = r.get(end + 1).copied();
            let upper = |u: Option<u16>| u.is_some_and(|u| (b'A' as u16..=b'Z' as u16).contains(&u));
            let opener = |u: Option<u16>| u.is_some_and(|u| matches!(u, 0x22 | 0x27 | 0x28 | 0x5b));
            if upper(next) || (opener(next) && upper(r.get(end + 2).copied())) {
                let word = string_from_units(&r[start..end - 1]);
                let word = word.trim_start_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).to_lowercase();
                if !matches!(word.as_str(), "e.g" | "i.e" | "vs") {
                    last = Some(end - 1);
                }
            }
            i = end + 1;
        }
    }
    if let Some(s) = last {
        if s > DOC_CHARS / 2 {
            return Ok(format!("{} \u{2026}", string_from_units(&r[..s + 1])));
        }
    }
    let space = r.iter().rposition(|&u| u == b' ' as u16);
    let cut = space.filter(|&i| i > DOC_CHARS / 2);
    let l: &[u16] = match cut {
        Some(i) => &r[..i],
        None => &r,
    };
    let body = string_from_units(l);
    Ok(if cut.is_some() && body.ends_with(['.', '!', '?']) {
        format!("{body} \u{2026}")
    } else {
        format!("{body}\u{2026}")
    })
}

fn cut_schema(e: &Map<String, Value>, describe: bool, walk: &mut Walk) -> Result<Value, Over> {
    walk.whole = false;
    Ok(match describe.then(|| e.get("description")).flatten() {
        Some(Value::String(d)) => {
            let mut m = Map::new();
            m.insert("description".into(), Value::String(trim_doc(d, walk)?));
            Value::Object(m)
        }
        _ => Value::Bool(true),
    })
}

fn bounds(e: &Map<String, Value>) -> Vec<String> {
    const NAMES: [(&str, &str); 9] = [
        ("minimum", "min"), ("exclusiveMinimum", "over"), ("maximum", "max"), ("exclusiveMaximum", "under"), ("multipleOf", "multiple of"),
        ("minLength", "min length"), ("maxLength", "max length"), ("minItems", "min items"), ("maxItems", "max items"),
    ];
    let mut out = Vec::new();
    for (key, label) in NAMES {
        let label = match key {
            "minimum" if e.get("exclusiveMinimum") == Some(&Value::Bool(true)) => "over",
            "maximum" if e.get("exclusiveMaximum") == Some(&Value::Bool(true)) => "under",
            _ => label,
        };
        let Some(Value::Number(n)) = e.get(key) else { continue };
        let r = n.as_f64().unwrap_or(f64::NAN);
        if r.abs() >= 1e15 || (r <= 1.0 && matches!(key, "minLength" | "minItems")) {
            continue;
        }
        out.push(format!("{label} {}", js_number(r)));
    }
    if e.get("uniqueItems") == Some(&Value::Bool(true)) {
        out.push("unique".into());
    }
    out
}

fn nullable_branch(e: &Map<String, Value>) -> Option<&Value> {
    let union = e.get("anyOf").filter(|v| !v.is_null()).or_else(|| e.get("oneOf"))?.as_array()?;
    if union.len() != 2 {
        return None;
    }
    let kept: Vec<&Value> = union.iter().filter(|t| t.as_object().is_none_or(|t| t.get("type") != Some(&Value::String("null".into())))).collect();
    (kept.len() == 1).then(|| kept[0])
}

fn schema_facts(e: Option<&Value>, depth: usize) -> Vec<String> {
    let Some(m) = e.and_then(Value::as_object) else { return Vec::new() };
    if depth > 4 {
        return Vec::new();
    }
    let types: Vec<Option<&Value>> = match m.get("type") {
        Some(Value::Array(items)) => items.iter().take(200).map(Some).collect(),
        other => vec![other],
    };
    let types: Vec<Option<&Value>> = types.into_iter().filter(|t| *t != Some(&Value::String("null".into()))).collect();
    let integer = types.len() == 1 && types[0] == Some(&Value::String("integer".into())) && !m.contains_key("enum") && !m.contains_key("const");
    let items = if m.contains_key("prefixItems") { None } else { m.get("items") };
    let mut out: Vec<String> = if integer { vec!["integer".into()] } else { Vec::new() };
    out.extend(bounds(m));
    out.extend(schema_facts(nullable_branch(m), depth + 1));
    out.extend(schema_facts(items, depth + 1).into_iter().map(|fact| format!("each {fact}")));
    out
}

fn with_facts(description: Option<String>, schemas: &[&Value], walk: &mut Walk) -> Result<Option<String>, Over> {
    if !walk.facts {
        return Ok(description);
    }
    let mut facts = Vec::new();
    for schema in schemas.iter().copied() {
        let Some(map) = schema.as_object() else { continue };
        facts.extend(schema_facts(Some(schema), 0));
        for key in ["format", "pattern", "default"] {
            let holder = if map.contains_key(key) { Some(map) } else { nullable_branch(map).and_then(Value::as_object) };
            let Some(value) = holder.and_then(|holder| holder.get(key)).filter(|value| !value.is_null()) else { continue };
            let structured = value.is_object() || value.is_array();
            let shown = if structured || utf16_len(&js_to_string(value)) > 80 { String::new() } else if key == "format" { js_to_string(value) } else { literal_text(value) };
            let doubled_space = shown.chars().zip(shown.chars().skip(1)).any(|(a, b)| is_js_ws(a) && is_js_ws(b));
            if shown.is_empty() || utf16_len(&shown) > 80 || doubled_space || shown.contains("```") || shown.contains("*/") {
                let empty = match value { Value::Object(m) => m.is_empty(), Value::Array(a) => a.is_empty(), _ => false };
                walk.whole &= structured && empty;
                continue;
            }
            facts.push(format!("{key} {shown}"));
        }
    }
    if facts.is_empty() {
        return Ok(description);
    }
    let stated = trim_doc(&facts.join(", "), walk)?;
    Ok(Some(format!("{} ({stated})", description.unwrap_or_default()).trim_start_matches(is_js_ws).to_owned()))
}

fn ref_target(a: &str) -> Option<(bool, &str)> {
    if utf16_len(a) > MAX_REF_CHARS {
        return None;
    }
    let (is_defs, key) = if let Some(k) = a.strip_prefix("#/$defs/") {
        (true, k)
    } else if let Some(k) = a.strip_prefix("#/definitions/") {
        (false, k)
    } else {
        return None;
    };
    if key.is_empty() || key.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((is_defs, key))
}

fn pare(e: &Value, depth: usize, describe: bool, walk: &mut Walk, expanding: &mut Vec<String>) -> Result<Value, Over> {
    let Some(obj) = e.as_object() else { return Ok(e.clone()) };
    walk.charge(1)?;
    walk.left -= 1;
    let has_properties = obj.get("properties").is_some_and(is_object);
    if walk.left < 0 || (has_properties && depth >= MAX_PROPERTY_DEPTH) {
        return cut_schema(obj, describe, walk);
    }
    if let Some(Value::String(a)) = obj.get("$ref") {
        let Some((is_defs, key)) = ref_target(a) else { return cut_schema(obj, describe, walk) };
        let table = if is_defs { walk.defs } else { walk.definitions };
        if expanding.iter().any(|x| x == a) || !table.contains_key(key) {
            return cut_schema(obj, describe, walk);
        }
        let own = if describe { obj.get("description") } else { None };
        let target = table[key].clone();
        expanding.push(a.clone());
        let b = pare(&target, depth, describe && !matches!(own, Some(Value::String(_))), walk, expanding);
        expanding.pop();
        let b = b?;
        let Some(Value::String(x)) = own else {
            return Ok(match b {
                Value::Object(mut m) if describe => {
                    let had = m.get("description").and_then(Value::as_str).map(str::to_owned);
                    if let Some(d) = with_facts(had, &[e], walk)? {
                        m.insert("description".into(), Value::String(d));
                    }
                    Value::Object(m)
                }
                other => other,
            });
        };
        return Ok(match b {
            Value::Object(mut m) => {
                let own = trim_doc(x, walk)?;
                if let Some(d) = with_facts(Some(own), &[&target, e], walk)? {
                    m.insert("description".into(), Value::String(d));
                }
                Value::Object(m)
            }
            Value::Bool(true) => {
                let mut m = Map::new();
                m.insert("description".into(), Value::String(trim_doc(x, walk)?));
                Value::Object(m)
            }
            other => other,
        });
    }
    let type_ = obj.get("type");
    if !has_properties && (type_.is_none() || matches!(type_, Some(Value::String(s)) if s == "object")) {
        if let Some(extra) = obj.get("additionalProperties") {
            if *extra != Value::Bool(false) {
                return cut_schema(obj, describe, walk);
            }
        }
    }
    let has_prefix_items = obj.get("prefixItems").is_some_and(Value::is_array);
    let mut p = Map::new();
    let mut description: Option<String> = None;
    for key in KEPT_KEYS {
        let Some(f) = obj.get(key) else { continue };
        match key {
            "description" => {
                if describe {
                    if let Value::String(d) = f {
                        description = Some(trim_doc(d, walk)?);
                    }
                }
            }
            "properties" => {
                if let Value::Object(props) = f {
                    let mut out = Map::new();
                    for k in js_keys(props) {
                        walk.charge(utf16_len(k))?;
                        out.insert(k.clone(), pare(&props[k], depth + 1, true, walk, expanding)?);
                    }
                    p.insert("properties".into(), Value::Object(out));
                }
            }
            "prefixItems" => {
                if let Value::Array(items) = f {
                    walk.charge(items.len())?;
                    let v = items.iter().map(|i| pare(i, depth, false, walk, expanding)).collect::<Result<_, _>>()?;
                    p.insert("items".into(), Value::Array(v));
                }
            }
            "items" => {
                if !has_prefix_items {
                    let v = match f {
                        Value::Array(items) => {
                            walk.charge(items.len())?;
                            Value::Array(items.iter().map(|i| pare(i, depth, false, walk, expanding)).collect::<Result<_, _>>()?)
                        }
                        other => pare(other, depth, false, walk, expanding)?,
                    };
                    p.insert("items".into(), v);
                }
            }
            "type" => {
                let v = match f {
                    Value::Array(items) => {
                        walk.charge(items.len())?;
                        Value::Array(dedupe(items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect()).into_iter().map(Value::String).collect())
                    }
                    other => other.clone(),
                };
                p.insert("type".into(), v);
            }
            "anyOf" | "oneOf" => {
                if let Value::Array(items) = f {
                    walk.charge(items.len())?;
                    if items.iter().any(is_schema_like) {
                        let v = items.iter().map(|i| pare(i, depth, false, walk, expanding)).collect::<Result<_, _>>()?;
                        p.insert(key.into(), Value::Array(v));
                    } else {
                        walk.whole = false;
                    }
                }
            }
            "allOf" => {
                let all: &[Value] = match f {
                    Value::Array(items) => {
                        walk.charge(items.len())?;
                        items
                    }
                    _ => &[],
                };
                let kept: Vec<&Value> = all.iter().filter(|i| is_schema_like(i)).collect();
                if !kept.is_empty() {
                    let v = kept.into_iter().map(|i| pare(i, depth, false, walk, expanding)).collect::<Result<_, _>>()?;
                    p.insert("allOf".into(), Value::Array(v));
                }
                if all.iter().any(|b| b.as_object().is_some_and(|m| !is_schema_like(b) && m.contains_key("required"))) {
                    walk.whole = false;
                }
            }
            "const" => {
                walk.charge(literal_cost(f))?;
                p.insert(key.into(), f.clone());
            }
            "enum" => {
                if let Value::Array(items) = f {
                    for item in items {
                        walk.charge(literal_cost(item))?;
                    }
                    p.insert(key.into(), f.clone());
                }
            }
            "required" => {
                if let Value::Array(items) = f {
                    walk.charge(items.len())?;
                    let v = items.iter().filter(|i| i.is_string()).cloned().collect();
                    p.insert("required".into(), Value::Array(v));
                }
            }
            _ => {}
        }
    }
    if describe {
        description = with_facts(description, &[e], walk)?;
    }
    let any_of = p.remove("anyOf");
    let one_of = p.remove("oneOf");
    let all_of = p.remove("allOf");
    let mut rest = p;
    let mut extra: Vec<Value> = Vec::new();
    if let Some(Value::Array(a)) = &any_of {
        extra.push(json_obj("anyOf", Value::Array(a.clone())));
    }
    if let Some(Value::Array(a)) = &one_of {
        extra.push(json_obj("oneOf", Value::Array(a.clone())));
    }
    if let Some(Value::Array(a)) = &all_of {
        extra.extend(a.iter().cloned());
    }
    if rest.get("properties").is_some_and(is_object) && !extra.is_empty() {
        let mut out = Map::new();
        if let Some(d) = description {
            out.insert("description".into(), Value::String(d));
        }
        let mut all = vec![Value::Object(rest)];
        all.extend(extra);
        out.insert("allOf".into(), Value::Array(all));
        return Ok(Value::Object(out));
    }
    if let Some(a) = any_of {
        rest.insert("anyOf".into(), a);
    }
    if let Some(a) = one_of {
        rest.insert("oneOf".into(), a);
    }
    if let Some(a) = all_of {
        rest.insert("allOf".into(), a);
    }
    if let Some(d) = description {
        rest.insert("description".into(), Value::String(d));
    }
    Ok(Value::Object(rest))
}

fn json_obj(key: &str, v: Value) -> Value {
    let mut m = Map::new();
    m.insert(key.into(), v);
    Value::Object(m)
}

fn property_doc(p: &Map<String, Value>, indent: &str) -> String {
    match p.get("description") {
        Some(Value::String(d)) => {
            let text = squeeze_comment_text(d);
            if text.is_empty() { String::new() } else { format!("{indent}/** {text} */\n") }
        }
        _ => String::new(),
    }
}

pub(super) fn property_name(name: &str) -> String {
    let mut chars = name.chars();
    let ident = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if ident { name.to_owned() } else { json_string(name) }
}

fn print_type(o: &Value, indent: &str, depth: usize) -> String {
    if matches!(o, Value::Bool(true)) || depth > MAX_TYPE_DEPTH {
        return "unknown".into();
    }
    if matches!(o, Value::Bool(false)) {
        return "never".into();
    }
    let Some(m) = o.as_object() else { return "unknown".into() };
    if let Some(c) = m.get("const") {
        return literal_text(c);
    }
    if let Some(Value::Array(items)) = m.get("enum") {
        let s = items.iter().map(literal_text).collect::<Vec<_>>().join(" | ");
        return if s.is_empty() { "never".into() } else { s };
    }
    if let Some(Value::Array(items)) = [m.get("anyOf"), m.get("oneOf")].into_iter().flatten().find(|v| v.is_array()) {
        let parts: Vec<String> = items.iter().map(|i| print_type(i, indent, depth + 1)).collect();
        return if parts.is_empty() { "unknown".into() } else { dedupe(parts).join(" | ") };
    }
    if let Some(Value::Array(items)) = m.get("allOf") {
        let parts: Vec<String> = items.iter().map(|i| print_type(i, indent, depth + 1)).collect();
        return if parts.is_empty() {
            "unknown".into()
        } else {
            parts.into_iter().map(|s| if s.contains(" | ") { format!("({s})") } else { s }).collect::<Vec<_>>().join(" & ")
        };
    }
    if let Some(Value::Array(types)) = m.get("type") {
        let parts: Vec<String> = types
            .iter()
            .map(|t| {
                let mut single = m.clone();
                single.insert("type".into(), t.clone());
                print_type(&Value::Object(single), indent, depth + 1)
            })
            .collect();
        let s = dedupe(parts).join(" | ");
        return if s.is_empty() { "unknown".into() } else { s };
    }
    let kind = m.get("type");
    match kind {
        Some(Value::String(t)) if t == "string" => "string".into(),
        Some(Value::String(t)) if t == "number" || t == "integer" => "number".into(),
        Some(Value::String(t)) if t == "boolean" => "boolean".into(),
        Some(Value::String(t)) if t == "null" => "null".into(),
        Some(Value::String(t)) if t == "array" => match m.get("items") {
            Some(Value::Array(items)) => {
                format!("[{}]", items.iter().map(|i| print_type(i, indent, depth + 1)).collect::<Vec<_>>().join(", "))
            }
            items => {
                let e = items.map_or_else(|| "unknown".to_owned(), |i| print_type(i, indent, depth + 1));
                if e.contains(" | ") || e.contains(" & ") || e.contains("/*") { format!("Array<{e}>") } else { format!("{e}[]") }
            }
        },
        None => print_object(m, indent, depth),
        Some(Value::String(t)) if t == "object" => print_object(m, indent, depth),
        _ => "unknown".into(),
    }
}

fn print_object(m: &Map<String, Value>, indent: &str, depth: usize) -> String {
    let Some(Value::Object(props)) = m.get("properties") else {
        let is_object_type = matches!(m.get("type"), Some(Value::String(t)) if t == "object");
        return if is_object_type {
            "{}".into()
        } else if let Some(r) = m.get("$ref") {
            format!("unknown /* $ref {} */", squeeze_comment_text(&js_to_string(r)))
        } else {
            "unknown".into()
        };
    };
    let required: std::collections::HashSet<String> = match m.get("required") {
        Some(Value::Array(items)) => items.iter().map(js_to_string).collect(),
        _ => Default::default(),
    };
    let inner = format!("{indent}  ");
    let lines: Vec<String> = js_keys(props)
        .into_iter()
        .map(|k| {
            let p = &props[k];
            let doc = p.as_object().map_or_else(String::new, |po| property_doc(po, &inner));
            let opt = if required.contains(k) { "" } else { "?" };
            format!("{doc}{inner}{}{opt}: {}", property_name(k), print_type(p, &inner, depth + 1))
        })
        .collect();
    if lines.is_empty() { "{}".into() } else { format!("{{\n{}\n{indent}}}", lines.join("\n")) }
}

pub(super) fn print_schema(schema: &Value, indent: &str, doc_chars: usize, chars_left: Option<usize>, facts: bool) -> Option<(String, bool)> {
    let empty = Map::new();
    let root = schema.as_object().unwrap_or(&empty);
    let own = |k: &str| root.get(k).and_then(Value::as_object).unwrap_or(&empty);
    let mut walk = Walk {
        defs: own("$defs"), definitions: own("definitions"), doc_chars, facts, left: MAX_SCHEMAS,
        chars_left: chars_left.map_or(i64::MAX, |n| i64::try_from(n).unwrap_or(i64::MAX)), whole: true,
    };
    let pared = pare(schema, 0, false, &mut walk, &mut Vec::new()).ok()?;
    Some((print_type(&pared, indent, 0), walk.whole))
}

fn schema_type(schema: &Value) -> String {
    print_schema(schema, "  ", DOC_CHARS, None, false).map_or_else(|| "unknown".into(), |(text, _)| text)
}

pub fn schema_to_ts(name: &str, schema: &Value) -> String {
    format!("{}{}{}{}{}", "  ", property_name(name), t::IVL_3, schema_type(schema), t::IVL_6)
}

fn hq_minutes(ttl_ms: u64) -> String {
    let minutes = ((ttl_ms as f64 / 60_000.0) + 0.5).floor().max(1.0) as u64;
    format!("{minutes} {}", if minutes == 1 { "minute" } else { "minutes" })
}

fn tools_note(tools: &[ToolDecl], inputs_webfetch: (bool, u64)) -> String {
    let has = |name: &str| tools.iter().any(|t| t.name == name);
    let mut parts: Vec<String> = Vec::new();
    if has("WebFetch") && !inputs_webfetch.0 {
        parts.push(format!("WebFetch's responses are cached for {} per URL.", hq_minutes(inputs_webfetch.1)));
    }
    if has("ExitWorktree") {
        parts.push(format!("{}ExitWorktree{}", t::GN_0, t::GN_1));
    }
    parts.join(t::GN_2)
}

fn tools_interface_with(tools: &[ToolDecl], webfetch: (bool, u64)) -> String {
    let mut lines: Vec<String> = Vec::new();
    for tool in tools {
        let Some(schema) = &tool.schema else { continue };
        if let Some(doc) = &tool.doc {
            lines.push(format!("{}{doc}{}", t::IVL_0, t::IVL_1));
        }
        lines.push(schema_to_ts(&tool.name, schema));
    }
    let bare: Vec<&ToolDecl> = tools.iter().filter(|t| t.schema.is_none()).collect();
    if !bare.is_empty() {
        let names = bare.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(t::IVL_8);
        lines.push(format!("{}{names}", t::IVL_7));
        for tool in &bare {
            if let Some(doc) = &tool.doc {
                lines.push(format!("{}{}{}{}", t::IVL_9, tool.name, t::IVL_10, doc.replace(t::IVL_11, t::IVL_12)));
            }
        }
    }
    let note = tools_note(tools, webfetch);
    if !note.is_empty() {
        lines.push(format!("{}{note}", t::IVL_13));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}{}{}", t::IVL_14, lines.join(t::IVL_15), t::IVL_16)
    }
}

pub fn tools_interface(tools: &[ToolDecl]) -> String {
    let d = PromptInputs::default();
    tools_interface_with(tools, (d.webfetch_ccr_proxy, d.webfetch_cache_ttl_ms))
}

pub fn description(enabled: bool) -> &'static str {
    if enabled { t::AR_19 } else { t::AR_20 }
}

fn helper_dts(shell: Shell, asynchronous: bool) -> &'static str {
    match (shell, asynchronous) {
        (Shell::Bash, true) => BASH_ASYNC,
        (Shell::Bash, false) => BASH_SYNC,
        (Shell::PowerShell, true) => POWERSHELL_ASYNC,
        (Shell::PowerShell, false) => POWERSHELL_SYNC,
    }
}

fn without_unavailable(text: &str, names: &[String]) -> String {
    let mut out = text.to_owned();
    for name in names {
        if name.as_str() == t::WO_20 {
            continue;
        }
        let pattern = format!("(?m){}{}{}", t::WO_21, regex::escape(name), t::WO_22);
        let re = Regex::new(&pattern).expect("unavailable global pattern");
        out = re.replace(&out, "").into_owned();
    }
    out
}

fn script_timeout_ms(long_lane: bool) -> u64 {
    if long_lane { LONG_SCRIPT_MS } else { DEFAULT_SCRIPT_MS }
}

fn for_code_mode(text: &str, long_lane: bool) -> String {
    let timeouts = format!("{}{}{}", t::WO_10, script_timeout_ms(long_lane), t::WO_11);
    let replaced = text.replacen(t::WO_9, &timeouts, 1);
    let sandbox_retry = Regex::new(
        r"(?: {4}/\*\* the sandbox blocked the command, so this is its retry outside the sandbox;[^\n]*\n)? {4}unsandboxedRetry\?: \{\n {8}violation: string;\n {4}\};\n",
    )
    .expect("sandbox retry pattern");
    sandbox_retry.replace_all(&replaced, "").into_owned()
}

fn with_output_types(text: &str) -> String {
    text.replacen(t::WO_12, t::WO_13, 1)
        .replacen(t::WO_14, t::WO_15, 1)
        .replacen(t::WO_16, t::WO_17, 1)
        .replacen(t::WO_18, t::WO_19, 1)
}

fn tools_global(inputs: &PromptInputs, tools: &str) -> Vec<String> {
    let mut doc = String::from(t::WO_0);
    doc.push_str(if inputs.mcp_throws { t::WO_1 } else { t::WO_2 });
    if !tools.is_empty() {
        doc.push_str(t::WO_3);
    }
    let mut lines = Vec::new();
    if inputs.fl_note {
        lines.push(t::OVL.to_owned());
    }
    lines.push(format!("{}{doc}{}", t::WO_4, t::WO_5));
    if tools.is_empty() {
        lines.push(t::WO_6.to_owned());
    } else {
        lines.push(t::WO_7.to_owned());
        lines.extend(tools.split(t::WO_8).map(str::to_owned));
    }
    lines
}

pub fn prompt(inputs: &PromptInputs) -> String {
    declarations(inputs, inputs.shell == Shell::Bash, inputs.async_gate)
}

fn declarations(inputs: &PromptInputs, is_bash: bool, async_lane: bool) -> String {
    let tools = tools_interface_with(&inputs.tools, (inputs.webfetch_ccr_proxy, inputs.webfetch_cache_ttl_ms));
    let shell = if is_bash { Shell::Bash } else { Shell::PowerShell };
    let base = without_unavailable(trim_end_js(helper_dts(shell, async_lane)), &inputs.unavailable_globals);
    let typed = if inputs.output_types { with_output_types(&base) } else { base };
    let helpers = if inputs.code_mode { for_code_mode(&typed, inputs.long_lane) } else { typed };
    let mut parts: Vec<String> = vec![(if tools.is_empty() { t::WO_30 } else { t::WO_31 }).to_owned()];
    if !inputs.unavailable_globals.is_empty() {
        parts.push(format!("{}{}{}", t::WO_32, inputs.unavailable_globals.join(t::WO_33), t::WO_34));
    }
    parts.push(helpers);
    parts.extend(tools_global(inputs, &tools));
    if inputs.agent {
        parts.push(String::new());
    }
    format!("{}{}{}", t::WO_29, parts.join(t::WO_35), t::WO_36)
}

fn time_limit(shell_name: &str, inputs: &PromptInputs) -> String {
    let named = inputs.tools.iter().any(|t| t.name == shell_name);
    let renamed = inputs.tool_aliases.get(shell_name).is_some_and(|alias| alias != shell_name);
    if !inputs.long_lane || !inputs.background_deadline || inputs.background_tasks_disabled || !named || renamed {
        return String::new();
    }
    let default_ms = inputs.background_default_ms;
    let max_ms = inputs.background_max_ms.min(LONG_SCRIPT_MS);
    let at_most = if max_ms > default_ms { format!("{}{max_ms}{}", t::AVL_4, t::AVL_5) } else { String::new() };
    format!(
        "{}{default_ms}{}{shell_name}{}{default_ms}{}{at_most}{}",
        t::AVL_0, t::AVL_1, t::AVL_2, t::AVL_3, t::AVL_6
    )
}

fn async_lane_paragraph(json_events: bool, background_off: bool, time_limit_present: bool) -> String {
    let advice = if background_off {
        t::AR_0
    } else if time_limit_present {
        t::AR_1
    } else {
        t::AR_2
    };
    let pick = |json: &'static str, plain: &'static str| if json_events { json } else { plain };
    [
        t::AR_3,
        &ASYNC_WAIT_SECONDS.to_string(),
        t::AR_4,
        "REPL",
        t::AR_5,
        "Poll",
        t::AR_6,
        pick(t::AR_7, t::AR_8),
        t::AR_9,
        pick(t::AR_10, t::AR_11),
        t::AR_12,
        "Poll",
        t::AR_13,
        if background_off { t::AR_14 } else { t::AR_15 },
        t::AR_16,
        advice,
        t::AR_17,
        "Poll",
        t::AR_18,
    ]
    .concat()
}

pub fn full_prompt(inputs: &PromptInputs) -> String {
    if !inputs.code_mode {
        return String::new();
    }
    let is_bash = inputs.shell == Shell::Bash;
    let shell_name = if is_bash { "Bash" } else { "PowerShell" };
    if !inputs.engine_active {
        let mcp = if inputs.mcp_throws { t::EO_52 } else { "" };
        let shell_tip = if is_bash { [t::EO_56, shell_name, t::EO_57].concat() } else { t::EO_58.to_owned() };
        return [
            t::EO_50, shell_name, t::EO_51, mcp, t::EO_53, shell_name, t::EO_54, shell_name, t::EO_55, &shell_tip, t::EO_59,
        ]
        .concat();
    }
    let json_events = inputs.json_events;
    let repl_only = inputs.repl_in_tools;
    let async_lane = inputs.async_gate && (!inputs.long_lane || inputs.poll_tool_present);
    let limit = time_limit(shell_name, inputs);
    let how_output = if async_lane && !inputs.u8_flag {
        async_lane_paragraph(json_events, inputs.background_tasks_disabled, !limit.is_empty())
    } else if async_lane {
        let events = if json_events { t::EO_2 } else { t::EO_3 };
        let status = if json_events { t::EO_6 } else { t::EO_7 };
        let background = if inputs.background_tasks_disabled { t::EO_10 } else { t::EO_11 };
        [
            t::EO_0, &ASYNC_WAIT_SECONDS.to_string(), t::EO_1, events, t::EO_4, "Poll", t::EO_5, status, t::EO_8, "Poll", t::EO_9, background, t::EO_12,
        ]
        .concat()
    } else {
        t::EO_13.to_owned()
    };
    let permission_note = if async_lane { [t::EO_14, &script_timeout_ms(inputs.long_lane).to_string(), t::EO_15].concat() } else { String::new() };
    let who = if repl_only {
        let tools = if async_lane { [t::EO_16, "Poll", t::EO_17].concat() } else { t::EO_18.to_owned() };
        [tools.as_str(), t::EO_19].concat()
    } else {
        t::EO_20.to_owned()
    };
    let part_cut = [t::EO_21, OUTPUT_PART_CHARS, t::EO_23].concat();
    let cost = if inputs.cost_form { t::EO_24 } else { t::EO_25 };
    let escapes = [
        t::EO_26,
        if json_events { t::EO_27 } else { t::EO_28 },
        t::EO_29,
        if inputs.escape_partial { t::EO_30 } else { "" },
        t::EO_31,
    ]
    .concat();
    let unavailable = &inputs.unavailable_globals;
    let lacks = |name: &str| unavailable.iter().any(|u| u == name);
    let example = if lacks("$") || lacks("file") {
        String::new()
    } else {
        [if lacks("edit") { t::PRE_1 } else { t::PRE_0 }, t::EO_37].concat()
    };
    let picture = if lacks("file") { "" } else { t::EO_39 };
    let declarations = declarations(inputs, is_bash, async_lane);
    let trailing = if inputs.trailing_section.is_empty() {
        String::new()
    } else {
        [t::EO_48, inputs.trailing_section.as_str(), t::EO_49].concat()
    };
    [
        t::EO_40,
        &who,
        t::EO_41,
        cost,
        t::EO_42,
        &part_cut,
        &escapes,
        t::EO_43,
        picture,
        t::EO_44,
        &how_output,
        &permission_note,
        &limit,
        t::EO_45,
        &example,
        t::EO_46,
        &declarations,
        t::EO_47,
        &trailing,
    ]
    .concat()
}
#[allow(non_upper_case_globals)]
mod t {
    pub const WO_0: &str = r####"Every tool of this session by name, with its usual input (each is a bare global too); a built-in resolves {error} on failure"####;
    pub const WO_1: &str = r####"; an MCP tool throws (e.message carries the tool error, e.detail the parsed body when it was JSON)."####;
    pub const WO_2: &str = r####"."####;
    pub const WO_3: &str = r####" In a subagent, or a session run as an agent, Tools can list a file or shell tool that agent isn't given; it is missing from tools.list() and calling it throws, so check tools.list() first."####;
    pub const WO_4: &str = r####"/** "####;
    pub const WO_5: &str = r####" */"####;
    pub const WO_6: &str = r####"declare var tools: {[name: string]: (input: Record<string, unknown>) => Promise<unknown>} & {list(): string[]}"####;
    pub const WO_7: &str = r####"declare var tools: Tools & {[name: string]: (input: Record<string, unknown>) => Promise<unknown>} & {list(): string[]}"####;
    pub const WO_8: &str = r####"
"####;
    pub const WO_9: &str = r####"Timeouts cap at 600000 ms: past that the command keeps running in the background, and running names the task and the file its output streams to, so that file can be read instead of running the command again."####;
    pub const WO_10: &str = r####"A script is stopped "####;
    pub const WO_11: &str = r####" ms after it starts, not counting the time spent waiting on permission prompts, and a command still running then is stopped too and its output is lost. So give a long command a timeout that ends well before that. At its own timeout a command moves to the background and keeps running (one that starts with sleep is stopped instead, and so is every command if background tasks are disabled): the await resolves without throwing, with exitCode null, and running names the task and the file its output streams to, so read that file instead of running the command again."####;
    pub const WO_12: &str = r####"such as {query: string, limit?: number}. Resolves"####;
    pub const WO_13: &str = r####"such as {query: string, limit?: number}, and output, where the tool's server declares it, the type of what a call resolves to. A result over the output limit that has a picture in it may come as an array of content blocks, whatever type is declared. Resolves"####;
    pub const WO_14: &str = r####"    input: string;
}[]"####;
    pub const WO_15: &str = r####"    input: string;
    output?: string;
}[]"####;
    pub const WO_16: &str = r####"One tool's description and input schema;"####;
    pub const WO_17: &str = r####"One tool's description and input schema, and its result type where its server declares one;"####;
    pub const WO_18: &str = r####"    inputSchema: JSONSchema;
}"####;
    pub const WO_19: &str = r####"    inputSchema: JSONSchema;
    output?: string;
}"####;
    pub const WO_20: &str = r####"$"####;
    pub const WO_21: &str = r####"^/\*\*[^\n]*\n(?:declare function "####;
    pub const WO_22: &str = r####"\([^\n]*\n(?:[ }][^\n]*\n)*)+"####;
    pub const WO_23: &str = r####"m"####;
    pub const WO_24: &str = r####"/$bunfs/root/chunk-h6dqav69.js"####;
    pub const WO_25: &str = r####"bash"####;
    pub const WO_26: &str = r####"powershell"####;
    pub const WO_27: &str = r####"async"####;
    pub const WO_28: &str = r####"sync"####;
    pub const WO_29: &str = r####"```ts
"####;
    pub const WO_30: &str = r####"// The globals of a REPL script, as TypeScript declarations. The session's tools are not listed here: searchTools finds them."####;
    pub const WO_31: &str = r####"// The globals of a REPL script, as TypeScript declarations. interface Tools covers the built-in tools a script can call that aren't in your tool list; long doc lines are cut short, and describeTool(name) returns a tool's description and full input schema. searchTools finds the others, such as MCP tools."####;
    pub const WO_32: &str = r####"// Not available to you, because you don't have the tools they call: "####;
    pub const WO_33: &str = r####", "####;
    pub const WO_34: &str = r####". Calling one fails."####;
    pub const WO_35: &str = r####"
"####;
    pub const WO_36: &str = r####"
```"####;
    pub const PRE_0: &str = r####"One script can look in several places at once and then act on what it found, for example:
```js
const [defs, uses] = await Promise.all([
  $`rg -l "function retryPolicy" src`.text(),
  $`rg -lF "retryPolicy(" src test`.text(),
]);
const target = defs.trim().split('\n')[0];                 // the file that defines it
if (!target) throw new Error('nothing defines retryPolicy: not editing');
await edit(target, 'maxAttempts: 3', 'maxAttempts: 5');
({edited: target, callers: uses.trim().split('\n').filter(f => f !== target), test: $`npm test -- retryPolicy`.nothrow()})
```
"####;
    pub const PRE_1: &str = r####"One script can look in several places at once and then read what it found, for example:
```js
const [defs, uses] = await Promise.all([
  $`rg -l "function retryPolicy" src`.text(),
  $`rg -lF "retryPolicy(" src test`.text(),
]);
const target = defs.trim().split('\n')[0];                 // the file that defines it
if (!target) throw new Error('nothing defines retryPolicy');
({target, callers: uses.trim().split('\n').filter(f => f !== target), source: file(target).slice(1, 80)})
```
"####;
    pub const EO_0: &str = r####"
How output arrives: a script that finishes within about "####;
    pub const EO_1: &str = r####" s comes back as the `REPL` call's own result, a `<repl-output eval="N">` element holding `<log>` lines and the `<result>` (or `<error>`). One still running by then returns `(dispatched #N)` instead, runs on, and no longer holds up the scripts after it: its output arrives as an "####;
    pub const EO_2: &str = r####"`<event kind="repl-eval">` element whose body is one JSON object (`eval` is the script's number, with its `log` lines and its `result` or `error`)"####;
    pub const EO_3: &str = r####"`<event kind="repl-eval" eval="N">` element with the same children"####;
    pub const EO_4: &str = r####", in a `"####;
    pub const EO_5: &str = r####"` result or before your next turn, with an `<event kind="repl-status">` "####;
    pub const EO_6: &str = r####"element"####;
    pub const EO_7: &str = r####"line"####;
    pub const EO_8: &str = r####" meanwhile saying what is still pending. A receipt means the script is running, so issuing it again would run it twice. Scripts start in call order.

Waiting: `"####;
    pub const EO_9: &str = r####"` returns as soon as something arrives; while a script or a background task (a context, say) is still running, a wait with nothing to deliver ends just before the prompt cache would expire (about 5 minutes, or about an hour on a 1-hour cache) in a status line saying what is still pending, so you can poll again. Sent in the same turn as a `REPL` call it waits for that call's script: a long one (a test suite, a build) then costs no extra round trip, and one that has already come back ends the wait at once. When nothing else needs doing while a long script or a context runs, ending your turn works too: its result or notification starts your next turn when it lands, and waiting that way costs nothing. A shell command with no timeout of its own "####;
    pub const EO_10: &str = r####"is stopped after 10 minutes (background tasks are off in this session, so what the note on `$` says about the background does not apply)"####;
    pub const EO_11: &str = r####"moves to the background after 10 minutes"####;
    pub const EO_12: &str = r####", so give a long build a longer timeout (up to 2 hours) to await it.
"####;
    pub const EO_13: &str = r####"
A call's result is a `<repl-output>` element: `<log>` lines, then the `<result>` (or `<error>`).
"####;
    pub const EO_14: &str = r####"
The user can change the permission mode at any time. In a mode that asks for permission, every `REPL` call instead waits for its script and returns its output. The script is stopped "####;
    pub const EO_15: &str = r####" ms after it starts, not counting time spent waiting at permission prompts.
"####;
    pub const EO_16: &str = r####"Your two tools are `REPL` and `"####;
    pub const EO_17: &str = r####"`"####;
    pub const EO_18: &str = r####"Your one tool is `REPL`"####;
    pub const EO_19: &str = r####"; there are no other tools. Everything you do — shell commands, file reads and edits, code search, web fetches, MCP calls — happens as JavaScript inside a `REPL` call, through the globals below."####;
    pub const EO_20: &str = r####"Everything you do to investigate — shell commands, file reads, code search — happens as JavaScript inside a `REPL` call, through the globals below; the other tools in your list are also callable from a script, by name."####;
    pub const EO_21: &str = r####" Each part of what a script returns (each key of a returned object, what it logged) is shown cut to about "####;
    pub const EO_22: &str = r####"en-US"####;
    pub const EO_23: &str = r####" characters, head and tail kept, with a marker where the middle went."####;
    pub const EO_24: &str = r####"What a `REPL` call costs: mostly what it returns, which stays in your context for every later step. About 150 lines of output cost as much as one more call. So search first and print ranges of long files, summarise data files and logs inside the script (counts, shapes, the odd rows), and after an edit return the failing tests and `git diff --stat` unless you mean to review the diff. This is about how much you print, not how much you check: write and run tests as you otherwise would."####;
    pub const EO_25: &str = r####"What a `REPL` call costs: each call is a full model round-trip — the whole conversation is re-read before your script runs, and you wait for the reply — while the work inside a script (shell commands, file reads, searches, tool calls) is comparatively free, and runs concurrently when you fan it out with `Promise.all`. So the expensive thing is coming back to decide, not doing more in one go: gather what a decision could plausibly need in the script you are already writing, and come back for another call when the next step depends on what this one shows you."####;
    pub const EO_26: &str = r####" In "####;
    pub const EO_27: &str = r####"a call's own result"####;
    pub const EO_28: &str = r####"what a script returns, logs or throws"####;
    pub const EO_29: &str = r####", "####;
    pub const EO_30: &str = r####"some "####;
    pub const EO_31: &str = r####"`&`, `<` and `>` are shown to you as `&amp;`, `&lt;` and `&gt;`. That's only how output is shown: your files and values aren't changed, so write the plain characters in your code."####;
    pub const EO_32: &str = r####"repl"####;
    pub const EO_33: &str = r####"repl"####;
    pub const EO_34: &str = r####"$"####;
    pub const EO_35: &str = r####"file"####;
    pub const EO_36: &str = r####"edit"####;
    pub const EO_37: &str = r####"
"####;
    pub const EO_38: &str = r####"file"####;
    pub const EO_39: &str = r####" To look at a picture, a screenshot or a PDF, call `await Read({file_path})` on it: it is shown to you with the script's result (up to 8 pictures and 4 PDFs a script, and none if the script throws)."####;
    pub const EO_40: &str = r####"
"####;
    pub const EO_41: &str = r####"

The REPL is one persistent JavaScript context: variables and functions you define in one call are there in the next, so keep results in variables (`const out = await $`…`.text()`) instead of re-reading a file or re-running a command whose output you already hold. Those variables last between calls, but not across a restart, a resume, a fork or a wake: the first result after one of those says so. Top-level `await` works. There is no `import`, `require` or `process`: the context is sealed, and the globals below are how it reaches the machine. The REPL language is always JavaScript, whatever the codebase is written in — run the codebase's own tools (pytest, cargo, go test, …) with `$`.

"####;
    pub const EO_42: &str = r####"

A script's output is its last expression's value plus anything it `self.log(...)`s along the way. What it returns is added to your context and stays there; the value itself stays in the REPL whether you return it or not. So return what you want to read now, and keep the rest in variables to slice or search later."####;
    pub const EO_43: &str = r####" Promise values inside a returned object are awaited for you (`({status: $`git status`, branches: $`git branch`})` needs no awaits); a promise used inline — concatenated, interpolated, passed to another call — needs `await`. `console.*` goes to a bounded in-memory ring rather than into your context; `console.tail(n)` reads it back."####;
    pub const EO_44: &str = r####"

To keep a long output out of your context, return `preview(out)` or `preview(out, 2000)` instead of the output itself: it gives the first characters, and when `out` is an awaited `$` result (not its `.text()` string) whose output the shell tool saved to a file, it starts with the output's size and the file's path.
"####;
    pub const EO_45: &str = r####"
"####;
    pub const EO_46: &str = r####"## Declarations
"####;
    pub const EO_47: &str = r####"
"####;
    pub const EO_48: &str = r####"
"####;
    pub const EO_49: &str = r####"
"####;
    pub const EO_50: &str = r####"
REPL is your programming interface to Claude Code's tools. Use it to loop, branch, and compose tool calls with code.

## How to Use

Write JavaScript that calls tools as async functions:
```javascript
const { filenames } = await Glob({ pattern: 'src/**/*.ts' })
for (const f of filenames) {
  const { file } = await Read({ file_path: f })
  if (file.content.includes('oldName')) {
    await Edit({ file_path: f, old_string: 'oldName', new_string: 'newName', replace_all: true })
  }
}
```

**IMPORTANT: Batch ALL operations into ONE REPL call.** Don't make multiple separate REPL calls - write a complete script that does everything.

## Available Tools

All tools work as async functions: `Read`, `Write`, `Edit`, `Glob`, `Grep`, `"####;
    pub const EO_51: &str = r####"`, etc. MCP tools are callable by their full name (e.g. `await mcp__slack__slack_send_message({...})`)."####;
    pub const EO_52: &str = r####" Built-in tools resolve with `{error: string}` on failure; MCP tool calls THROW on failure — catch only where you can genuinely proceed without the result, and never treat a caught failure as success."####;
    pub const EO_53: &str = r####"

```javascript
const { filenames } = await Glob({ pattern: '*.ts' })
const { file } = await Read({ file_path: 'config.json' })
await Edit({ file_path: 'foo.ts', old_string: 'old', new_string: 'new' })
const { stdout } = await "####;
    pub const EO_54: &str = r####"({ command: 'git status' })
```

## Tips
- `import`/`require` don't work here — the vm context is sealed. For filesystem access use `Read`/`Write`/`Glob`; for shell use `"####;
    pub const EO_55: &str = r####"`.
- Use `Promise.all()` for parallel operations
- Variables persist across REPL calls
- Last expression is returned as the result
- "####;
    pub const EO_56: &str = r####"Don't write a temp file just to feed a shell command — pipe via heredoc: `await "####;
    pub const EO_57: &str = r####"({command: "git commit -F - <<'EOF'\n"+msg+"\nEOF"})`. Generic temp paths get clobbered by parallel agents."####;
    pub const EO_58: &str = r####"For PowerShell, quote by doubling single quotes: `"'"+s.replaceAll("'", "''")+"'"`; for multi-line input use a here-string `@'\n...\n'@` (closing `'@` at column 0)."####;
    pub const EO_59: &str = r####"
"####;
    pub const AR_0: &str = r####" To keep a dev server or a watcher running, start it without awaiting it, as for a build below; it is stopped at its timeout."####;
    pub const AR_1: &str = r####" To keep a dev server, a watcher or a long job running, start it with `run_in_background`, as the paragraph on the time limit below says. Don't use `nohup`, `setsid` or `&` for this: Claude Code can't show or stop what they start."####;
    pub const AR_2: &str = r####" To keep a dev server or a watcher running, await it with a short timeout: `const server = await $`npm run dev`.timeout(3000)` moves it to the background after 3 s, where the user can see and stop it, and `server.running.outputPath` names the file with its output. Don't use `nohup`, `setsid` or `&` for this: Claude Code can't show or stop what they start."####;
    pub const AR_3: &str = r####"
How scripts run: your scripts run in one persistent VM and start in the order you send them; a script starts when the one before it ends or has run for about "####;
    pub const AR_4: &str = r####" s. A script still running by then is `detached`: it keeps running beside the scripts after it, and they share variables. So put steps that depend on each other in one script, or send the second script only after the first one's outcome has come back. A `REPL` call only dispatches its script and returns `(dispatched #N)` at once. A receipt means the script is queued or running, so sending it again would run it twice. If a `"####;
    pub const AR_5: &str = r####"` call returns its script's output instead, calls in this session run until their script ends, so await everything a script starts: a call that isn't awaited may not run, or may not run to its end.

How output arrives: after your reply's tool calls, if a script you sent in it is still running, the harness waits before continuing, until the script ends or something else arrives, such as a message from the user; things that arrive close together come together. What arrived then comes back in the `"####;
    pub const AR_6: &str = r####"` result of your reply, in the order it arrived: the script's "####;
    pub const AR_7: &str = r####"`<event kind="repl-eval">` (one JSON object: `eval` is the script's number, with its `log` lines and its `result` or `error`)"####;
    pub const AR_8: &str = r####"`<event kind="repl-eval" eval="N">` (its `<log>` lines and its `<result>` or `<error>`)"####;
    pub const AR_9: &str = r####", other events, and an `<event kind="repl-status">` "####;
    pub const AR_10: &str = r####"element"####;
    pub const AR_11: &str = r####"line"####;
    pub const AR_12: &str = r####" naming any script still running. A message the user sent follows the tool results as the user's own text. You don't need to call `"####;
    pub const AR_13: &str = r####"` after a `REPL` call. Output a script logs after it has ended arrives the same way, as late output under its number.

So waiting inside a script costs you no turns and keeps no one waiting on you: anything addressed to you ends the wait within a few seconds. Put all the work this turn can do into one script, including awaiting a build or a test run and acting on its exit code, and come back when the next step needs your judgment about a result. A long command that a script awaits runs until it ends or reaches its timeout (10 minutes if you gave it none), when "####;
    pub const AR_14: &str = r####"it is stopped (background tasks are off in this session, so what the note on `$` says about the background does not apply)"####;
    pub const AR_15: &str = r####"it moves to the background (see `$`)"####;
    pub const AR_16: &str = r####"."####;
    pub const AR_17: &str = r####" To let a build run while you do other things, start it without awaiting it, log its result and end the script on another value (`const build = $`npm run build`.nothrow().then(r => self.log(r.exitCode, preview(r))); 'started'`).

Waiting at other times: `"####;
    pub const AR_18: &str = r####"` waits until a script ends or an event arrives, and says what is still running. When nothing needs doing, ending your turn works too: results start your next turn when they land.
"####;
    pub const AR_19: &str = r####"Execute JavaScript to read, write, edit files and run shell commands"####;
    pub const AR_20: &str = r####"Execute JavaScript code with access to Claude Code tools"####;
    pub const AVL_0: &str = r####"
Time limit: in this session a command that moved to the background at its timeout is stopped after "####;
    pub const AVL_1: &str = r####" ms there, unless the script's output names a longer limit. To leave a job running, start it with `await "####;
    pub const AVL_2: &str = r####"({command, run_in_background: true, timeout})`. The call returns at once, the script's output names the task and the file with its output, and `timeout` is how long the job may run ("####;
    pub const AVL_3: &str = r####" ms if you give none"####;
    pub const AVL_4: &str = r####", at most "####;
    pub const AVL_5: &str = r####" ms"####;
    pub const AVL_6: &str = r####").
"####;
    pub const IVL_0: &str = r####"  /** "####;
    pub const IVL_1: &str = r####" */"####;
    pub const IVL_2: &str = r####"  "####;
    pub const IVL_3: &str = r####"(input: "####;
    pub const IVL_4: &str = r####"  "####;
    pub const IVL_5: &str = r####"unknown"####;
    pub const IVL_6: &str = r####"): Promise<unknown>"####;
    pub const IVL_7: &str = r####"  // Also callable as tools.<name>(input); describeTool(name) returns each one's input schema: "####;
    pub const IVL_8: &str = r####", "####;
    pub const IVL_9: &str = r####"  // "####;
    pub const IVL_10: &str = r####":"####;
    pub const IVL_11: &str = r####"
   * "####;
    pub const IVL_12: &str = r####"
  // "####;
    pub const IVL_13: &str = r####"  // "####;
    pub const IVL_14: &str = r####"interface Tools {
"####;
    pub const IVL_15: &str = r####"
"####;
    pub const IVL_16: &str = r####"
}"####;
    pub const GN_0: &str = r####"Pass "####;
    pub const GN_1: &str = r####" discard_changes only after the user has confirmed."####;
    pub const GN_2: &str = r####" "####;
    pub const OVL: &str = r####"// A script that read many records from an MCP tool ends with a [fields] line: the fields that only some have, and rare values, each told once a tool. Read it before you filter or write."####;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Case {
        kind: String,
        #[serde(default)]
        gates: PromptInputs,
        #[serde(default)]
        name: String,
        #[serde(default)]
        schema: Value,
    }

    fn render(c: &Case) -> String {
        let g = &c.gates;
        match c.kind.as_str() {
            "wo" => prompt(g),
            "full" => full_prompt(g),
            "tools" => tools_interface_with(&g.tools, (g.webfetch_ccr_proxy, g.webfetch_cache_ttl_ms)),
            "schema" => schema_to_ts(&c.name, &c.schema),
            "description" => description(g.engine_active).to_owned(),
            other => panic!("unknown case kind {other}"),
        }
    }


    #[test]
    fn numbers_print_like_javascript() {
        for (x, want) in [
            (0.0, "0"), (-0.0, "0"), (1.0, "1"), (-12.5, "-12.5"), (0.1, "0.1"), (1e21, "1e+21"), (1e-7, "1e-7"),
            (123456789012345680000.0, "123456789012345680000"), (0.000001, "0.000001"), (1.5e300, "1.5e+300"),
            (4294967295.0, "4294967295"), (-1e-10, "-1e-10"),
        ] {
            assert_eq!(js_number(x), want);
        }
    }

    #[test]
    fn integer_keys_come_first_like_object_keys() {
        let m: Map<String, Value> = serde_json::from_str(r#"{"b":1,"10":2,"a":3,"2":4,"01":5}"#).unwrap();
        let keys: Vec<&str> = js_keys(&m).into_iter().map(String::as_str).collect();
        assert_eq!(keys, ["2", "10", "b", "a", "01"]);
    }

    #[test]
    fn sentence_end_beyond_the_middle_is_kept() {
        let text = format!("{} Then a second sentence follows here and it keeps going for a good while longer than the limit allows.", "A".repeat(70) + ".");
        let empty = Map::new();
        let mut walk = Walk { defs: &empty, definitions: &empty, doc_chars: DOC_CHARS, facts: false, left: MAX_SCHEMAS, chars_left: i64::MAX, whole: true };
        let cut = trim_doc(&text, &mut walk).ok().unwrap();
        assert!(!walk.whole);
        assert!(cut.ends_with(". \u{2026}"), "{cut}");
        assert!(cut.starts_with(&"A".repeat(70)));
    }

    #[test]
    fn facts_join_the_descriptions_within_the_budget() {
        let schema = serde_json::json!({"type": "object", "properties": {
            "limit": {"type": "integer", "description": "How many", "minimum": 1, "maximum": 50, "default": 10},
            "when": {"type": "string", "format": "date-time"},
        }, "required": ["when"]});
        let (text, whole) = print_schema(&schema, "", 6000, Some(6000), true).unwrap();
        assert_eq!(text, "{\n  /** How many (integer, min 1, max 50, default 10) */\n  limit?: number\n  /** (format date-time) */\n  when: string\n}");
        assert!(whole);
        let (plain, _) = print_schema(&schema, "", 120, Some(6000), false).unwrap();
        assert_eq!(plain, "{\n  /** How many */\n  limit?: number\n  when: string\n}");
        assert!(print_schema(&schema, "", 6000, Some(10), true).is_none());
    }

    #[test]
    fn unavailable_globals_drop_their_declarations_only() {
        let text = without_unavailable(trim_end_js(BASH_SYNC), &["edit".to_owned()]);
        assert!(!text.contains("declare function edit("));
        assert!(text.contains("declare function write("));
        assert_eq!(without_unavailable(BASH_SYNC, &["$".to_owned()]), BASH_SYNC);
    }

    #[test]
    fn code_mode_off_has_no_prompt() {
        assert_eq!(full_prompt(&PromptInputs { code_mode: false, ..Default::default() }), "");
    }
}
