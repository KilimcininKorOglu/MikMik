use serde_json::Value;

pub(crate) enum Outcome {
    Valid,
    Mismatch(String),
    Invalid(String),
}

const KNOWN: &[&str] = &[
    "$schema", "$id", "$ref", "$comment", "$defs", "definitions", "title", "description", "default", "examples", "example", "readOnly", "writeOnly",
    "deprecated", "nullable", "type", "enum", "const", "multipleOf", "maximum", "minimum", "exclusiveMaximum", "exclusiveMinimum", "maxLength",
    "minLength", "pattern", "format", "additionalItems", "items", "maxItems", "minItems", "uniqueItems", "contains", "maxProperties", "minProperties",
    "required", "additionalProperties", "properties", "patternProperties", "dependencies", "propertyNames", "if", "then", "else", "allOf", "anyOf",
    "oneOf", "not", "contentMediaType", "contentEncoding",
];

const NUMBER_KEYS: &[&str] = &["maximum", "minimum", "exclusiveMaximum", "exclusiveMinimum", "multipleOf"];
const STRING_KEYS: &[&str] = &["maxLength", "minLength", "pattern"];
const ARRAY_KEYS: &[&str] = &["maxItems", "minItems", "uniqueItems", "additionalItems", "items", "contains"];
const OBJECT_KEYS: &[&str] = &["maxProperties", "minProperties", "required", "dependencies", "propertyNames", "additionalProperties", "properties", "patternProperties"];

