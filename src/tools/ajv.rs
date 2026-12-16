use std::collections::HashSet;

use jsonschema::error::{TypeKind, ValidationErrorKind};
use jsonschema::ValidationError;
use serde_json::Value;

struct AjvError {
    instance_path: String,
    schema_path: String,
    message: String,
    detail: Option<String>,
    order: Vec<u32>,
}

pub struct Draft7 {
    validator: jsonschema::Validator,
    schema: Value,
}

static META_SCHEMA: std::sync::LazyLock<jsonschema::Validator> = std::sync::LazyLock::new(|| {
    jsonschema::draft7::options()
        .should_validate_formats(false)
        .build(&serde_json::json!({"$ref": "http://json-schema.org/draft-07/schema#"}))
        .expect("the draft-07 meta-schema is built in")
});

impl Draft7 {
    pub fn new(schema: &Value) -> Result<Self, String> {
        if too_large(schema, &mut 100_000, 0) {
            return Err("schema too large".into());
        }
        if schema.get("$async").is_some_and(truthy) {
            return Err("$async schemas are not supported".into());
        }
        let meta: Vec<AjvError> = flatten_all(META_SCHEMA.iter_errors(schema), None);
        if !meta.is_empty() {
            return Err(errors_text(&meta));
        }
        let mut compile = Compile { root: schema, visited: HashSet::new() };
        if let Some(error) = compile.node(schema, String::new()) {
            return Err(error);
        }
        let validator = jsonschema::draft7::options()
            .should_validate_formats(false)
            .build(schema)
            .map_err(|error| error.to_string())?;
        Ok(Draft7 { validator, schema: schema.clone() })
    }

    pub fn check(&self, instance: &Value) -> Option<String> {
        let errors = flatten_all(self.validator.iter_errors(instance), Some(&self.schema));
        (!errors.is_empty()).then(|| {
            errors.iter().map(|error| {
                let path = if error.instance_path.is_empty() { "root" } else { error.instance_path.as_str() };
                format!("{path}: {}{}", error.message, error.detail.as_deref().unwrap_or_default())
            }).collect::<Vec<_>>().join(", ")
        })
    }
}

fn too_large(value: &Value, budget: &mut i64, depth: u32) -> bool {
    *budget -= 1;
    if *budget < 0 || depth > 10_000 {
        return true;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| too_large(item, budget, depth + 1)),
        Value::Object(members) => members.values().any(|member| too_large(member, budget, depth + 1)),
        _ => false,
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn errors_text(errors: &[AjvError]) -> String {
    errors.iter().map(|error| format!("data{} {}", error.instance_path, error.message)).collect::<Vec<_>>().join(", ")
}

fn flatten_all<'a>(errors: impl Iterator<Item = ValidationError<'a>>, schema: Option<&Value>) -> Vec<AjvError> {
    let mut out = Vec::new();
    for error in errors {
        flatten(&error, schema, &mut out);
    }
    add_if_errors(&mut out, schema);
    out.sort_by(|a, b| a.order.cmp(&b.order));
    out
}

