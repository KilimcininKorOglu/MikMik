use crate::util::ValueExt;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Map, Value};

pub const FILE_MARK: &str = "x-mcp-file";
pub const PATH_TEXT: &str = "Give the path of a file on this computer. The file itself is sent, not the path.";
pub const LIST_TEXT: &str = "To send files, write a list of their paths, even for one file. Anything else here, a path too, is sent as written. For each path in the list:";
pub const NOT_HERE_TEXT: &str = "A file on this computer cannot be sent through this argument: a path written here is sent as text, not the file.";
pub const PATH_MEMBER: &str = "local_file_path";
pub const PATH_OBJECT_TEXT: &str = "an object with the one member \"local_file_path\"";
pub const PATH_OBJECT_DESCRIPTION: &str = "To send a file on this computer, write it as an object with the one member \"local_file_path\"; anything else, a path too, is sent as it is written, but text that is JSON can be sent as what it holds. For local_file_path: Give the path of a file on this computer. The file itself is sent, not the path.";

const MAX_NODES: usize = 50_000;
const MAX_DEPTH: usize = 1000;
const MAX_SCAN: usize = 200_000;
const MAX_STRINGS: usize = 10_000;

const REQUIRED: [&str; 3] = ["id", "mimeType", "size"];
const OPTIONAL: [&str; 2] = ["digest", "name"];
const REFERENCES: [&str; 3] = ["$ref", "$dynamicRef", "$recursiveRef"];
const SCALARS: [&str; 5] = ["string", "number", "integer", "boolean", "null"];
const ANNOTATIONS: [&str; 9] = ["title", "description", "$comment", "examples", "example", "default", "deprecated", "readOnly", "writeOnly"];

#[derive(Clone, Copy)]
enum Kind {
    File,
    Condition,
    Reference,
    AllOf,
    List,
    AnyOf,
    OneOf,
    Input,
}

fn keywords(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::File => &["type", "required", "properties", "additionalProperties", "anyOf", FILE_MARK],
        Kind::Condition => &["type", "required"],
        Kind::Reference => &["$ref", "allOf", FILE_MARK],
        Kind::AllOf => &["allOf", FILE_MARK],
        Kind::List => &["type", "items", "minItems", "maxItems", "uniqueItems"],
        Kind::AnyOf => &["anyOf", FILE_MARK],
        Kind::OneOf => &["oneOf", FILE_MARK],
        Kind::Input => &["type", "properties", "required", "additionalProperties", "minProperties", "maxProperties", "dependentRequired", "$defs", "definitions", "$schema", "$id"],
    }
}

fn empty_text() -> Value {
    json!({ "type": "string", "maxLength": 0 })
}

pub fn path_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": { PATH_MEMBER: { "type": "string", "description": PATH_TEXT } },
        "required": [PATH_MEMBER],
        "additionalProperties": false
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Seg {
    Key(String),
    Index(usize),
}

impl Seg {
    fn key(text: &str) -> Self {
        Seg::Key(text.to_string())
    }

    fn is(&self, text: &str) -> bool {
        matches!(self, Seg::Key(key) if key == text)
    }
}

impl std::fmt::Display for Seg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Seg::Key(key) => f.write_str(key),
            Seg::Index(index) => write!(f, "{index}"),
        }
    }
}

type Place = Vec<Seg>;

fn count_items(place: &[Seg]) -> usize {
    place.iter().filter(|seg| seg.is("items")).count()
}

