use serde_json::{Map, Value};

const MAX_DEPTH: i32 = 32;
const MAX_NODES: i64 = 100_000;
const QUOTED_NAME: usize = 80;
const QUOTED_PATH: usize = 300;

const TYPES: [&str; 7] = ["object", "array", "string", "integer", "number", "boolean", "null"];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    reason: &'static str,
    whole: bool,
    pub(crate) message: String,
}

impl Finding {
    pub(crate) fn why(&self) -> &'static str {
        if self.reason == "root_not_object" {
            "the API only accepts an object-rooted tool input schema, so every request would be rejected"
        } else if self.whole {
            "no output can satisfy this schema, so StructuredOutput validation would fail on every attempt"
        } else {
            "one property or item sub-schema admits no value, so any output that fills it in fails validation"
        }
    }
}

pub(crate) fn lint(schema: &Value) -> Option<Finding> {
    let root = schema.as_object()?;
    if root.get("type").and_then(Value::as_str) != Some("object") {
        return Some(Finding {
            reason: "root_not_object",
            whole: true,
            message: "the root schema must declare type: 'object' (the API rejects any other root type for a tool input schema); wrap arrays or primitives in an object property".into(),
        });
    }
    let mut remaining = MAX_NODES;
    walk(schema, "", true, MAX_DEPTH, &mut remaining)
}

fn walk(node: &Value, path: &str, whole: bool, depth: i32, remaining: &mut i64) -> Option<Finding> {
    if depth <= 0 {
        return None;
    }
    *remaining -= 1;
    if *remaining < 0 {
        return None;
    }
    let object = node.as_object()?;
    if object.contains_key("$ref") {
        return None;
    }
    let types = declared_types(object);
    if let Some((reason, message)) = contradiction(object, path, types.as_deref()) {
        return Some(Finding { reason, whole, message });
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        if admits(types.as_deref(), "object") {
            let required: Vec<&str> = object.get("required").and_then(Value::as_array).map(|list| list.iter().filter_map(plain_name).collect()).unwrap_or_default();
            let only_object = is_only(types.as_deref(), "object");
            for (name, child) in properties {
                if name == "__proto__" {
                    continue;
                }
                let pointer = format!("{path}/properties/{}", pointer_token(name));
                if let Some(found) = walk(child, &pointer, whole && only_object && required.contains(&name.as_str()), depth - 1, remaining) {
                    return Some(found);
                }
            }
        }
    }
    if let Some(items) = object.get("items").filter(|items| items.is_object()) {
        if admits(types.as_deref(), "array") {
            return walk(items, &format!("{path}/items"), false, depth - 1, remaining);
        }
    }
    None
}

fn contradiction(object: &Map<String, Value>, path: &str, types: Option<&[String]>) -> Option<(&'static str, String)> {
    let place = if path.is_empty() { "the root object".to_string() } else { format!("the sub-schema at {}", shown_path(path)) };
    let required = object.get("required");
    if is_only(types, "object")
        && required.is_some_and(Value::is_array)
        && object.get("additionalProperties") == Some(&Value::Bool(false))
        && !object.contains_key("patternProperties")
    {
        let declared = object.get("properties").and_then(Value::as_object);
        for name in required.and_then(Value::as_array).into_iter().flatten().filter_map(plain_name) {
            if !declared.is_some_and(|declared| declared.contains_key(name)) {
                return Some((
                    "required_property_forbidden",
                    format!(
                        "{place} lists \"{}\" in required but does not declare it in properties, and additionalProperties is false, so no object can satisfy it \u{2014} declare the property or drop it from required",
                        quoted(name)
                    ),
                ));
            }
        }
    }
    let enumeration = object.get("enum").and_then(Value::as_array).filter(|list| !list.is_empty());
    if let (Some(types), Some(values)) = (types, enumeration) {
        if !values.iter().any(|value| type_admits(types, value)) {
            return Some((
                "enum_type_mismatch",
                format!("{place} declares type {} but none of its enum values has that type, so no value can satisfy it \u{2014} change type to match the enum values or vice versa", type_list(types)),
            ));
        }
    }
    if let Some(constant) = object.get("const") {
        if let Some(types) = types {
            if !type_admits(types, constant) {
                return Some((
                    "const_mismatch",
                    format!("{place} declares type {} but its const value does not have that type, so no value can satisfy it", type_list(types)),
                ));
            }
        }
        if let Some(values) = enumeration {
            if is_primitive(constant) && !values.iter().any(|value| value == constant) {
                return Some(("const_mismatch", format!("{place} has a const value that is not one of its enum values, so no value can satisfy it")));
            }
        }
    }
    crossed_bounds(object, types).map(|bounds| ("crossed_bounds", format!("{place} has {bounds}, so no value can satisfy it")))
}