fn flatten(error: &ValidationError<'_>, schema: Option<&Value>, out: &mut Vec<AjvError>) {
    let instance_path = error.instance_path.as_str().to_owned();
    let schema_path = error.schema_path.as_str();
    let order = order_of(schema_path, schema);
    let node = |keyword: &str| {
        schema.and_then(|schema| schema.pointer(schema_path.strip_suffix(keyword).unwrap_or(schema_path).trim_end_matches('/')))
    };
    let instance = error.instance.as_ref();
    let push = |out: &mut Vec<AjvError>, message: String, detail: Option<String>, last: bool| {
        let mut order = order.clone();
        if last {
            order.push(u32::MAX);
        }
        out.push(AjvError { instance_path: instance_path.clone(), schema_path: schema_path.to_owned(), message, detail, order });
    };
    let got = |count: usize| Some(format!(" (got {count})"));
    match &error.kind {
        ValidationErrorKind::Type { kind } => {
            let named = node("/type").and_then(|node| node.get("type")).map(|types| match types {
                Value::Array(list) => list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
                other => other.as_str().unwrap_or_default().to_owned(),
            });
            let names = named.unwrap_or_else(|| match kind {
                TypeKind::Single(single) => single.to_string(),
                TypeKind::Multiple(set) => set.iter().map(|kind| kind.to_string()).collect::<Vec<_>>().join(","),
            });
            push(out, format!("must be {names}"), None, false);
        }
        ValidationErrorKind::Required { property } => {
            // A draft-07 property-list dependency fails as `dependencies`:
            // one error per missing property, naming the whole list.
            let dependency = dependency_list(schema_path, schema);
            let message = match dependency {
                Some((owner, deps)) => format!(
                    "must have {} {} when property {owner} is present",
                    if deps.len() == 1 { "property" } else { "properties" },
                    deps.join(", "),
                ),
                None => {
                    let property = property.as_str().map(str::to_owned).unwrap_or_else(|| property.to_string());
                    format!("must have required property '{property}'")
                }
            };
            push(out, message, None, false);
        }
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            for property in unexpected {
                let shown = if property.chars().count() > 80 {
                    format!("{}\u{2026}", property.chars().take(80).collect::<String>())
                } else {
                    property.clone()
                };
                push(out, "must NOT have additional properties".into(), Some(format!(" ('{shown}' is not allowed)")), false);
            }
        }
        ValidationErrorKind::Enum { options } => {
            push(out, "must be equal to one of the allowed values".into(), shown_value(options).map(|text| format!(": {text}")), false);
        }
        ValidationErrorKind::Constant { expected_value } => {
            push(out, "must be equal to constant".into(), shown_value(expected_value).map(|text| format!(": {text}")), false);
        }
        ValidationErrorKind::MaxLength { limit } => {
            let count = instance.as_str().map(|text| text.chars().count());
            push(out, format!("must NOT have more than {limit} characters"), count.and_then(got), false);
        }
        ValidationErrorKind::MinLength { limit } => {
            let count = instance.as_str().map(|text| text.chars().count());
            push(out, format!("must NOT have fewer than {limit} characters"), count.and_then(got), false);
        }
        ValidationErrorKind::MaxItems { limit } => {
            push(out, format!("must NOT have more than {limit} items"), instance.as_array().map(Vec::len).and_then(got), false);
        }
        ValidationErrorKind::MinItems { limit } => {
            push(out, format!("must NOT have fewer than {limit} items"), instance.as_array().map(Vec::len).and_then(got), false);
        }
        ValidationErrorKind::MaxProperties { limit } => {
            push(out, format!("must NOT have more than {limit} properties"), instance.as_object().map(|map| map.len()).and_then(got), false);
        }
        ValidationErrorKind::MinProperties { limit } => {
            push(out, format!("must NOT have fewer than {limit} properties"), instance.as_object().map(|map| map.len()).and_then(got), false);
        }
        ValidationErrorKind::Maximum { limit } => push(out, format!("must be <= {limit}"), None, false),
        ValidationErrorKind::Minimum { limit } => push(out, format!("must be >= {limit}"), None, false),
        ValidationErrorKind::ExclusiveMaximum { limit } => push(out, format!("must be < {limit}"), None, false),
        ValidationErrorKind::ExclusiveMinimum { limit } => push(out, format!("must be > {limit}"), None, false),
        ValidationErrorKind::MultipleOf { multiple_of } => {
            let shown = node("/multipleOf").and_then(|node| node.get("multipleOf")).map_or_else(|| multiple_of.to_string(), Value::to_string);
            push(out, format!("must be multiple of {shown}"), None, false);
        }
        ValidationErrorKind::Pattern { pattern } => push(out, format!("must match pattern \"{pattern}\""), None, false),
        ValidationErrorKind::UniqueItems => {
            let message = match duplicate_pair(instance) {
                Some((earlier, later)) => format!("must NOT have duplicate items (items ## {earlier} and {later} are identical)"),
                None => "must NOT have duplicate items".into(),
            };
            push(out, message, None, false);
        }
        ValidationErrorKind::AdditionalItems { limit } => push(out, format!("must NOT have more than {limit} items"), None, false),
        ValidationErrorKind::Contains => push(out, "must contain at least 1 valid item(s)".into(), None, false),
        ValidationErrorKind::Not { .. } => push(out, "must NOT be valid".into(), None, false),
        ValidationErrorKind::FalseSchema => push(out, "boolean schema is false".into(), None, false),
        ValidationErrorKind::AnyOf { context } => {
            for branch in context {
                for inner in branch {
                    flatten(inner, schema, out);
                }
            }
            push(out, "must match a schema in anyOf".into(), None, true);
        }
        ValidationErrorKind::OneOfNotValid { context } => {
            for branch in context {
                for inner in branch {
                    flatten(inner, schema, out);
                }
            }
            push(out, "must match exactly one schema in oneOf".into(), None, true);
        }
        ValidationErrorKind::OneOfMultipleValid { .. } => {
            push(out, "must match exactly one schema in oneOf".into(), None, true);
        }
        ValidationErrorKind::PropertyNames { error: inner } => {
            flatten(inner, schema, out);
            push(out, "property name must be valid".into(), None, true);
        }
        _ => push(out, error.to_string(), None, false),
    }
}