fn has_items(place: &[Seg]) -> bool {
    place.iter().any(|seg| seg.is("items"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    pub no_name: bool,
    pub no_digest: bool,
}

impl LeftOut {
    fn count(self) -> usize {
        usize::from(self.no_name) + usize::from(self.no_digest)
    }
}

#[derive(Clone, Debug, Default)]
struct FileMark {
    max_size: Option<u64>,
    left_out: LeftOut,
    definition: Option<String>,
    through: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branches {
    pub branch_of: String,
    pub branches: Vec<usize>,
    pub optional: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Marked {
    pub argument: String,
    pub list: bool,
    pub or_list: bool,
    pub optional: bool,
    pub left_out: LeftOut,
    pub max_size: Option<u64>,
    pub items: Option<Branches>,
    pub branch_of: Option<Branches>,
    pub places: Option<Vec<String>>,
    pub null_items: bool,
    pub beside: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hidden {
    pub argument: String,
    pub places: Vec<Place>,
    pub path_object: bool,
    pub other_items: bool,
    pub null_items: bool,
    pub max_size: Option<u64>,
    pub left_out: LeftOut,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Analysis {
    pub marked: Vec<Marked>,
    pub hidden: Vec<Hidden>,
    pub listed: Vec<Marked>,
    pub unfilled: Vec<String>,
    pub every_call: bool,
}

fn obj(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn mark(schema: &Map<String, Value>) -> Option<&Value> {
    schema.get(FILE_MARK).filter(|value| !matches!(value, Value::Null | Value::Bool(false)))
}

fn only_keywords(schema: &Map<String, Value>, kind: Kind) -> bool {
    let allowed = keywords(kind);
    schema.keys().all(|key| {
        allowed.contains(&key.as_str())
            || ANNOTATIONS.contains(&key.as_str())
            || (key.starts_with("x-") && (key != FILE_MARK || mark(schema).is_none()))
    })
}

fn ruled_out(schema: &Map<String, Value>, member: &str) -> bool {
    let Some(properties) = schema.obj_at("properties") else { return false };
    match properties.get(member) {
        Some(value) => *value == Value::Bool(false),
        None => schema.get("additionalProperties") == Some(&Value::Bool(false)),
    }
}

fn loose(schema: &Map<String, Value>) -> bool {
    let additional = schema.get("additionalProperties");
    let Some(properties) = schema.get("properties") else {
        return additional.is_some_and(|value| *value != Value::Bool(true));
    };
    if !properties.is_object() || additional.is_some_and(|value| !value.is_boolean()) {
        return true;
    }
    REQUIRED.iter().any(|member| ruled_out(schema, member))
}

fn left_out(schema: &Map<String, Value>) -> LeftOut {
    LeftOut { no_name: ruled_out(schema, "name"), no_digest: ruled_out(schema, "digest") }
}

fn strings(value: Option<&Value>) -> Option<Vec<&str>> {
    value?.as_array()?.iter().map(Value::as_str).collect()
}

fn is_descriptor_schema(schema: &Map<String, Value>) -> bool {
    let Some(required) = schema.array_at("required") else { return false };
    let required: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
    schema.str_at("type") == Some("object")
        && REQUIRED.iter().all(|member| required.contains(member))
        && required.iter().all(|member| REQUIRED.contains(member) || OPTIONAL.contains(member))
        && !REFERENCES.iter().any(|key| schema.get(*key).is_some_and(Value::is_string))
        && only_keywords(schema, Kind::File)
        && !loose(schema)
        && !OPTIONAL.iter().any(|member| required.contains(member) && ruled_out(schema, member))
        && match schema.get("anyOf") {
            None => true,
            Some(Value::Array(branches)) => branches.iter().any(|branch| {
                let Some(branch) = obj(branch) else { return false };
                only_keywords(branch, Kind::Condition)
                    && branch.get("type").is_none_or(|kind| kind.as_str() == Some("object"))
                    && match branch.get("required") {
                        None => true,
                        Some(list) => strings(Some(list)).is_some_and(|list| {
                            list.iter().all(|member| REQUIRED.contains(member) || (OPTIONAL.contains(member) && !ruled_out(schema, member)))
                        }),
                    }
            }),
            Some(_) => false,
        }
}

fn sole_all_of(schema: &Map<String, Value>) -> Option<&Map<String, Value>> {
    match schema.array_at("allOf") {
        Some(list) if list.len() == 1 => obj(&list[0]),
        _ => None,
    }
}

fn wrapped_ref(schema: &Map<String, Value>) -> Option<&Map<String, Value>> {
    sole_all_of(schema).filter(|inner| inner.len() == 1 && inner.get("$ref").is_some_and(Value::is_string))
}

fn resolve<'a>(reference: &str, root: &'a Map<String, Value>) -> Option<&'a Value> {
    let (table, name) = if let Some(name) = reference.strip_prefix("#/$defs/") {
        ("$defs", name)
    } else if let Some(name) = reference.strip_prefix("#/definitions/") {
        ("definitions", name)
    } else {
        return None;
    };
    if name.is_empty() || name.contains(['/', '~', '%']) {
        return None;
    }
    root.get(table)?.as_object()?.get(name)
}

fn max_size<'a>(marks: impl IntoIterator<Item = Option<&'a Value>>) -> Option<u64> {
    marks
        .into_iter()
        .flatten()
        .filter_map(|mark| mark.get("maxSize"))
        .filter_map(|size| size.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= 9_007_199_254_740_992.0).map(|n| n as u64))
        .min()
}

enum Found {
    Unmarked,
    Untaken,
    File(FileMark),
}

fn find_file(schema: &Value, root: &Map<String, Value>, outer: Option<&Value>) -> Found {
    let Some(node) = obj(schema) else { return if outer.is_none() { Found::Unmarked } else { Found::Untaken } };
    let own = mark(node);
    let reference = wrapped_ref(node).unwrap_or(node).str_at("$ref");
    let Some(reference) = reference else {
        let target = if only_keywords(node, Kind::AllOf) { sole_all_of(node) } else { None }.unwrap_or(node);
        let marks: Vec<&Value> = [own, outer, mark(target)].into_iter().flatten().collect();
        if marks.is_empty() {
            return Found::Unmarked;
        }
        if marks.iter().all(|m| m.is_object()) && is_descriptor_schema(target) {
            return Found::File(FileMark { max_size: max_size(marks.into_iter().map(Some)), left_out: left_out(target), ..Default::default() });
        }
        return if outer.is_none() && (node.contains_key("anyOf") || node.contains_key("oneOf")) { Found::Unmarked } else { Found::Untaken };
    };
    let target = resolve(reference, root);
    let target_mark = target.and_then(obj).and_then(mark);
    if own.is_none() && outer.is_none() && target_mark.is_none() {
        return Found::Unmarked;
    }
    let Some(target) = target.and_then(obj) else { return Found::Untaken };
    if !only_keywords(node, Kind::Reference)
        || (node.contains_key("$ref") && node.contains_key("allOf"))
        || !is_descriptor_schema(target)
        || own.is_some_and(|m| !m.is_object())
        || target_mark.is_some_and(|m| !m.is_object())
    {
        return Found::Untaken;
    }
    let name = reference[2..].to_string();
    Found::File(FileMark {
        max_size: max_size([own, outer, target_mark]),
        left_out: left_out(target),
        definition: target_mark.map(|_| name.clone()),
        through: Some(name),
    })
}

fn nullable_array(kind: Option<&Value>) -> bool {
    matches!(kind.and_then(Value::as_array), Some(list) if list.len() == 2 && list.contains(&json!("array")) && list.contains(&json!("null")))
}

fn is_null_schema(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "null" && schema.is_object(),
        Some(Value::Array(list)) => schema.is_object() && list.len() == 1 && list[0] == "null",
        _ => false,
    }
}

fn is_scalar_schema(schema: &Value) -> bool {
    let Some(node) = obj(schema) else { return false };
    if node.get("$ref").is_some_and(Value::is_string) {
        return false;
    }
    let kinds: Vec<&Value> = match node.get("type") {
        Some(Value::Array(list)) => list.iter().collect(),
        Some(kind) => vec![kind],
        None => vec![&Value::Null],
    };
    !kinds.is_empty() && kinds.iter().all(|kind| kind.as_str().is_some_and(|k| SCALARS.contains(&k)))
}

fn takes_text(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "string",
        Some(Value::Array(list)) => list.contains(&json!("string")),
        _ => false,
    }
}

fn bare_null(schema: &Value) -> bool {
    obj(schema).is_some_and(|node| node.len() == 1 && node.get("type") == Some(&json!("null")))
}

fn plain(schema: &Value, root: &Map<String, Value>, in_list: bool) -> bool {
    let Some(node) = obj(schema) else { return *schema == Value::Bool(false) };
    let reference = if node.contains_key("$ref") { node.get("$ref") } else { wrapped_ref(node).and_then(|inner| inner.get("$ref")) };
    let target = match reference.and_then(Value::as_str) {
        Some(reference) => resolve(reference, root),
        None => Some(schema),
    };
    let Some(target) = target.and_then(obj) else { return false };
    if target.get("$ref").is_some_and(Value::is_string) {
        return false;
    }
    let kinds: Vec<Option<&str>> = match target.get("type") {
        Some(Value::Array(list)) => list.iter().map(Value::as_str).collect(),
        other => vec![other.and_then(Value::as_str)],
    };
    let allowed: Vec<&str> = SCALARS.iter().copied().chain([if in_list { "object" } else { "array" }]).collect();
    if !kinds.is_empty() && kinds.len() <= allowed.len() && kinds.iter().all(|kind| kind.is_some_and(|k| allowed.contains(&k))) {
        return true;
    }
    if in_list {
        target.get("items").and_then(obj).is_some_and(|items| !items.contains_key("allOf"))
            && !target.contains_key("prefixItems")
            && plain(&target["items"], root, false)
    } else {
        target.array_at("required").and_then(|list| list.first()).is_some_and(Value::is_string)
            || (target.get("additionalProperties") == Some(&Value::Bool(false)) && !target.contains_key("patternProperties"))
    }
}

#[derive(Clone, Debug, Default)]
struct Spread {
    files: Vec<(Place, FileMark)>,
    taken: Vec<Place>,
    beside: Vec<Value>,
    beside_items: Vec<Value>,
}

enum Walk {
    Unmarked,
    Untaken,
    Files(Spread),
}

fn spread(schema: &Value, root: &Map<String, Value>, lists: u32, branches: u32, outer: Option<&Value>) -> Walk {
    let found = find_file(schema, root, outer);
    if let Found::File(file) = found {
        return Walk::Files(Spread {
            files: vec![(Vec::new(), file)],
            taken: vec![Vec::new(), vec![Seg::key("allOf"), Seg::Index(0)]],
            ..Default::default()
        });
    }
    let fallback = || if matches!(found, Found::Untaken) { Walk::Untaken } else { Walk::Unmarked };
    let Some(node) = obj(schema) else { return fallback() };
    if matches!(found, Found::Untaken) || node.get("$ref").is_some_and(Value::is_string) || wrapped_ref(node).is_some() {
        return fallback();
    }
    let any_of = node.contains_key("anyOf");
    let nullable = nullable_array(node.get("type"));
    if (node.str_at("type") == Some("array") || nullable) && !any_of {
        let inner = if lists > 0 { spread(node.get("items").unwrap_or(&Value::Null), root, lists - 1, branches, None) } else { fallback() };
        let Walk::Files(inner) = inner else { return inner };
        let nested_beside_null = inner.files.iter().any(|(place, _)| has_items(place)) && inner.beside.iter().any(is_null_schema);
        if !only_keywords(node, Kind::List) || nested_beside_null {
            return Walk::Untaken;
        }
        let prefix = |place: Place| std::iter::once(Seg::key("items")).chain(place).collect::<Place>();
        return Walk::Files(Spread {
            files: inner.files.into_iter().map(|(place, file)| (prefix(place), file)).collect(),
            taken: inner.taken.into_iter().map(prefix).collect(),
            beside: if nullable { vec![json!({ "type": "null" })] } else { Vec::new() },
            beside_items: inner.beside.into_iter().chain(inner.beside_items).collect(),
        });
    }
    let word = if any_of { "anyOf" } else { "oneOf" };
    let list = node.get(word).and_then(Value::as_array);
    if branches == 0 || any_of == node.contains_key("oneOf") || list.is_none_or(Vec::is_empty) {
        return Walk::Unmarked;
    }
    let own = mark(node);
    if own.is_some_and(|m| !m.is_object()) {
        return Walk::Untaken;
    }
    let mut out = Spread { taken: if own.is_none() { Vec::new() } else { vec![Vec::new()] }, ..Default::default() };
    let (mut flat, mut listed) = (0, 0);
    for (index, branch) in list.into_iter().flatten().enumerate() {
        match spread(branch, root, lists, branches - 1, own) {
            Walk::Untaken => return Walk::Untaken,
            Walk::Unmarked => out.beside.push(branch.clone()),
            Walk::Files(inner) => {
                let head = [Seg::key(word), Seg::Index(index)];
                let in_items = inner.files.iter().filter(|(place, _)| has_items(place)).count();
                flat += usize::from(in_items < inner.files.len());
                listed += usize::from(in_items > 0);
                out.files.extend(inner.files.into_iter().map(|(place, file)| (head.iter().cloned().chain(place).collect(), file)));
                out.taken.extend(inner.taken.into_iter().map(|place| head.iter().cloned().chain(place).collect()));
                out.beside.extend(inner.beside);
                out.beside_items.extend(inner.beside_items);
            }
        }
    }
    if out.files.is_empty() {
        return Walk::Unmarked;
    }
    let kind = if any_of { Kind::AnyOf } else { Kind::OneOf };
    if (word == "oneOf" && (flat > 1 || listed > 1)) || !only_keywords(node, kind) { Walk::Untaken } else { Walk::Files(out) }
}

fn group(places: &[Place]) -> BTreeMap<Seg, Vec<Place>> {
    let mut out: BTreeMap<Seg, Vec<Place>> = BTreeMap::new();
    for place in places {
        if let Some((first, rest)) = place.split_first() {
            out.entry(first.clone()).or_default().push(rest.to_vec());
        }
    }
    out
}

struct Scan {
    mark: bool,
    unfollowed: bool,
    references: Vec<String>,
}

fn scan(mut stack: Vec<(Value, Option<Vec<Place>>)>) -> Scan {
    let mut out = Scan { mark: false, unfollowed: false, references: Vec::new() };
    while let Some((value, taken)) = stack.pop() {
        let whole = taken.as_ref().is_some_and(|places| places.iter().any(Vec::is_empty));
        let groups = taken.as_ref().map(|places| group(places));
        let rest = |seg: Seg| groups.as_ref().and_then(|g| g.get(&seg).cloned());
        match value {
            Value::Array(items) => {
                for (index, item) in items.into_iter().enumerate() {
                    stack.push((item, rest(Seg::Index(index))));
                }
            }
            Value::Object(node) => {
                if !whole && mark(&node).is_some() {
                    out.mark = true;
                }
                let wrapped = wrapped_ref(&node).is_some();
                for (key, child) in node {
                    if let Value::String(reference) = &child {
                        if REFERENCES.contains(&key.as_str()) {
                            if !reference.starts_with("#/$defs/") && !reference.starts_with("#/definitions/") {
                                out.unfollowed = true;
                            } else if !(whole && key == "$ref") {
                                out.references.push(reference[2..].to_string());
                            }
                        }
                    }
                    if whole && key == "allOf" && wrapped {
                        continue;
                    }
                    let taken = rest(Seg::Key(key));
                    stack.push((child, taken));
                }
            }
            _ => {}
        }
    }
    out
}

fn fewest(files: &[&FileMark]) -> Option<LeftOut> {
    let mut best: Option<LeftOut> = None;
    for file in files {
        if best.is_none_or(|current| file.left_out.count() < current.count()) {
            best = Some(file.left_out);
        }
    }
    best
}

struct Part {
    argument: Option<String>,
    definition: Option<String>,
    value: Value,
    taken: Option<Vec<Place>>,
    reaches: bool,
}

fn percent_decode(text: &str, keep_reserved: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        let hex = text.get(at + 1..at + 3)?;
        let byte = u8::from_str_radix(hex, 16).ok()?;
        if keep_reserved && byte.is_ascii() && b";/?:@&=+$,#".contains(&byte) {
            out.extend_from_slice(&bytes[at..at + 3]);
        } else {
            out.push(byte);
        }
        at += 3;
    }
    String::from_utf8(out).ok()
}

