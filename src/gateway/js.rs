use indexmap::IndexMap;

#[derive(Clone, Debug, PartialEq)]
pub enum Js {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(IndexMap<String, Js>),
}

impl Js {
    pub fn kind(&self) -> &'static str {
        match self {
            Js::Undefined => "undefined",
            Js::Null => "null",
            Js::Bool(_) => "boolean",
            Js::Num(n) if n.is_nan() => "nan",
            Js::Num(_) => "number",
            Js::Str(_) => "string",
            Js::Arr(_) => "array",
            Js::Obj(_) => "object",
        }
    }

    pub fn is_undefined(&self) -> bool {
        matches!(self, Js::Undefined)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Js::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&IndexMap<String, Js>> {
        match self {
            Js::Obj(map) => Some(map),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&Vec<Js>> {
        match self {
            Js::Arr(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_num(&self) -> Option<f64> {
        match self {
            Js::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Js::Bool(flag) => Some(*flag),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> &Js {
        static UNDEFINED: Js = Js::Undefined;
        match self {
            Js::Obj(map) => map.get(key).unwrap_or(&UNDEFINED),
            _ => &UNDEFINED,
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Js::Undefined | Js::Null => false,
            Js::Bool(flag) => *flag,
            Js::Num(n) => *n != 0.0 && !n.is_nan(),
            Js::Str(text) => !text.is_empty(),
            Js::Arr(_) | Js::Obj(_) => true,
        }
    }

    pub fn key_string(&self) -> String {
        match self {
            Js::Undefined => "undefined".into(),
            Js::Null => "null".into(),
            Js::Bool(flag) => flag.to_string(),
            Js::Num(n) => number(*n),
            Js::Str(text) => text.clone(),
            Js::Arr(items) => items
                .iter()
                .map(|item| if matches!(item, Js::Undefined | Js::Null) { String::new() } else { item.key_string() })
                .collect::<Vec<_>>()
                .join(","),
            Js::Obj(_) => "[object Object]".into(),
        }
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        write(&mut out, self, None, 0);
        out
    }

    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        write(&mut out, self, Some(2), 0);
        out
    }

    pub fn to_value(&self) -> serde_json::Value {
        serde_json::from_str(&self.to_json()).unwrap_or(serde_json::Value::Null)
    }

    pub fn from_value(value: &serde_json::Value) -> Js {
        match value {
            serde_json::Value::Null => Js::Null,
            serde_json::Value::Bool(flag) => Js::Bool(*flag),
            serde_json::Value::Number(n) => Js::Num(n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(text) => Js::Str(text.clone()),
            serde_json::Value::Array(items) => Js::Arr(items.iter().map(Js::from_value).collect()),
            serde_json::Value::Object(map) => Js::Obj(map.iter().map(|(k, v)| (k.clone(), Js::from_value(v))).collect()),
        }
    }
}

pub fn number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let magnitude = value.abs();
    if (1e-6..1e21).contains(&magnitude) {
        return format!("{value}");
    }
    let formatted = format!("{value:e}");
    let (mantissa, exponent) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    if exponent.starts_with('-') {
        format!("{mantissa}e{exponent}")
    } else {
        format!("{mantissa}e+{exponent}")
    }
}

pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn newline(out: &mut String, indent: Option<usize>, depth: usize) {
    if let Some(step) = indent {
        out.push('\n');
        for _ in 0..step * depth {
            out.push(' ');
        }
    }
}

fn write(out: &mut String, value: &Js, indent: Option<usize>, depth: usize) {
    match value {
        Js::Undefined | Js::Null => out.push_str("null"),
        Js::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Js::Num(n) if !n.is_finite() => out.push_str("null"),
        Js::Num(n) => out.push_str(&number(*n)),
        Js::Str(text) => out.push_str(&quote(text)),
        Js::Arr(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, indent, depth + 1);
                write(out, item, indent, depth + 1);
            }
            newline(out, indent, depth);
            out.push(']');
        }
        Js::Obj(map) => {
            let entries: Vec<_> = map.iter().filter(|(_, v)| !v.is_undefined()).collect();
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, indent, depth + 1);
                out.push_str(&quote(key));
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write(out, item, indent, depth + 1);
            }
            newline(out, indent, depth);
            out.push('}');
        }
    }
}

pub fn obj<const N: usize>(pairs: [(&str, Js); N]) -> Js {
    Js::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn s(text: impl Into<String>) -> Js {
    Js::Str(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stringify_matches_javascript() {
        let value = obj([("a", Js::Num(1.0)), ("b", Js::Undefined), ("c", Js::Arr(vec![Js::Undefined, Js::Num(f64::NAN)])), ("d", Js::Num(6.02e23))]);
        assert_eq!(value.to_json(), r#"{"a":1,"c":[null,null],"d":6.02e+23}"#);
        assert_eq!(obj([("k", Js::Arr(vec![s("x")]))]).to_json_pretty(), "{\n  \"k\": [\n    \"x\"\n  ]\n}");
        assert_eq!(Js::Obj(IndexMap::new()).to_json_pretty(), "{}");
        assert_eq!(number(1.5e-7), "1.5e-7");
        assert_eq!(number(0.5), "0.5");
    }
}