fn dependency_list(schema_path: &str, schema: Option<&Value>) -> Option<(String, Vec<String>)> {
    let segments: Vec<&str> = schema_path.split('/').filter(|segment| !segment.is_empty()).collect();
    let at = segments.iter().rposition(|segment| *segment == "dependencies")?;
    let owner = *segments.get(at + 1)?;
    let pointer = format!("/{}", segments[..=at + 1].join("/"));
    let list = schema?.pointer(&pointer)?.as_array()?;
    Some((owner.to_owned(), list.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
}

fn shown_value(value: &Value) -> Option<String> {
    let text = serde_json::to_string(value).ok()?;
    Some(if text.chars().count() > 300 { format!("{}\u{2026}", text.chars().take(300).collect::<String>()) } else { text })
}

fn duplicate_pair(instance: &Value) -> Option<(usize, usize)> {
    let items = instance.as_array()?;
    (0..items.len()).rev().find_map(|later| (0..later).rev().find(|&earlier| items[earlier] == items[later]).map(|earlier| (earlier, later)))
}

const RANKS: &[(&str, u32)] = &[
    ("$ref", 100), ("const", 101), ("enum", 102), ("not", 103), ("anyOf", 104), ("oneOf", 105), ("allOf", 106),
    ("if", 107), ("then", 107), ("else", 107),
    ("maximum", 201), ("minimum", 202), ("exclusiveMaximum", 203), ("exclusiveMinimum", 204), ("multipleOf", 205),
    ("maxLength", 301), ("minLength", 302), ("pattern", 303), ("format", 304),
    ("maxItems", 401), ("minItems", 402), ("uniqueItems", 403), ("additionalItems", 404), ("items", 405), ("contains", 406),
    ("maxProperties", 501), ("minProperties", 502), ("required", 503), ("propertyNames", 504),
    ("additionalProperties", 505), ("dependencies", 506), ("properties", 507), ("patternProperties", 508),
];

fn rank(keyword: &str) -> u32 {
    RANKS.iter().find(|(name, _)| *name == keyword).map_or(900, |(_, rank)| *rank)
}

const MEMBER_KEYWORDS: &[&str] = &["properties", "patternProperties", "dependencies", "definitions", "$defs", "anyOf", "oneOf", "allOf"];

fn type_group(name: &str) -> Option<(u32, &'static [&'static str])> {
    match name {
        "number" => Some((200, &["maximum", "minimum", "exclusiveMaximum", "exclusiveMinimum", "multipleOf"])),
        "string" => Some((300, &["maxLength", "minLength", "pattern", "format"])),
        "array" => Some((400, &["maxItems", "minItems", "uniqueItems", "additionalItems", "items", "contains"])),
        "object" => Some((500, &["maxProperties", "minProperties", "required", "propertyNames", "additionalProperties", "dependencies", "properties", "patternProperties"])),
        _ => None,
    }
}

fn pointer(segments: &[&str]) -> String {
    segments.iter().map(|segment| format!("/{segment}")).collect()
}

fn unescape(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

struct Step<'a> {
    at: usize,
    keyword: &'a str,
    member: Option<&'a str>,
    consumes: usize,
}

fn steps<'a>(segments: &[&'a str]) -> Vec<Step<'a>> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < segments.len() {
        let keyword = segments[index];
        let member = (MEMBER_KEYWORDS.contains(&keyword)
            || (keyword == "items" && segments.get(index + 1).is_some_and(|next| next.parse::<usize>().is_ok())))
            .then(|| segments.get(index + 1).copied())
            .flatten();
        let consumes = match keyword {
            "properties" | "patternProperties" | "additionalProperties" | "items" | "additionalItems" | "contains" => 1,
            _ => 0,
        };
        out.push(Step { at: index, keyword, member, consumes });
        index += if member.is_some() { 2 } else { 1 };
    }
    out
}

fn order_of(schema_path: &str, schema: Option<&Value>) -> Vec<u32> {
    let segments: Vec<&str> = schema_path.split('/').filter(|segment| !segment.is_empty()).collect();
    let mut order = Vec::new();
    for step in steps(&segments) {
        let keyword = step.keyword;
        order.push(if keyword == "type" {
            let node = schema.and_then(|schema| schema.pointer(&pointer(&segments[..step.at])));
            node.and_then(|node| node.get("type")).and_then(Value::as_str).and_then(type_group)
                .filter(|(_, keywords)| node.is_some_and(|node| keywords.iter().any(|keyword| node.get(*keyword).is_some())))
                .map_or(0, |(base, _)| base + 99)
        } else {
            rank(keyword)
        });
        if let Some(member) = step.member {
            let place = match keyword {
                "anyOf" | "oneOf" | "allOf" | "items" => member.parse().unwrap_or(0),
                _ => schema.and_then(|schema| schema.pointer(&pointer(&segments[..=step.at])))
                    .and_then(Value::as_object)
                    .and_then(|members| members.keys().position(|key| *key == unescape(member)))
                    .map_or(0, |place| place as u32),
            };
            order.push(place);
        }
    }
    order
}

fn add_if_errors(errors: &mut Vec<AjvError>, schema: Option<&Value>) {
    let mut seen = HashSet::new();
    let mut extra = Vec::new();
    for error in errors.iter() {
        let segments: Vec<&str> = error.schema_path.split('/').filter(|segment| !segment.is_empty()).collect();
        let instance: Vec<&str> = error.instance_path.split('/').skip(1).collect();
        let mut consumed = 0;
        for step in steps(&segments) {
            if matches!(step.keyword, "then" | "else") {
                let node = pointer(&segments[..step.at]);
                let instance_path = pointer(&instance[..consumed.min(instance.len())]);
                if seen.insert((node.clone(), instance_path.clone())) {
                    let schema_path = format!("{node}/if");
                    let mut order = order_of(&schema_path, schema);
                    order.push(u32::MAX);
                    extra.push(AjvError {
                        instance_path,
                        schema_path,
                        message: format!("must match \"{}\" schema", step.keyword),
                        detail: None,
                        order,
                    });
                }
            }
            consumed += step.consumes;
        }
    }
    errors.extend(extra);
}