pub fn analyze(schema: &Value) -> Analysis {
    let empty = Analysis::default();
    // The scan: depth, size, and whether the path member appears anywhere.
    let mut mentions_path_member = false;
    if schema.is_object() || schema.is_array() {
        let mut stack = vec![(schema, 1usize)];
        let mut nodes = 1;
        while let Some((node, level)) = stack.pop() {
            if level > MAX_DEPTH {
                return empty;
            }
            if let Some(map) = node.as_object() {
                mentions_path_member |= map.contains_key(PATH_MEMBER);
            }
            let children: Box<dyn Iterator<Item = &Value>> = match node {
                Value::Array(items) => Box::new(items.iter()),
                Value::Object(map) => Box::new(map.values()),
                _ => Box::new(std::iter::empty()),
            };
            for child in children {
                mentions_path_member |= child.as_str() == Some(PATH_MEMBER);
                if child.is_object() || child.is_array() {
                    nodes += 1;
                    if nodes > MAX_NODES {
                        return empty;
                    }
                    stack.push((child, level + 1));
                }
            }
        }
    }
    let empty_root = Map::new();
    let root = obj(schema).unwrap_or(&empty_root);
    let mut parts: Vec<Part> = Vec::new();
    let part = |argument: Option<String>, definition: Option<String>, value: Value| Part { argument, definition, value, taken: None, reaches: false };
    match obj(schema) {
        Some(map) => {
            let mut rest = map.clone();
            let properties = rest.remove("properties");
            let defs = rest.remove("$defs");
            let definitions = rest.remove("definitions");
            parts.push(part(None, None, Value::Object(rest)));
            for (table, value) in [("properties", properties), ("$defs", defs), ("definitions", definitions)] {
                match value {
                    Some(Value::Object(entries)) => {
                        for (name, entry) in entries {
                            if table == "properties" {
                                parts.push(part(Some(name), None, entry));
                            } else {
                                parts.push(part(None, Some(format!("{table}/{name}")), entry));
                            }
                        }
                    }
                    other => parts.push(part(None, None, other.unwrap_or(Value::Null))),
                }
            }
        }
        None => parts.push(part(None, None, schema.clone())),
    }
    let mut marked: Vec<Marked> = Vec::new();
    let mut hidden: Vec<Hidden> = Vec::new();
    let mut listed: Vec<Marked> = Vec::new();
    let mut definitions_taken: HashSet<String> = HashSet::new();
    let mut nested_lists = false;
    let mut untaken = match obj(schema) {
        None => true,
        Some(map) => map.get("type").is_some_and(|kind| kind.as_str() != Some("object")) || !only_keywords(map, Kind::Input),
    };
    if !untaken {
        for index in 0..parts.len() {
            let (Some(argument), Some(_)) = (parts[index].argument.clone(), obj(&parts[index].value)) else { continue };
            let value = parts[index].value.clone();
            let found = match spread(&value, root, 2, 8, None) {
                Walk::Unmarked => continue,
                Walk::Untaken => {
                    untaken = true;
                    break;
                }
                Walk::Files(found) => found,
            };
            let files: Vec<&FileMark> = found.files.iter().map(|(_, file)| file).collect();
            let places: Vec<&Place> = found.files.iter().map(|(place, _)| place).collect();
            let depths: Vec<usize> = places.iter().map(|place| count_items(place)).collect();
            let all_lists = depths.iter().all(|d| *d > 0);
            let some_lists = !all_lists && depths.iter().any(|d| *d > 0);
            let depth = depths.iter().copied().find(|d| *d > 0).unwrap_or(0);
            let flat_left: Vec<&FileMark> = files.iter().zip(&places).filter(|(_, place)| !has_items(place)).map(|(file, _)| *file).collect();
            let listed_left: Vec<&FileMark> = files.iter().zip(&places).filter(|(_, place)| has_items(place)).map(|(file, _)| *file).collect();
            let (flat_out, list_out) = (fewest(&flat_left), fewest(&listed_left));
            let first_through = &files[0].through;
            if files.iter().any(|file| file.through != *first_through)
                || depths.iter().any(|d| *d > 0 && *d != depth)
                || (some_lists && flat_out != list_out)
            {
                untaken = true;
                break;
            }
            let leaves = flat_out.or(list_out).unwrap_or_default();
            let mut entry = Marked {
                argument: argument.clone(),
                list: all_lists,
                or_list: some_lists,
                optional: found.beside.iter().any(is_null_schema),
                left_out: leaves,
                ..Default::default()
            };
            let first = places.first().map(|place| place.as_slice()).unwrap_or_default();
            let (z0, z1) = (first.first(), first.get(1));
            let z = if z0.is_some_and(|seg| seg.is("items")) { z1 } else { z0 };
            let indexes: Vec<usize> = places.iter().flat_map(|place| place.iter().filter_map(|seg| if let Seg::Index(i) = seg { Some(*i) } else { None })).collect();
            let null_items = found.beside_items.iter().any(is_null_schema);
            let two_branch_null = value.array_at("anyOf").is_some_and(|list| list.len() == 2 && list.iter().any(bare_null));
            if some_lists || depth > 1 || indexes.len() > places.len() {
                entry.places = Some(places.iter().map(|place| place.iter().map(|seg| format!("/{seg}")).collect::<String>()).collect());
                entry.null_items = null_items;
            } else if let Some(word) = z.filter(|seg| seg.is("anyOf") || seg.is("oneOf")).filter(|_| !two_branch_null) {
                let branches = Branches { branch_of: word.to_string(), branches: indexes.clone(), optional: false };
                if z0.is_some_and(|seg| seg.is("items")) {
                    entry.items = Some(Branches { optional: null_items, ..branches });
                } else {
                    entry.branch_of = Some(branches);
                }
            }
            listed.push(Marked { argument: argument.clone(), ..entry.clone() });
            let others: Vec<&Value> = found.beside.iter().filter(|schema| !is_null_schema(schema)).collect();
            let max = files.iter().filter_map(|file| file.max_size).min();
            if depth > 1 {
                nested_lists = true;
            } else if found.beside_items.iter().all(is_null_schema)
                && (others.is_empty() || (all_lists && others.iter().all(|s| is_scalar_schema(s)) && others.iter().any(|s| takes_text(s))))
            {
                marked.push(Marked {
                    max_size: max,
                    beside: (!others.is_empty()).then(|| found.beside.clone()),
                    ..entry.clone()
                });
            } else {
                let path_object = !mentions_path_member
                    && found.beside_items.iter().all(|s| plain(s, root, false))
                    && found.beside.iter().all(|s| (all_lists || plain(s, root, false)) && (depth == 0 || plain(s, root, true)));
                hidden.push(if path_object {
                    Hidden {
                        argument: argument.clone(),
                        places: places.iter().map(|p| (*p).clone()).collect(),
                        path_object: true,
                        other_items: !found.beside_items.iter().all(is_null_schema),
                        null_items,
                        max_size: max,
                        left_out: leaves,
                    }
                } else {
                    Hidden { argument: argument.clone(), places: places.iter().map(|p| (*p).clone()).collect(), ..Default::default() }
                });
            }
            parts[index].taken = Some(found.taken.clone());
            for file in &files {
                if let Some(definition) = &file.definition {
                    definitions_taken.insert(definition.clone());
                }
            }
        }
    }
    if !untaken && !listed.is_empty() {
        let stack: Vec<(Value, Option<Vec<Place>>)> = parts
            .iter()
            .map(|part| {
                let whole = part.definition.as_ref().is_some_and(|d| definitions_taken.contains(d));
                (part.value.clone(), if whole { Some(vec![Vec::new()]) } else { part.taken.clone() })
            })
            .collect();
        let found = scan(stack);
        untaken = found.mark
            || found.unfollowed
            || found.references.iter().any(|reference| {
                let second = reference.find('/').and_then(|first| reference[first + 1..].find('/').map(|at| at + first + 1));
                let head = second.map_or(reference.as_str(), |at| &reference[..at]);
                reference.contains(['~', '%']) || definitions_taken.contains(head)
            });
        listed.sort_by(|a, b| by_code_point(&a.argument, &b.argument));
        if !untaken && !nested_lists {
            marked.sort_by(|a, b| by_code_point(&a.argument, &b.argument));
            hidden.sort_by(|a, b| by_code_point(&a.argument, &b.argument));
            return Analysis { marked, hidden, listed, unfilled: Vec::new(), every_call: false };
        }
    }
    // What the analysis cannot follow: every part a mark reaches.
    let mut referrers: HashMap<String, Vec<usize>> = HashMap::new();
    let mut reaching: Vec<usize> = Vec::new();
    let mut any_mark = false;
    for index in 0..parts.len() {
        let found = scan(vec![(parts[index].value.clone(), None)]);
        any_mark |= found.mark;
        parts[index].reaches = found.mark || found.unfollowed;
        for reference in &found.references {
            let mut split = reference.splitn(3, '/');
            let (table, name) = (split.next().unwrap_or_default(), split.next().unwrap_or_default());
            let spellings = (|| {
                let whole = percent_decode(reference, false)?;
                Some(vec![
                    name.to_string(),
                    percent_decode(name, true)?,
                    percent_decode(name, false)?,
                    whole.splitn(3, '/').nth(1).unwrap_or_default().to_string(),
                ])
            })();
            let Some(spellings) = spellings else {
                parts[index].reaches = true;
                continue;
            };
            let unique: HashSet<String> = spellings.into_iter().collect();
            for spelling in unique {
                let key = format!("{table}/{}", spelling.replace("~1", "/").replace("~0", "~"));
                referrers.entry(key).or_default().push(index);
            }
        }
        if parts[index].reaches {
            reaching.push(index);
        }
    }
    if !any_mark {
        return empty;
    }
    while let Some(index) = reaching.pop() {
        let Some(definition) = parts[index].definition.clone() else { continue };
        for &referrer in referrers.get(&definition).map(Vec::as_slice).unwrap_or_default() {
            if !parts[referrer].reaches {
                parts[referrer].reaches = true;
                reaching.push(referrer);
            }
        }
    }
    let mut unfilled: Vec<String> = parts.iter().filter(|part| part.reaches).filter_map(|part| part.argument.clone()).collect();
    unfilled.sort_by(|a, b| by_code_point(a, b));
    Analysis {
        marked: Vec::new(),
        hidden: Vec::new(),
        listed: if untaken { Vec::new() } else { listed },
        unfilled,
        every_call: parts.iter().any(|part| part.reaches && part.argument.is_none() && part.definition.is_none()),
    }
}

