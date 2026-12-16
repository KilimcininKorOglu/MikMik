use serde_json::Value;

use crate::memory_stamp::yaml::{stringify_any, Yaml};

fn convert(value: &Value) -> Yaml {
    match value {
        Value::Null => Yaml::Null,
        Value::Bool(flag) => Yaml::Bool(*flag),
        Value::Number(number) => Yaml::Number(number.as_f64().unwrap_or(0.0)),
        Value::String(text) => Yaml::Text(text.clone()),
        Value::Array(items) => Yaml::List(items.iter().map(convert).collect()),
        Value::Object(map) => Yaml::Map(map.iter().map(|(key, value)| (key.clone(), convert(value))).collect()),
    }
}

pub(crate) fn stringify(value: &Value) -> String {
    stringify_any(&convert(value))
}