const KNOWN: &[&str] = &[
    "$schema", "$id", "$defs", "$vocabulary", "$comment", "definitions", "$ref",
    "maximum", "minimum", "exclusiveMaximum", "exclusiveMinimum", "multipleOf", "maxLength", "minLength", "pattern",
    "maxProperties", "minProperties", "required", "maxItems", "minItems", "uniqueItems", "type", "nullable", "const", "enum",
    "not", "anyOf", "oneOf", "allOf", "if", "then", "else", "propertyNames", "additionalProperties", "dependencies",
    "properties", "patternProperties", "additionalItems", "items", "contains", "format",
    "title", "description", "default", "deprecated", "readOnly", "writeOnly", "examples",
    "contentMediaType", "contentEncoding", "contentSchema",
];

struct Compile<'a> {
    root: &'a Value,
    visited: HashSet<String>,
}

impl<'a> Compile<'a> {
    fn node(&mut self, schema: &'a Value, at: String) -> Option<String> {
        let node = schema.as_object()?;
        if !self.visited.insert(at.clone()) {
            return None;
        }
        if let Some(key) = node.keys().find(|key| !KNOWN.contains(&key.as_str())) {
            return Some(format!("strict mode: unknown keyword: \"{key}\""));
        }
        if node.get("nullable") == Some(&Value::Bool(true)) && node.get("type").is_none() {
            return Some("\"nullable\" cannot be used without \"type\"".into());
        }
        let mut keys: Vec<&String> = node.keys().collect();
        keys.sort_by_key(|key| RANKS.iter().find(|(name, _)| name == key).map_or(0, |(_, rank)| *rank));
        for key in keys {
            let value = &node[key.as_str()];
            let here = |segment: &str| format!("{at}/{segment}");
            let found = match key.as_str() {
                "$ref" => value.as_str().and_then(|reference| match self.resolve(reference) {
                    Some((target, path)) => self.node(target, path),
                    None => Some(format!("can't resolve reference {reference} from id {}", self.base())),
                }),
                "if" => {
                    if node.get("then").is_none() && node.get("else").is_none() {
                        Some("strict mode: \"if\" without \"then\" and \"else\" is ignored".into())
                    } else {
                        self.node(value, here("if"))
                            .or_else(|| node.get("then").and_then(|then| self.node(then, here("then"))))
                            .or_else(|| node.get("else").and_then(|other| self.node(other, here("else"))))
                    }
                }
                "then" | "else" if node.get("if").is_none() => Some(format!("strict mode: \"{key}\" without \"if\" is ignored")),
                "not" | "propertyNames" | "additionalProperties" | "contains" => self.node(value, here(key)),
                "anyOf" | "oneOf" | "allOf" => value.as_array().and_then(|members| {
                    members.iter().enumerate().find_map(|(index, member)| self.node(member, format!("{at}/{key}/{index}")))
                }),
                "items" => match value {
                    Value::Array(members) => members.iter().enumerate().find_map(|(index, member)| self.node(member, format!("{at}/items/{index}"))),
                    other => self.node(other, here("items")),
                },
                "additionalItems" => {
                    if node.get("items").is_some_and(Value::is_array) {
                        self.node(value, here("additionalItems"))
                    } else {
                        Some("strict mode: \"additionalItems\" is ignored when \"items\" is not an array of schemas".into())
                    }
                }
                "properties" | "patternProperties" | "dependencies" => value.as_object().and_then(|members| {
                    members.iter().find_map(|(name, member)| {
                        self.node(member, format!("{at}/{key}/{}", name.replace('~', "~0").replace('/', "~1")))
                    })
                }),
                "pattern" => value.as_str().and_then(regex_error).map(|reason| format!("Invalid regular expression: {reason}")),
                _ => None,
            };
            if found.is_some() {
                return found;
            }
        }
        None
    }

    fn base(&self) -> String {
        self.root.get("$id").and_then(Value::as_str).map_or_else(|| "#".to_owned(), str::to_owned)
    }