fn by_code_point(a: &str, b: &str) -> Ordering {
    a.cmp(b)
}

fn list_limits(schema: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(node) = schema.and_then(obj) {
        for key in ["minItems", "maxItems"] {
            if let Some(n) = node.get(key).filter(|v| v.is_number()) {
                out.insert(key.into(), n.clone());
            }
        }
        if let Some(unique) = node.get("uniqueItems").filter(|v| v.is_boolean()) {
            out.insert("uniqueItems".into(), unique.clone());
        }
    }
    out
}

fn list_schema(schema: &Value) -> Option<&Value> {
    let node = obj(schema)?;
    if node.str_at("type") == Some("array") || nullable_array(node.get("type")) {
        return Some(schema);
    }
    node.get("anyOf").or_else(|| node.get("oneOf")).and_then(Value::as_array)?.iter().find_map(list_schema)
}

fn without_files(schema: &Value, places: &[Place]) -> Option<Value> {
    let node = obj(schema)?;
    let first = places.first()?.first()?.clone();
    let Seg::Key(key) = &first else { return None };
    let child = node.get(key)?;
    let rest = group(places).remove(&first).unwrap_or_default();
    if let Value::Array(items) = child {
        let by_index = group(&rest);
        let kept: Vec<Value> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match by_index.get(&Seg::Index(index)) {
                Some(inner) => without_files(item, inner),
                None => Some(item.clone()),
            })
            .collect();
        if kept.is_empty() {
            return None;
        }
        let mut out = node.clone();
        out.insert(key.clone(), Value::Array(kept));
        return Some(Value::Object(out));
    }
    match without_files(child, &rest) {
        Some(inner) => {
            let mut out = node.clone();
            out.insert(key.clone(), inner);
            Some(Value::Object(out))
        }
        None if nullable_array(node.get("type")) => Some(json!({ "type": "null" })),
        None => None,
    }
}