fn crossed_bounds(object: &Map<String, Value>, types: Option<&[String]>) -> Option<String> {
    let number = |key: &str| object.get(key).and_then(Value::as_f64).filter(|value| value.is_finite());
    if is_only(types, "number") || is_only(types, "integer") || is_pair(types, "number", "integer") {
        let (minimum, exclusive_minimum, maximum, exclusive_maximum) = (number("minimum"), number("exclusiveMinimum"), number("maximum"), number("exclusiveMaximum"));
        let low = match (exclusive_minimum, minimum) {
            (Some(exclusive), None) => Some((exclusive, true, "exclusiveMinimum")),
            (Some(exclusive), Some(inclusive)) if exclusive >= inclusive => Some((exclusive, true, "exclusiveMinimum")),
            (_, Some(inclusive)) => Some((inclusive, false, "minimum")),
            _ => None,
        };
        let high = match (exclusive_maximum, maximum) {
            (Some(exclusive), None) => Some((exclusive, true, "exclusiveMaximum")),
            (Some(exclusive), Some(inclusive)) if exclusive <= inclusive => Some((exclusive, true, "exclusiveMaximum")),
            (_, Some(inclusive)) => Some((inclusive, false, "maximum")),
            _ => None,
        };
        if let (Some((low_value, low_exclusive, low_key)), Some((high_value, high_exclusive, high_key))) = (low, high) {
            if low_value > high_value || (low_value == high_value && (low_exclusive || high_exclusive)) {
                return Some(format!("{low_key} {} and {high_key} {}, which admit no number", js_number(low_value), js_number(high_value)));
            }
        }
    }
    if is_only(types, "string") {
        if let Some(found) = crossed(object, "minLength", "maxLength") {
            return Some(found);
        }
    }
    if is_only(types, "array") {
        if let Some(found) = crossed(object, "minItems", "maxItems") {
            return Some(found);
        }
    }
    if is_only(types, "object") {
        if let Some(found) = crossed(object, "minProperties", "maxProperties") {
            return Some(found);
        }
        if let (Some(maximum), Some(required)) = (number("maxProperties"), object.get("required").and_then(Value::as_array)) {
            let count = required.iter().filter(|name| plain_name(name).is_some()).count() as f64;
            if count > maximum {
                return Some(format!("{} required properties but maxProperties {}", js_number(count), js_number(maximum)));
            }
        }
    }
    None
}

fn crossed(object: &Map<String, Value>, low: &str, high: &str) -> Option<String> {
    let number = |key: &str| object.get(key).and_then(Value::as_f64).filter(|value| value.is_finite());
    match (number(low), number(high)) {
        (Some(min), Some(max)) if min > max => Some(format!("{low} {} greater than {high} {}", js_number(min), js_number(max))),
        _ => None,
    }
}

fn declared_types(object: &Map<String, Value>) -> Option<Vec<String>> {
    let mut types: Vec<String> = match object.get("type")? {
        Value::String(name) if TYPES.contains(&name.as_str()) => vec![name.clone()],
        Value::Array(list) if !list.is_empty() && list.len() <= TYPES.len() => {
            let names: Option<Vec<String>> = list.iter().map(|name| name.as_str().filter(|name| TYPES.contains(name)).map(str::to_string)).collect();
            names?
        }
        _ => return None,
    };
    if object.get("nullable") == Some(&Value::Bool(true)) && !types.iter().any(|name| name == "null") {
        types.push("null".into());
    }
    Some(types)
}

fn admits(types: Option<&[String]>, name: &str) -> bool {
    types.is_none_or(|types| types.iter().any(|declared| declared == name))
}

fn is_only(types: Option<&[String]>, name: &str) -> bool {
    types.is_some_and(|types| types.len() == 1 && types[0] == name)
}

fn is_pair(types: Option<&[String]>, first: &str, second: &str) -> bool {
    types.is_some_and(|types| types.len() == 2 && ((types[0] == first && types[1] == second) || (types[0] == second && types[1] == first)))
}