    fn resolve(&self, reference: &str) -> Option<(&'a Value, String)> {
        let local = self.root.get("$id").and_then(Value::as_str)
            .and_then(|id| reference.strip_prefix(id))
            .unwrap_or(reference);
        if local == "#" || local.is_empty() {
            return Some((self.root, String::new()));
        }
        if let Some(path) = local.strip_prefix('#').filter(|path| path.starts_with('/')) {
            let decoded = percent_decode(path);
            return self.root.pointer(&decoded).map(|target| (target, decoded));
        }
        find_id(self.root, reference, String::new())
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = bytes.get(index + 1..index + 3)
            .filter(|pair| bytes[index] == b'%' && pair.iter().all(u8::is_ascii_hexdigit))
            .and_then(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
        match escape {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_id<'a>(schema: &'a Value, id: &str, at: String) -> Option<(&'a Value, String)> {
    match schema {
        Value::Object(node) => {
            if !at.is_empty() && node.get("$id").and_then(Value::as_str) == Some(id) {
                return Some((schema, at));
            }
            node.iter().find_map(|(key, value)| find_id(value, id, format!("{at}/{}", key.replace('~', "~0").replace('/', "~1"))))
        }
        Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| find_id(item, id, format!("{at}/{index}"))),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Quantifiable {
    Yes,
    Nothing,
    Invalid,
}

fn regex_error(pattern: &str) -> Option<&'static str> {
    pattern_error(pattern, true)
}

pub(crate) fn plain_regex_error(pattern: &str) -> Option<&'static str> {
    pattern_error(pattern, false)
}

fn pattern_error(pattern: &str, unicode: bool) -> Option<&'static str> {
    let chars: Vec<char> = pattern.chars().collect();
    let (groups, names) = prescan(&chars);
    let mut parser = Pattern { chars, at: 0, groups, names, scope: Vec::new(), unicode };
    parser.disjunction(0).err()
}

fn prescan(chars: &[char]) -> (usize, Vec<String>) {
    let (mut groups, mut names, mut at) = (0, Vec::new(), 0);
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 1,
            '[' => {
                at += 1;
                while at < chars.len() && chars[at] != ']' {
                    if chars[at] == '\\' {
                        at += 1;
                    }
                    at += 1;
                }
            }
            '(' if chars.get(at + 1) != Some(&'?') => groups += 1,
            '(' if chars.get(at + 2) == Some(&'<') && !matches!(chars.get(at + 3), Some('=' | '!')) => {
                groups += 1;
                let name: String = chars[at + 3..].iter().take_while(|c| **c != '>').collect();
                names.push(name);
            }
            _ => {}
        }
        at += 1;
    }
    (groups, names)
}

struct Pattern {
    chars: Vec<char>,
    at: usize,
    groups: usize,
    names: Vec<String>,
    scope: Vec<String>,
    unicode: bool,
}

type Parsed<T = ()> = Result<T, &'static str>;