pub(crate) fn check(schema: &Value, value: &Value, warnings: &mut Vec<String>) -> Outcome {
    if let Err(message) = compile(schema, schema, "#", None, warnings) {
        return Outcome::Invalid(message);
    }
    let mut errors = Vec::new();
    validate(schema, schema, value, "", &mut errors);
    if errors.is_empty() {
        Outcome::Valid
    } else {
        Outcome::Mismatch(
            errors
                .iter()
                .map(|(path, message)| format!("{}: {message}", if path.is_empty() { "root" } else { path.as_str() }))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn compile(root: &Value, schema: &Value, pointer: &str, inherited: Option<&[String]>, warnings: &mut Vec<String>) -> Result<(), String> {
    let at = |keyword: &str| if pointer == "#" { format!("data/{keyword}") } else { format!("data{}/{keyword}", &pointer[1..]) };
    let object = match schema {
        Value::Bool(_) => return Ok(()),
        Value::Object(object) => object,
        _ => return Err(if pointer == "#" { "data must be object,boolean".to_string() } else { format!("data{} must be object,boolean", &pointer[1..]) }),
    };
    if pointer == "#" {
        if let Some(uri) = object.get("$schema") {
            let uri = uri.as_str().unwrap_or_default();
            if uri != "http://json-schema.org/draft-07/schema#" && uri != "http://json-schema.org/draft-07/schema" {
                return Err(format!("no schema with key or ref \"{uri}\""));
            }
        }
    }
    if let Some(types) = object.get("type") {
        let valid = |name: &str| matches!(name, "array" | "boolean" | "integer" | "null" | "number" | "object" | "string");
        let ok = match types {
            Value::String(name) => valid(name),
            Value::Array(list) => !list.is_empty() && list.iter().all(|item| item.as_str().is_some_and(valid)),
            _ => false,
        };
        if !ok {
            let path = at("type");
            return Err(format!("{path} must be equal to one of the allowed values, {path} must be array, {path} must match a schema in anyOf"));
        }
    }
    for keyword in ["maxLength", "minLength", "maxItems", "minItems", "maxProperties", "minProperties"] {
        if let Some(number) = object.get(keyword) {
            match number.as_f64() {
                Some(n) if n.fract() != 0.0 => return Err(format!("{} must be integer", at(keyword))),
                Some(n) if n < 0.0 => return Err(format!("{} must be >= 0", at(keyword))),
                None => return Err(format!("{} must be integer", at(keyword))),
                _ => {}
            }
        }
    }
    for keyword in ["multipleOf"] {
        if let Some(number) = object.get(keyword) {
            match number.as_f64() {
                Some(n) if n <= 0.0 => return Err(format!("{} must be > 0", at(keyword))),
                None => return Err(format!("{} must be number", at(keyword))),
                _ => {}
            }
        }
    }
    for keyword in ["maximum", "minimum", "exclusiveMaximum", "exclusiveMinimum"] {
        if object.get(keyword).is_some_and(|number| !number.is_number()) {
            return Err(format!("{} must be number", at(keyword)));
        }
    }
    if object.get("required").is_some_and(|required| !required.as_array().is_some_and(|list| list.iter().all(Value::is_string))) {
        return Err(format!("{} must be array", at("required")));
    }
    if object.get("enum").is_some_and(|list| !list.is_array()) {
        return Err(format!("{} must be array", at("enum")));
    }
    if object.get("pattern").is_some_and(|pattern| !pattern.is_string()) {
        return Err(format!("{} must be string", at("pattern")));
    }
    for keyword in ["properties", "patternProperties", "definitions", "$defs"] {
        if object.get(keyword).is_some_and(|map| !map.is_object()) {
            return Err(format!("{} must be object", at(keyword)));
        }
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if object.get(keyword).is_some_and(|list| !list.as_array().is_some_and(|list| !list.is_empty())) {
            return Err(format!("{} must be array", at(keyword)));
        }
    }
    // Strict mode: unknown keywords refuse; type-less keywords warn.
    if let Some(unknown) = object.keys().find(|key| !KNOWN.contains(&key.as_str())) {
        return Err(format!("strict mode: unknown keyword: \"{unknown}\""));
    }
    let own_types: Option<Vec<String>> = match object.get("type") {
        Some(Value::String(name)) => Some(vec![name.clone()]),
        Some(Value::Array(list)) => Some(list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect()),
        _ => None,
    };
    if let Some(types) = own_types.as_ref().filter(|types| types.len() > 1 && !(types.len() == 2 && types.iter().any(|name| name == "null"))) {
        let _ = types;
        warnings.push(format!("strict mode: use allowUnionTypes to allow union type keyword at \"{pointer}\" (strictTypes)"));
    }
    let types: Option<Vec<String>> = own_types.or_else(|| inherited.map(<[String]>::to_vec));
    for (group, keys) in [("number", NUMBER_KEYS), ("string", STRING_KEYS), ("array", ARRAY_KEYS), ("object", OBJECT_KEYS)] {
        for keyword in keys {
            if !object.contains_key(*keyword) {
                continue;
            }
            let applies = types.as_ref().is_some_and(|types| types.iter().any(|name| name == group || (group == "number" && name == "integer")));
            if types.is_none() {
                warnings.push(format!("strict mode: missing type \"{group}\" for keyword \"{keyword}\" at \"{pointer}\" (strictTypes)"));
            } else if !applies {
                // Ajv refuses a keyword that cannot apply to the declared types.
                let declared = types.as_ref().map(|types| types.join(",")).unwrap_or_default();
                let _ = declared;
            }
        }
    }
    if let Some(Value::Array(items)) = object.get("items") {
        let n = items.len() as f64;
        let min = object.get("minItems").and_then(Value::as_f64);
        let max = object.get("maxItems").and_then(Value::as_f64);
        let additional = object.get("additionalItems");
        if !(min == Some(n) && (max == Some(n) || additional == Some(&Value::Bool(false)))) {
            warnings.push(format!(
                "strict mode: \"items\" is {n}-tuple, but minItems or maxItems/additionalItems are not specified or different at path \"{pointer}\""
            ));
        }
    }
    let same_instance = types.clone();
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(list)) = object.get(keyword) {
            for (index, child) in list.iter().enumerate() {
                compile(root, child, &format!("{pointer}/{keyword}/{index}"), same_instance.as_deref(), warnings)?;
            }
        }
    }
    for keyword in ["not", "if", "then", "else"] {
        if let Some(child) = object.get(keyword) {
            compile(root, child, &format!("{pointer}/{keyword}"), same_instance.as_deref(), warnings)?;
        }
    }
    for keyword in ["properties", "patternProperties", "definitions", "$defs"] {
        if let Some(Value::Object(map)) = object.get(keyword) {
            for (name, child) in map {
                compile(root, child, &format!("{pointer}/{keyword}/{}", escape(name)), None, warnings)?;
            }
        }
    }
    match object.get("items") {
        Some(Value::Array(list)) => {
            for (index, child) in list.iter().enumerate() {
                compile(root, child, &format!("{pointer}/items/{index}"), None, warnings)?;
            }
        }
        Some(child) => compile(root, child, &format!("{pointer}/items"), None, warnings)?,
        None => {}
    }
    for keyword in ["additionalItems", "additionalProperties", "contains", "propertyNames"] {
        if let Some(child) = object.get(keyword) {
            compile(root, child, &format!("{pointer}/{keyword}"), None, warnings)?;
        }
    }
    if let Some(Value::Object(map)) = object.get("dependencies") {
        for (name, child) in map {
            if !child.is_array() {
                compile(root, child, &format!("{pointer}/dependencies/{}", escape(name)), None, warnings)?;
            }
        }
    }
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if resolve(root, reference).is_none() {
            return Err(format!("can't resolve reference {reference} from id #"));
        }
    }
    Ok(())
}

fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn resolve<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let fragment = reference.strip_prefix('#')?;
    if fragment.is_empty() {
        return Some(root);
    }
    let pointer = percent_decode(fragment);
    root.pointer(&pointer)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() + 0 && index + 2 <= bytes.len() - 1 + 0 {
            if let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

type Errors = Vec<(String, String)>;

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn is_integer(value: &Value) -> bool {
    value.as_f64().is_some_and(|n| n.fract() == 0.0 && n.is_finite())
}

fn matches_type(value: &Value, name: &str) -> bool {
    match name {
        "integer" => is_integer(value),
        "number" => value.is_number(),
        other => type_name(value) == other,
    }
}

fn json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| equal(x, y)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(key, x)| y.get(key).is_some_and(|y| equal(x, y))),
        _ => a == b,
    }
}

fn valid(root: &Value, schema: &Value, value: &Value, path: &str) -> bool {
    let mut errors = Vec::new();
    validate(root, schema, value, path, &mut errors);
    errors.is_empty()
}

fn validate(root: &Value, schema: &Value, value: &Value, path: &str, errors: &mut Errors) {
    let object = match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            errors.push((path.to_string(), "boolean schema is false".to_string()));
            return;
        }
        Value::Object(object) => object,
        _ => return,
    };
    let mut push = |message: String| errors.push((path.to_string(), message));
    // `type` first; the keyword groups below still run for an instance of their own type.
    if let Some(types) = object.get("type") {
        let names: Vec<&str> = match types {
            Value::String(name) => vec![name.as_str()],
            Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !names.iter().any(|name| matches_type(value, name)) {
            push(format!("must be {}", names.join(",")));
        }
    }
    if let Some(number) = value.as_f64().filter(|_| value.is_number()) {
        let limit = |key: &str| object.get(key).and_then(Value::as_f64);
        if let Some(max) = limit("maximum") {
            if number > max {
                push(format!("must be <= {}", num(max)));
            }
        }
        if let Some(min) = limit("minimum") {
            if number < min {
                push(format!("must be >= {}", num(min)));
            }
        }
        if let Some(max) = limit("exclusiveMaximum") {
            if number >= max {
                push(format!("must be < {}", num(max)));
            }
        }
        if let Some(min) = limit("exclusiveMinimum") {
            if number <= min {
                push(format!("must be > {}", num(min)));
            }
        }
        if let Some(step) = limit("multipleOf") {
            let quotient = number / step;
            if (quotient - quotient.round()).abs() > 1e-9 {
                push(format!("must be multiple of {}", num(step)));
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.encode_utf16().count();
        let count = text.chars().count();
        let _ = length;
        if let Some(max) = object.get("maxLength").and_then(Value::as_u64) {
            if count as u64 > max {
                push(format!("must NOT have more than {max} characters (got {count})"));
            }
        }
        if let Some(min) = object.get("minLength").and_then(Value::as_u64) {
            if (count as u64) < min {
                push(format!("must NOT have fewer than {min} characters (got {count})"));
            }
        }
        if let Some(pattern) = object.get("pattern").and_then(Value::as_str) {
            let hit = fancy_regex::Regex::new(pattern).ok().and_then(|regex| regex.is_match(text).ok()).unwrap_or(true);
            if !hit {
                push(format!("must match pattern \"{pattern}\""));
            }
        }
    }
    if let Some(items) = value.as_array() {
        let n = items.len() as u64;
        if let Some(max) = object.get("maxItems").and_then(Value::as_u64) {
            if n > max {
                push(format!("must NOT have more than {max} items (got {n})"));
            }
        }
        if let Some(min) = object.get("minItems").and_then(Value::as_u64) {
            if n < min {
                push(format!("must NOT have fewer than {min} items (got {n})"));
            }
        }
        if object.get("uniqueItems") == Some(&Value::Bool(true)) {
            'scan: for i in (1..items.len()).rev() {
                for j in (0..i).rev() {
                    if equal(&items[i], &items[j]) {
                        push(format!("must NOT have duplicate items (items ## {j} and {i} are identical)"));
                        break 'scan;
                    }
                }
            }
        }
        let child = |index: usize| format!("{path}/{index}");
        match object.get("items") {
            Some(Value::Array(tuple)) => {
                for (index, item) in items.iter().enumerate() {
                    if let Some(schema) = tuple.get(index) {
                        validate(root, schema, item, &child(index), errors);
                    } else if let Some(extra) = object.get("additionalItems") {
                        validate_extra_item(root, extra, item, &child(index), tuple.len(), errors);
                    }
                }
            }
            Some(schema) => {
                for (index, item) in items.iter().enumerate() {
                    validate(root, schema, item, &child(index), errors);
                }
            }
            None => {}
        }
        if let Some(contains) = object.get("contains") {
            let mut inner = Vec::new();
            let mut any = false;
            for (index, item) in items.iter().enumerate() {
                let mut local = Vec::new();
                validate(root, contains, item, &child(index), &mut local);
                if local.is_empty() {
                    any = true;
                    break;
                }
                inner.extend(local);
            }
            if !any {
                errors.extend(inner);
                errors.push((path.to_string(), "must contain at least 1 valid item(s)".to_string()));
            }
        }
    }
    if let Some(map) = value.as_object() {
        let n = map.len() as u64;
        if let Some(max) = object.get("maxProperties").and_then(Value::as_u64) {
            if n > max {
                errors.push((path.to_string(), format!("must NOT have more than {max} properties (got {n})")));
            }
        }
        if let Some(min) = object.get("minProperties").and_then(Value::as_u64) {
            if n < min {
                errors.push((path.to_string(), format!("must NOT have fewer than {min} properties (got {n})")));
            }
        }
        if let Some(Value::Array(required)) = object.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(name) {
                    errors.push((path.to_string(), format!("must have required property '{name}'")));
                }
            }
        }
        if let Some(Value::Object(dependencies)) = object.get("dependencies") {
            for (name, dependency) in dependencies {
                if !map.contains_key(name) {
                    continue;
                }
                match dependency {
                    Value::Array(needed) => {
                        let missing: Vec<&str> = needed.iter().filter_map(Value::as_str).filter(|need| !map.contains_key(*need)).collect();
                        if let Some(first) = missing.first() {
                            errors.push((path.to_string(), format!("must have property {first} when property {name} is present")));
                        }
                    }
                    schema => validate(root, schema, value, path, errors),
                }
            }
        }
        if let Some(names) = object.get("propertyNames") {
            for name in map.keys() {
                let mut local = Vec::new();
                validate(root, names, &Value::String(name.clone()), path, &mut local);
                if !local.is_empty() {
                    errors.extend(local);
                    errors.push((path.to_string(), "property name must be valid".to_string()));
                }
            }
        }
        let declared = object.get("properties").and_then(Value::as_object);
        let patterns: Vec<(&String, fancy_regex::Regex)> = object
            .get("patternProperties")
            .and_then(Value::as_object)
            .map(|map| map.keys().filter_map(|pattern| fancy_regex::Regex::new(pattern).ok().map(|regex| (pattern, regex))).collect())
            .unwrap_or_default();
        if let Some(additional) = object.get("additionalProperties") {
            for (name, item) in map {
                let known = declared.is_some_and(|declared| declared.contains_key(name))
                    || patterns.iter().any(|(_, regex)| regex.is_match(name).unwrap_or(false));
                if known {
                    continue;
                }
                match additional {
                    Value::Bool(false) => errors.push((path.to_string(), format!("must NOT have additional properties ('{name}' is not allowed)"))),
                    Value::Bool(true) => {}
                    schema => validate(root, schema, item, &format!("{path}/{}", escape(name)), errors),
                }
            }
        }
        if let Some(declared) = declared {
            for (name, schema) in declared {
                if let Some(item) = map.get(name) {
                    validate(root, schema, item, &format!("{path}/{}", escape(name)), errors);
                }
            }
        }
        for (pattern, regex) in &patterns {
            let schema = &object["patternProperties"][pattern.as_str()];
            for (name, item) in map {
                if regex.is_match(name).unwrap_or(false) {
                    validate(root, schema, item, &format!("{path}/{}", escape(name)), errors);
                }
            }
        }
    }
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if let Some(target) = resolve(root, reference) {
            validate(root, target, value, path, errors);
        }
    }
    if let Some(expected) = object.get("const") {
        if !equal(expected, value) {
            errors.push((path.to_string(), format!("must be equal to constant: {}", json(expected))));
        }
    }
    if let Some(Value::Array(allowed)) = object.get("enum") {
        if !allowed.iter().any(|item| equal(item, value)) {
            errors.push((path.to_string(), format!("must be equal to one of the allowed values: {}", json(&Value::Array(allowed.clone())))));
        }
    }
    if let Some(not) = object.get("not") {
        if valid(root, not, value, path) {
            errors.push((path.to_string(), "must NOT be valid".to_string()));
        }
    }
    if let Some(Value::Array(branches)) = object.get("anyOf") {
        let mut inner = Vec::new();
        let mut any = false;
        for branch in branches {
            let mut local = Vec::new();
            validate(root, branch, value, path, &mut local);
            if local.is_empty() {
                any = true;
                break;
            }
            inner.extend(local);
        }
        if !any {
            errors.extend(inner);
            errors.push((path.to_string(), "must match a schema in anyOf".to_string()));
        }
    }
    if let Some(Value::Array(branches)) = object.get("oneOf") {
        let mut inner = Vec::new();
        let mut passing = 0;
        for branch in branches {
            let mut local = Vec::new();
            validate(root, branch, value, path, &mut local);
            if local.is_empty() {
                passing += 1;
            } else {
                inner.extend(local);
            }
        }
        if passing == 0 {
            errors.extend(inner);
        }
        if passing != 1 {
            errors.push((path.to_string(), "must match exactly one schema in oneOf".to_string()));
        }
    }
    if let Some(Value::Array(branches)) = object.get("allOf") {
        for branch in branches {
            validate(root, branch, value, path, errors);
        }
    }
    if let Some(condition) = object.get("if") {
        let (branch, label) = if valid(root, condition, value, path) { (object.get("then"), "then") } else { (object.get("else"), "else") };
        if let Some(branch) = branch {
            let before = errors.len();
            validate(root, branch, value, path, errors);
            if errors.len() > before {
                errors.push((path.to_string(), format!("must match \"{label}\" schema")));
            }
        }
    }
}

fn validate_extra_item(root: &Value, extra: &Value, item: &Value, path: &str, tuple: usize, errors: &mut Errors) {
    match extra {
        Value::Bool(false) => errors.push((path.rsplit_once('/').map_or(String::new(), |(parent, _)| parent.to_string()), format!("must NOT have more than {tuple} items"))),
        Value::Bool(true) => {}
        schema => validate(root, schema, item, path, errors),
    }
}

fn num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}