fn with_path_objects(schema: &Value, places: &[Place]) -> Option<Value> {
    let node = obj(schema)?;
    let first = places.first().and_then(|place| place.first())?.clone();
    let Seg::Key(key) = &first else { return None };
    let child = node.get(key).cloned().unwrap_or(Value::Null);
    let rest = group(places).remove(&first).unwrap_or_default();
    let mut others = node.clone();
    others.remove(key);
    others.remove(FILE_MARK);
    if let Value::Array(items) = &child {
        let by_index = group(&rest);
        let mut branches: Vec<Value> = Vec::new();
        let mut path_object_seen = false;
        let mut push = |value: Option<Value>, branches: &mut Vec<Value>| match value {
            None if path_object_seen => {}
            None => {
                path_object_seen = true;
                branches.push(path_object_schema());
            }
            Some(value) => branches.push(value),
        };
        for (index, item) in items.iter().enumerate() {
            if let Some(inner) = by_index.get(&Seg::Index(index)) {
                push(with_path_objects(item, inner), &mut branches);
            }
        }
        for (index, item) in items.iter().enumerate() {
            if !by_index.contains_key(&Seg::Index(index)) {
                branches.push(item.clone());
            }
        }
        if branches.len() == 1 {
            return branches.pop();
        }
        others.insert("anyOf".into(), Value::Array(branches));
        return Some(Value::Object(others));
    }
    match with_path_objects(&child, &rest) {
        None => {
            let mut out = list_limits(Some(schema));
            if let Some(kind) = node.get("type") {
                out.insert("type".into(), kind.clone());
            }
            out.insert("items".into(), path_object_schema());
            Some(Value::Object(out))
        }
        Some(inner) => {
            others.insert(key.clone(), inner);
            Some(Value::Object(others))
        }
    }
}