impl Pattern {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.at += usize::from(c.is_some());
        c
    }

    fn disjunction(&mut self, depth: usize) -> Parsed {
        let before = self.scope.clone();
        let mut merged = before.clone();
        loop {
            self.alternative(depth)?;
            for name in &self.scope {
                if !merged.contains(name) {
                    merged.push(name.clone());
                }
            }
            if self.peek() == Some('|') {
                self.at += 1;
                self.scope = before.clone();
            } else {
                break;
            }
        }
        self.scope = merged;
        Ok(())
    }

    fn alternative(&mut self, depth: usize) -> Parsed {
        while let Some(c) = self.peek() {
            match c {
                '|' => return Ok(()),
                ')' if depth == 0 => return Err("unmatched parentheses"),
                ')' => return Ok(()),
                _ => self.term()?,
            }
        }
        Ok(())
    }

    fn term(&mut self) -> Parsed {
        let Some(c) = self.next() else { return Ok(()) };
        let quantifiable = match c {
            '^' | '$' => Quantifiable::Nothing,
            '\\' => self.atom_escape()?,
            '(' => self.group()?,
            '[' => {
                self.class()?;
                Quantifiable::Yes
            }
            '*' | '+' | '?' => return Err("nothing to repeat"),
            '{' => {
                self.at -= 1;
                if self.braces()? {
                    return Err("nothing to repeat");
                }
                if self.unicode {
                    return Err("incomplete {} quantifier for Unicode pattern");
                }
                self.at += 1;
                Quantifiable::Yes
            }
            ']' | '}' if self.unicode => return Err("unmatched ] or } bracket for Unicode pattern"),
            _ => Quantifiable::Yes,
        };
        self.quantifier(quantifiable)
    }

    fn braces(&mut self) -> Parsed<bool> {
        let start = self.at;
        self.at += 1;
        let low = self.digits();
        let mut valid = low.is_some();
        if valid && self.peek() == Some(',') {
            self.at += 1;
            if let Some(high) = self.digits() {
                if low.is_some_and(|low| high < low) && self.peek() == Some('}') {
                    return Err("numbers out of order in {} quantifier");
                }
            }
        }
        valid &= self.peek() == Some('}');
        if valid {
            self.at += 1;
        } else {
            self.at = start;
        }
        Ok(valid)
    }

    fn digits(&mut self) -> Option<u128> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > start).then(|| self.chars[start..self.at].iter().collect::<String>().parse().unwrap_or(u128::MAX))
    }

    fn quantifier(&mut self, quantifiable: Quantifiable) -> Parsed {
        let quantified = match self.peek() {
            Some('*' | '+' | '?') => {
                self.at += 1;
                true
            }
            Some('{') => {
                if self.braces()? {
                    true
                } else if self.unicode {
                    return Err("incomplete {} quantifier for Unicode pattern");
                } else {
                    false
                }
            }
            _ => false,
        };
        if !quantified {
            return Ok(());
        }
        match quantifiable {
            Quantifiable::Nothing => return Err("nothing to repeat"),
            Quantifiable::Invalid => return Err("invalid quantifier"),
            Quantifiable::Yes => {}
        }
        if self.peek() == Some('?') {
            self.at += 1;
        }
        match self.peek() {
            Some('*' | '+' | '?') => Err("nothing to repeat"),
            Some('{') => {
                if self.braces()? {
                    Err("nothing to repeat")
                } else if self.unicode {
                    Err("incomplete {} quantifier for Unicode pattern")
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn atom_escape(&mut self) -> Parsed<Quantifiable> {
        let Some(c) = self.next() else { return Err("\\ at end of pattern") };
        if !self.unicode {
            return self.annex_b_escape(c);
        }
        match c {
            'b' | 'B' => Ok(Quantifiable::Nothing),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'f' | 'n' | 'r' | 't' | 'v' => Ok(Quantifiable::Yes),
            'c' => self.control().map(|_| Quantifiable::Yes),
            '0' if self.peek().is_some_and(|c| c.is_ascii_digit()) => Err("invalid octal escape for Unicode pattern"),
            '0' => Ok(Quantifiable::Yes),
            '1'..='9' => {
                self.at -= 1;
                let number = self.digits().unwrap_or(u128::MAX);
                if number > self.groups as u128 { Err("invalid backreference for Unicode pattern") } else { Ok(Quantifiable::Yes) }
            }
            'x' => self.hex(2).map(|_| Quantifiable::Yes).ok_or("invalid escaped character for Unicode pattern"),
            'u' => self.unicode().map(|_| Quantifiable::Yes),
            'k' => {
                if self.peek() != Some('<') {
                    return Err("invalid escaped character for Unicode pattern");
                }
                self.at += 1;
                let name: String = self.chars[self.at..].iter().take_while(|c| **c != '>').collect();
                self.at += name.chars().count();
                if self.next() != Some('>') || !self.names.contains(&name) {
                    return Err("invalid \\k<> named backreference");
                }
                Ok(Quantifiable::Yes)
            }
            'p' | 'P' => self.property().map(|_| Quantifiable::Yes),
            '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => Ok(Quantifiable::Yes),
            _ => Err("invalid escaped character for Unicode pattern"),
        }
    }

    fn annex_b_escape(&mut self, c: char) -> Parsed<Quantifiable> {
        match c {
            'b' | 'B' => Ok(Quantifiable::Nothing),
            'c' => {
                if self.peek().is_some_and(|letter| letter.is_ascii_alphabetic()) {
                    self.at += 1;
                }
                Ok(Quantifiable::Yes)
            }
            'k' if !self.names.is_empty() => {
                if self.next() != Some('<') {
                    return Err("invalid \\k<> named backreference");
                }
                let name: String = self.chars[self.at..].iter().take_while(|c| **c != '>').collect();
                self.at += name.chars().count();
                if self.next() != Some('>') || !self.names.contains(&name) {
                    return Err("invalid \\k<> named backreference");
                }
                Ok(Quantifiable::Yes)
            }
            _ => Ok(Quantifiable::Yes),
        }
    }

    fn octal(&mut self, first: char) -> u32 {
        let mut value = first as u32 - '0' as u32;
        let most = if first <= '3' { 2 } else { 1 };
        for _ in 0..most {
            match self.peek() {
                Some(digit @ '0'..='7') => {
                    value = value * 8 + (digit as u32 - '0' as u32);
                    self.at += 1;
                }
                _ => break,
            }
        }
        value
    }

    fn control(&mut self) -> Parsed<u32> {
        match self.peek() {
            Some(letter) if letter.is_ascii_alphabetic() => {
                self.at += 1;
                Ok(letter as u32 % 32)
            }
            Some(_) => Err("invalid \\c escape for Unicode pattern"),
            None => Err("invalid escaped character for Unicode pattern"),
        }
    }

    fn hex(&mut self, count: usize) -> Option<u32> {
        let digits: String = self.chars.get(self.at..self.at + count)?.iter().collect();
        let value = u32::from_str_radix(&digits, 16).ok().filter(|_| digits.chars().all(|c| c.is_ascii_hexdigit()))?;
        self.at += count;
        Some(value)
    }

    fn unicode(&mut self) -> Parsed<u32> {
        if self.peek() != Some('{') {
            return self.hex(4).ok_or("invalid Unicode \\u escape");
        }
        self.at += 1;
        let digits: String = self.chars[self.at..].iter().take_while(|c| **c != '}').collect();
        self.at += digits.chars().count();
        let value = (self.next() == Some('}') && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(&digits, 16).ok()).flatten()
            .filter(|value| *value <= 0x10FFFF);
        value.ok_or("invalid Unicode code point \\u{} escape")
    }

    fn property(&mut self) -> Parsed {
        if self.next() != Some('{') {
            return Err("invalid property expression");
        }
        let body: String = self.chars[self.at..].iter().take_while(|c| **c != '}').collect();
        self.at += body.chars().count();
        let known = self.next() == Some('}')
            && !body.is_empty()
            && body.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '=')
            && regex::Regex::new(&format!("\\p{{{body}}}")).is_ok();
        if known { Ok(()) } else { Err("invalid property expression") }
    }

    fn group(&mut self) -> Parsed<Quantifiable> {
        let mut kind = Quantifiable::Yes;
        if self.peek() == Some('?') {
            self.at += 1;
            match self.next() {
                Some(':') => {}
                Some('=' | '!') => kind = if self.unicode { Quantifiable::Nothing } else { Quantifiable::Yes },
                Some('<') if matches!(self.peek(), Some('=' | '!')) => {
                    self.at += 1;
                    kind = Quantifiable::Invalid;
                }
                Some('<') => {
                    let name: String = self.chars[self.at..].iter().take_while(|c| **c != '>').collect();
                    self.at += name.chars().count();
                    let mut letters = name.chars();
                    let valid = self.next() == Some('>')
                        && letters.next().is_some_and(|first| first == '$' || first == '_' || first.is_alphabetic())
                        && letters.all(|c| c == '$' || c == '_' || c.is_alphanumeric());
                    if !valid {
                        return Err("invalid group specifier name");
                    }
                    if self.scope.contains(&name) {
                        return Err("duplicate group specifier name");
                    }
                    self.scope.push(name);
                }
                _ => return Err("unrecognized character after (?"),
            }
        }
        self.disjunction(1)?;
        if self.next() != Some(')') {
            return Err("missing )");
        }
        Ok(kind)
    }

    fn class_atom(&mut self, c: char) -> Parsed<Option<u32>> {
        if c != '\\' {
            return Ok(Some(c as u32));
        }
        let Some(escaped) = self.next() else { return Err("\\ at end of pattern") };
        if !self.unicode {
            return Ok(self.annex_b_class_escape(escaped));
        }
        match escaped {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => Ok(None),
            'p' | 'P' => self.property().map(|_| None),
            'b' => Ok(Some(8)),
            '-' => Ok(Some('-' as u32)),
            'c' => self.control().map(Some),
            '0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => Ok(Some(0)),
            'f' => Ok(Some(12)),
            'n' => Ok(Some(10)),
            'r' => Ok(Some(13)),
            't' => Ok(Some(9)),
            'v' => Ok(Some(11)),
            'x' => self.hex(2).map(Some).ok_or("invalid escaped character for Unicode pattern"),
            'u' => self.unicode().map(Some),
            '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => Ok(Some(escaped as u32)),
            _ => Err("invalid escaped character for Unicode pattern"),
        }
    }

    fn annex_b_class_escape(&mut self, escaped: char) -> Option<u32> {
        match escaped {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => None,
            'b' => Some(8),
            'f' => Some(12),
            'n' => Some(10),
            'r' => Some(13),
            't' => Some(9),
            'v' => Some(11),
            'c' => match self.peek() {
                Some(letter) if letter.is_ascii_alphanumeric() || letter == '_' => {
                    self.at += 1;
                    Some(letter as u32 % 32)
                }
                _ => Some('\\' as u32),
            },
            'x' => Some(self.hex(2).unwrap_or('x' as u32)),
            'u' => Some(self.hex(4).unwrap_or('u' as u32)),
            '0'..='7' => Some(self.octal(escaped)),
            other => Some(other as u32),
        }
    }

    fn class(&mut self) -> Parsed {
        if self.peek() == Some('^') {
            self.at += 1;
        }
        loop {
            let Some(c) = self.next() else { return Err("missing terminating ] for character class") };
            if c == ']' {
                return Ok(());
            }
            let low = self.class_atom(c)?;
            if self.peek() == Some('-') && self.chars.get(self.at + 1).is_some_and(|next| *next != ']') {
                self.at += 1;
                let Some(c) = self.next() else { return Err("missing terminating ] for character class") };
                let high = self.class_atom(c)?;
                match (low, high) {
                    (Some(low), Some(high)) if low > high => return Err("range out of order in character class"),
                    (Some(_), Some(_)) => {}
                    _ if !self.unicode => {}
                    _ => return Err("invalid range in character class for Unicode pattern"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(schema: Value, instance: Value) -> Option<String> {
        Draft7::new(&schema).unwrap().check(&instance)
    }

    #[test]
    fn errors_read_as_ajv_reports_them() {
        let schema = json!({"type": "object", "properties": {"answer": {"type": "string", "minLength": 3}}, "required": ["answer"], "additionalProperties": false});
        let validator = Draft7::new(&schema).unwrap();
        assert_eq!(validator.check(&json!({"answer": "ok"})).as_deref(), Some("/answer: must NOT have fewer than 3 characters (got 2)"));
        assert_eq!(
            validator.check(&json!({"wrong": 1})).as_deref(),
            Some("root: must have required property 'answer', root: must NOT have additional properties ('wrong' is not allowed)"),
        );
        assert!(validator.check(&json!({"answer": "yes"})).is_none());
        let conditional = json!({"if": {"properties": {"k": {"const": "x"}}}, "then": {"required": ["y"]}, "else": {"required": ["z"]}});
        assert_eq!(check(conditional.clone(), json!({"k": "x"})).as_deref(), Some("root: must have required property 'y', root: must match \"then\" schema"));
        assert_eq!(check(conditional, json!({"k": "q"})).as_deref(), Some("root: must have required property 'z', root: must match \"else\" schema"));
        assert_eq!(
            check(json!({"properties": {"o": {"if": {"type": "number"}, "then": {"minimum": 5}}}}), json!({"o": 1})).as_deref(),
            Some("/o: must be >= 5, /o: must match \"then\" schema"),
        );
        assert_eq!(check(json!({"type": "string", "enum": ["a", "b"]}), json!(5)).as_deref(), Some("root: must be string, root: must be equal to one of the allowed values: [\"a\",\"b\"]"));
        assert_eq!(check(json!({"type": "string", "minLength": 2, "enum": ["a", "b"]}), json!(5)).as_deref(), Some("root: must be equal to one of the allowed values: [\"a\",\"b\"], root: must be string"));
        assert_eq!(
            check(json!({"anyOf": [{"if": {"type": "string"}, "then": {"minLength": 2}}, {"type": "number"}]}), json!("a")).as_deref(),
            Some("root: must NOT have fewer than 2 characters (got 1), root: must match \"then\" schema, root: must be number, root: must match a schema in anyOf"),
        );
        assert_eq!(check(json!({"type": "array", "uniqueItems": true}), json!([1, 2, 1])).as_deref(), Some("root: must NOT have duplicate items (items ## 0 and 2 are identical)"));
        assert_eq!(check(json!({"propertyNames": {"pattern": "^a"}}), json!({"b": 1})).as_deref(), Some("root: must match pattern \"^a\", root: property name must be valid"));
    }

    #[test]
    fn compile_errors_read_as_ajv_throws_them() {
        let refused = |schema: Value| Draft7::new(&schema).err();
        assert_eq!(refused(json!({"type": "object", "foo": 1})).as_deref(), Some("strict mode: unknown keyword: \"foo\""));
        assert_eq!(refused(json!({"definitions": {"x": {"foo": 1}}})), None);
        assert_eq!(refused(json!({"then": {"required": ["a"]}})).as_deref(), Some("strict mode: \"then\" without \"if\" is ignored"));
        assert_eq!(refused(json!({"if": {"type": "string"}})).as_deref(), Some("strict mode: \"if\" without \"then\" and \"else\" is ignored"));
        assert_eq!(refused(json!({"additionalItems": false})).as_deref(), Some("strict mode: \"additionalItems\" is ignored when \"items\" is not an array of schemas"));
        assert_eq!(refused(json!({"$ref": "#/definitions/x"})).as_deref(), Some("can't resolve reference #/definitions/x from id #"));
        assert_eq!(refused(json!({"$id": "http://e.com/s", "$ref": "#/nope"})).as_deref(), Some("can't resolve reference #/nope from id http://e.com/s"));
        assert_eq!(refused(json!({"nullable": true})).as_deref(), Some("\"nullable\" cannot be used without \"type\""));
        assert_eq!(refused(json!({"type": 7})).as_deref(), Some("data/type must be equal to one of the allowed values, data/type must be array, data/type must match a schema in anyOf"));
        assert_eq!(refused(json!({"pattern": "("})).as_deref(), Some("Invalid regular expression: missing )"));
        for (pattern, reason) in [
            (")", "unmatched parentheses"), ("[a", "missing terminating ] for character class"),
            ("[z-a]", "range out of order in character class"), ("*", "nothing to repeat"),
            ("a{2,1}", "numbers out of order in {} quantifier"), ("\\q", "invalid escaped character for Unicode pattern"),
            ("a{", "incomplete {} quantifier for Unicode pattern"), ("(?<n>a)(?<n>b)", "duplicate group specifier name"),
            ("\\k<x>", "invalid \\k<> named backreference"), ("\\", "\\ at end of pattern"),
            ("[\\d-z]", "invalid range in character class for Unicode pattern"), ("}", "unmatched ] or } bracket for Unicode pattern"),
            ("\\8", "invalid backreference for Unicode pattern"), ("\\01", "invalid octal escape for Unicode pattern"),
            ("\\u12", "invalid Unicode \\u escape"), ("\\u{110000}", "invalid Unicode code point \\u{} escape"),
            ("(?<=a)+", "invalid quantifier"), ("(?=a)*", "nothing to repeat"), ("\\c1", "invalid \\c escape for Unicode pattern"),
            ("(?x)", "unrecognized character after (?"), ("{1}", "nothing to repeat"), ("a{2}{3}", "nothing to repeat"),
            ("\\p{}", "invalid property expression"),
        ] {
            assert_eq!(regex_error(pattern), Some(reason), "{pattern}");
        }
        for pattern in ["a{1}?", "(?<a>x)|(?<a>y)", "\\k<a>(?<a>x)", "[\\-]", "\\/", "\\p{L}", "[a-]", "\\u{0041}", "x{2,}"] {
            assert_eq!(regex_error(pattern), None, "{pattern}");
        }
    }

    #[test]
    fn plain_patterns_follow_annex_b() {
        for (pattern, reason) in [
            ("(", "missing )"), (")", "unmatched parentheses"), ("*", "nothing to repeat"), ("{1}", "nothing to repeat"),
            ("[z-a]", "range out of order in character class"), ("\\", "\\ at end of pattern"), ("^*", "nothing to repeat"),
            ("(?<n>a)\\k<m>", "invalid \\k<> named backreference"), ("(?<=a)+", "invalid quantifier"),
        ] {
            assert_eq!(plain_regex_error(pattern), Some(reason), "{pattern}");
        }
        for pattern in ["a{", "}", "]", "\\q", "\\8", "\\01", "\\u12", "\\u{110000}", "\\c1", "[\\d-z]", "(?=a)*", "\\k", "\\p{}", "[\\c1]"] {
            assert_eq!(plain_regex_error(pattern), None, "{pattern}");
        }
    }
}