fn type_admits(types: &[String], value: &Value) -> bool {
    types.iter().any(|name| match name.as_str() {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    })
}

fn is_primitive(value: &Value) -> bool {
    matches!(value, Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn plain_name(value: &Value) -> Option<&str> {
    const PROTOTYPE: [&str; 12] = [
        "constructor", "__proto__", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__", "__lookupSetter__",
        "isPrototypeOf", "propertyIsEnumerable", "toString", "valueOf", "toLocaleString",
    ];
    value.as_str().filter(|name| !PROTOTYPE.contains(name))
}

fn type_list(types: &[String]) -> String {
    if types.len() == 1 {
        format!("'{}'", types[0])
    } else {
        format!("[{}]", types.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", "))
    }
}

fn pointer_token(name: &str) -> String {
    quoted(name).replace('~', "~0").replace('/', "~1")
}

fn shown_path(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() > QUOTED_PATH {
        format!("\u{2026}{}", chars[chars.len() - QUOTED_PATH..].iter().collect::<String>())
    } else {
        path.to_string()
    }
}

fn quoted(name: &str) -> String {
    let mut collapsed = String::new();
    let mut spaced = false;
    for c in name.chars() {
        if c.is_whitespace() {
            if !spaced {
                collapsed.push(' ');
            }
            spaced = true;
        } else if !c.is_control() {
            collapsed.push(c);
            spaced = false;
        }
    }
    if collapsed.chars().count() > QUOTED_NAME {
        format!("{}\u{2026}", collapsed.chars().take(QUOTED_NAME).collect::<String>())
    } else {
        collapsed
    }
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{}", value as i128)
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn found(schema: Value) -> Finding {
        lint(&schema).expect("a finding")
    }

    #[test]
    fn a_root_that_is_not_an_object_is_refused_before_the_walk() {
        let finding = found(json!({"type": "array", "items": {"type": "string"}}));
        assert_eq!(finding.why(), "the API only accepts an object-rooted tool input schema, so every request would be rejected");
        assert!(finding.message.starts_with("the root schema must declare type: 'object'"));
        assert!(lint(&json!({"properties": {}})).is_some());
    }

    #[test]
    fn a_required_property_the_schema_forbids_is_named_with_its_place() {
        let finding = found(json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a", "b"], "additionalProperties": false}));
        assert_eq!(finding.why(), "no output can satisfy this schema, so StructuredOutput validation would fail on every attempt");
        assert!(finding.message.starts_with("the root object lists \"b\" in required but does not declare it in properties"), "{}", finding.message);
    }

    #[test]
    fn a_branch_nobody_has_to_fill_is_only_a_subschema_finding() {
        let finding = found(json!({"type": "object", "properties": {"n": {"type": "integer", "minimum": 5, "maximum": 3}}}));
        assert_eq!(finding.why(), "one property or item sub-schema admits no value, so any output that fills it in fails validation");
        assert_eq!(finding.message, "the sub-schema at /properties/n has minimum 5 and maximum 3, which admit no number, so no value can satisfy it");
        let required = found(json!({"type": "object", "properties": {"n": {"type": "string", "minLength": 3, "maxLength": 1}}, "required": ["n"]}));
        assert_eq!(required.why(), "no output can satisfy this schema, so StructuredOutput validation would fail on every attempt");
        assert_eq!(required.message, "the sub-schema at /properties/n has minLength 3 greater than maxLength 1, so no value can satisfy it");
    }

    #[test]
    fn enum_and_const_that_contradict_the_type_are_found_and_satisfiable_schemas_pass() {
        assert!(found(json!({"type": "object", "properties": {"k": {"type": "string", "enum": [1, 2]}}})).message.contains("declares type 'string' but none of its enum values has that type"));
        assert!(found(json!({"type": "object", "properties": {"k": {"const": "x", "enum": ["y"]}}})).message.contains("const value that is not one of its enum values"));
        assert!(lint(&json!({"type": "object", "properties": {"k": {"type": ["string", "null"], "enum": [null]}, "r": {"$ref": "#/$defs/x"}}})).is_none());
        assert!(lint(&json!({"type": "object", "properties": {"n": {"type": "number", "exclusiveMinimum": 1, "maximum": 1}}})).is_some());
    }
}