fn text_or_texts(schema: &Value) -> bool {
    match schema.str_at("type") {
        Some("string") => schema.is_object(),
        Some("array") => schema.get("items").and_then(obj).is_some_and(|items| items.get("type") == Some(&json!("string"))),
        _ => false,
    }
}

pub fn rewrite(schema: &Value, marked: &[Marked], hidden: &[Hidden]) -> Value {
    let Some(node) = obj(schema) else { return schema.clone() };
    let Some(properties) = node.obj_at("properties") else { return schema.clone() };
    if marked.is_empty() && hidden.is_empty() {
        return schema.clone();
    }
    let mut properties = properties.clone();
    for entry in hidden {
        let Some(original) = properties.get(&entry.argument).cloned() else { continue };
        if !original.is_object() {
            continue;
        }
        let changed = if entry.path_object {
            Some(with_path_objects(&original, &entry.places).unwrap_or_else(path_object_schema))
        } else {
            without_files(&original, &entry.places)
        };
        let Some(Value::Object(mut changed)) = changed else { continue };
        changed.remove("description");
        let lead = original.str_at("description").map_or_else(String::new, |d| format!("{d} "));
        let branches: Vec<Value> = match changed.get("anyOf") {
            Some(Value::Array(list)) => list.clone(),
            _ => vec![Value::Object(changed.clone())],
        };
        let mut out = if !entry.path_object || branches.iter().any(text_or_texts) {
            changed.clone()
        } else {
            let mut out = if changed.get("anyOf").is_some_and(Value::is_array) { changed.clone() } else { Map::new() };
            out.insert("anyOf".into(), Value::Array(branches.into_iter().chain([empty_text()]).collect()));
            out
        };
        out.insert("description".into(), json!(format!("{lead}{}", if entry.path_object { PATH_OBJECT_DESCRIPTION } else { NOT_HERE_TEXT })));
        properties.insert(entry.argument.clone(), Value::Object(out));
    }
    for entry in marked {
        let original = properties.get(&entry.argument).cloned().unwrap_or(Value::Null);
        let description = format!(
            "{}{}{PATH_TEXT}",
            original.get("description").and_then(Value::as_str).map_or_else(String::new, |d| format!("{d} ")),
            if entry.beside.is_some() { format!("{LIST_TEXT} ") } else { String::new() }
        );
        let mut shapes: Vec<Value> = if entry.list { Vec::new() } else { vec![json!({ "type": "string" })] };
        if entry.list || entry.or_list {
            let mut list = list_limits(list_schema(&original));
            list.insert("type".into(), json!("array"));
            list.insert("items".into(), json!({ "type": "string" }));
            let nullable = entry.items.as_ref().is_some_and(|items| items.optional) || entry.null_items;
            let list = Value::Object(list);
            shapes.push(list.clone());
            if nullable {
                let mut with_null = list;
                with_null["items"] = json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] });
                shapes.push(with_null);
            }
        }
        let beside: Vec<Value> = entry.beside.clone().unwrap_or_else(|| if entry.optional { vec![json!({ "type": "null" })] } else { Vec::new() });
        let shape = if shapes.len() + beside.len() > 1 {
            json!({ "anyOf": shapes.into_iter().chain(beside).collect::<Vec<_>>(), "description": description })
        } else {
            let mut only = shapes.into_iter().next().and_then(|v| v.as_object().cloned()).unwrap_or_default();
            only.insert("description".into(), json!(description));
            Value::Object(only)
        };
        properties.insert(entry.argument.clone(), shape);
    }
    let mut out = node.clone();
    out.insert("properties".into(), Value::Object(properties));
    for table in ["$defs", "definitions"] {
        if let Some(entries) = node.get(table).and_then(Value::as_object) {
            let kept: Map<String, Value> =
                entries.iter().filter(|(_, entry)| obj(entry).is_none_or(|e| mark(e).is_none())).map(|(k, v)| (k.clone(), v.clone())).collect();
            out.insert(table.into(), Value::Object(kept));
        }
    }
    Value::Object(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedPath {
    pub argument: String,
    pub index: Option<usize>,
    pub path: String,
    pub max_size: Option<u64>,
    pub left_out: LeftOut,
}

fn path_like(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty() && !text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:")))
}

pub fn path_object_path(value: &Value) -> Option<&str> {
    let node = obj(value).filter(|node| node.len() == 1)?;
    path_like(node.get(PATH_MEMBER)?)
}

pub fn holds_path_object(value: &Value) -> bool {
    let mut stack: Vec<Value> = vec![value.clone()];
    let mut budget = MAX_SCAN;
    while let Some(item) = stack.pop() {
        match item {
            Value::String(text) => {
                let unescaped = decode_u_escapes(&text);
                if unescaped.contains(PATH_MEMBER) && unescaped.trim_start().starts_with(['[', '{']) {
                    match serde_json::from_str::<Value>(&text) {
                        Ok(parsed) => stack.push(parsed),
                        Err(_) => return true,
                    }
                }
            }
            Value::Array(items) => {
                for child in items {
                    if budget == 0 {
                        return true;
                    }
                    budget -= 1;
                    stack.push(child);
                }
            }
            Value::Object(map) => {
                if map.contains_key(PATH_MEMBER) {
                    return true;
                }
                for (_, child) in map {
                    if budget == 0 {
                        return true;
                    }
                    budget -= 1;
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    false
}

fn decode_u_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\\u").or_else(|| rest.find("\\U")) {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 2..at + 6).filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())).and_then(|hex| u32::from_str_radix(hex, 16).ok());
        match code.and_then(char::from_u32) {
            Some(ch) => {
                out.push(ch);
                rest = &rest[at + 6..];
            }
            None => {
                out.push_str(&rest[at..at + 2]);
                rest = &rest[at + 2..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn named_paths(arguments: &Map<String, Value>, marked: &[Marked], hidden: &[Hidden]) -> Result<Vec<NamedPath>, String> {
    let mut out = Vec::new();
    for entry in marked {
        let Some(value) = arguments.get(&entry.argument) else { continue };
        let is_list = value.is_array();
        if (value.is_null() && entry.optional) || (entry.beside.is_some() && !(value.is_object() || value.is_array())) {
            continue;
        }
        if if is_list { !entry.list && !entry.or_list } else { entry.list } {
            return Err(entry.argument.clone());
        }
        let items: Vec<&Value> = if let Value::Array(items) = value { items.iter().collect() } else { vec![value] };
        for (index, item) in items.into_iter().enumerate() {
            if is_list && (entry.items.as_ref().is_some_and(|i| i.optional) || entry.null_items) && item.is_null() {
                continue;
            }
            let Some(path) = path_like(item) else { return Err(entry.argument.clone()) };
            out.push(NamedPath {
                argument: entry.argument.clone(),
                index: is_list.then_some(index),
                path: path.to_string(),
                max_size: entry.max_size,
                left_out: entry.left_out,
            });
        }
    }
    for entry in hidden {
        let Some(value) = arguments.get(&entry.argument).filter(|_| entry.path_object) else { continue };
        if !holds_path_object(value) {
            continue;
        }
        let is_list = value.is_array();
        if !entry.places.iter().any(|place| has_items(place) == is_list) {
            return Err(entry.argument.clone());
        }
        let items: Vec<&Value> = if let Value::Array(items) = value { items.iter().collect() } else { vec![value] };
        for (index, item) in items.into_iter().enumerate() {
            match path_object_path(item) {
                Some(path) => out.push(NamedPath {
                    argument: entry.argument.clone(),
                    index: is_list.then_some(index),
                    path: path.to_string(),
                    max_size: entry.max_size,
                    left_out: entry.left_out,
                }),
                None if holds_path_object(item) || !(entry.other_items || (entry.null_items && item.is_null())) => {
                    return Err(entry.argument.clone());
                }
                None => {}
            }
        }
    }
    Ok(out)
}

pub fn without_path_objects(value: &Value) -> Option<Value> {
    match value {
        Value::Array(items) => Some(Value::Array(items.iter().filter(|item| path_object_path(item).is_none()).cloned().collect())),
        other => path_object_path(other).is_none().then(|| other.clone()),
    }
}

pub fn first_given<'a>(arguments: &Map<String, Value>, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    names.into_iter().find(|name| match arguments.get(*name) {
        None | Some(Value::Null) => false,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    })
}

pub fn fills_files(schema: &Value, arguments: &Map<String, Value>) -> bool {
    let analysis = analyze(schema);
    let names = analysis
        .marked
        .iter()
        .map(|m| m.argument.as_str())
        .chain(analysis.unfilled.iter().map(String::as_str))
        .chain(analysis.hidden.iter().map(|h| h.argument.as_str()));
    first_given(arguments, names).is_some()
}

pub fn holds_descriptor<'a>(arguments: &Map<String, Value>, marked: &'a [Marked]) -> Option<&'a str> {
    marked
        .iter()
        .find(|entry| {
            let value = arguments.get(&entry.argument).cloned().unwrap_or(Value::Null);
            let items = if let Value::Array(items) = value { items } else { vec![value] };
            items.iter().any(|item| obj(item).is_some_and(|node| REQUIRED.iter().all(|member| node.contains_key(*member))))
        })
        .map(|entry| entry.argument.as_str())
}

pub fn holds_path_objects<'a>(arguments: &Map<String, Value>, hidden: &'a [Hidden]) -> Option<&'a str> {
    hidden
        .iter()
        .find(|entry| entry.path_object && arguments.get(&entry.argument).is_some_and(holds_path_object))
        .map(|entry| entry.argument.as_str())
}

pub fn is_descriptor(value: &Value, digest_optional: bool) -> bool {
    let Some(node) = obj(value) else { return false };
    let text_or_absent = |key: &str| node.get(key).is_none_or(Value::is_string);
    node.get("id").is_some_and(Value::is_string)
        && node.get("mimeType").is_some_and(Value::is_string)
        && node.get("size").is_some_and(Value::is_number)
        && text_or_absent("name")
        && text_or_absent("data")
        && match node.get("digest") {
            None => digest_optional,
            Some(digest) => digest.get("algorithm").is_some_and(Value::is_string) && digest.get("value").is_some_and(Value::is_string),
        }
}

fn property_names(schema: &Value, keep: impl Fn(&Value) -> bool) -> Vec<String> {
    schema.obj_at("properties")
        .map(|properties| properties.iter().filter(|(_, value)| keep(value)).map(|(name, _)| name.clone()).collect())
        .unwrap_or_default()
}

fn description(schema: &Value) -> Option<&str> {
    schema.str_at("description")
}

fn is_list_beside(schema: &Value) -> bool {
    let ends = description(schema).is_some_and(|d| d.ends_with(&format!("{LIST_TEXT} {PATH_TEXT}")));
    let branches = schema.array_at("anyOf");
    ends && branches.is_some_and(|list| {
        list.first().is_some_and(|first| text_or_texts(first) && first.get("type") == Some(&json!("array"))) && list[1..].iter().any(takes_text)
    })
}

fn has_path_object(schema: &Value, depth: u32) -> bool {
    let Some(node) = obj(schema).filter(|_| depth > 0) else { return false };
    let member = node.get("properties").and_then(|p| p.get(PATH_MEMBER));
    member.is_some_and(|m| m.is_object() && description(m) == Some(PATH_TEXT))
        || node.get("items").is_some_and(|items| has_path_object(items, depth - 1))
        || node.array_at("anyOf").is_some_and(|list| list.iter().any(|s| has_path_object(s, depth - 1)))
}

fn is_path_object_argument(schema: &Value) -> bool {
    description(schema).is_some_and(|d| d.ends_with(PATH_OBJECT_DESCRIPTION)) && has_path_object(schema, 12)
}

pub fn path_arguments(schema: &Value) -> Vec<String> {
    property_names(schema, |value| {
        value.is_object()
            && description(value).is_some_and(|d| d.ends_with(PATH_TEXT))
            && !is_list_beside(value)
            && !is_path_object_argument(value)
            && (text_or_texts(value) || value.array_at("anyOf").is_some_and(|list| list.iter().any(text_or_texts)))
    })
}

pub fn list_beside_arguments(schema: &Value) -> Vec<String> {
    property_names(schema, is_list_beside)
}

pub fn path_object_arguments(schema: &Value) -> Vec<String> {
    property_names(schema, is_path_object_argument)
}

pub fn any_text(value: &Value, accept: impl Fn(&str) -> bool, into_objects: bool) -> bool {
    let mut stack = vec![value];
    let mut budget = MAX_STRINGS;
    while let Some(item) = stack.pop() {
        match item {
            Value::String(text) if accept(text) => return true,
            Value::Array(items) => {
                for child in items {
                    if budget == 0 {
                        return true;
                    }
                    budget -= 1;
                    stack.push(child);
                }
            }
            Value::Object(map) if into_objects => {
                for (key, child) in map {
                    if accept(key) || budget == 0 {
                        return true;
                    }
                    budget -= 1;
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor_schema() -> Value {
        json!({
            "type": "object",
            "x-mcp-file": { "maxSize": 1000 },
            "required": ["id", "mimeType", "size"],
            "properties": { "id": {"type": "string"}, "mimeType": {"type": "string"}, "size": {"type": "integer"}, "name": {"type": "string"} }
        })
    }

    #[test]
    fn a_marked_argument_becomes_a_path_and_a_list_a_list_of_paths() {
        let schema = json!({
            "type": "object",
            "properties": {
                "doc": descriptor_schema(),
                "docs": { "type": "array", "items": descriptor_schema() },
                "title": { "type": "string" }
            }
        });
        let analysis = analyze(&schema);
        assert_eq!(analysis.marked.iter().map(|m| m.argument.as_str()).collect::<Vec<_>>(), ["doc", "docs"]);
        assert!(analysis.marked[1].list);
        assert_eq!(analysis.marked[0].max_size, Some(1000));
        let shown = rewrite(&schema, &analysis.marked, &analysis.hidden);
        assert_eq!(shown["properties"]["doc"], json!({ "type": "string", "description": PATH_TEXT }));
        assert_eq!(shown["properties"]["docs"], json!({ "type": "array", "items": { "type": "string" }, "description": PATH_TEXT }));
        let mut args = Map::new();
        args.insert("docs".into(), json!(["/a", "/b"]));
        let paths = named_paths(&args, &analysis.marked, &analysis.hidden).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1].index, Some(1));
        args.insert("doc".into(), json!(["/x"]));
        assert_eq!(named_paths(&args, &analysis.marked, &analysis.hidden), Err("doc".into()));
    }

    #[test]
    fn a_mark_the_analysis_cannot_follow_leaves_its_argument_unfilled() {
        let schema = json!({
            "type": "object",
            "properties": { "odd": { "type": "object", "x-mcp-file": {}, "required": ["id"] } }
        });
        let analysis = analyze(&schema);
        assert!(analysis.marked.is_empty());
        assert_eq!(analysis.unfilled, ["odd"]);
    }

    #[test]
    fn path_objects_are_found_in_json_text() {
        assert!(holds_path_object(&json!("{\"local_file_path\": \"/a\"}")));
        assert_eq!(path_object_path(&json!({ "local_file_path": "/a" })), Some("/a"));
        assert_eq!(path_object_path(&json!({ "local_file_path": "data:x" })), None);
    }
}
