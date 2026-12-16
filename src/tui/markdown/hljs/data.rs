use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

pub(super) type ModeKey = u32;

pub(super) type Field<T> = Option<Option<T>>;

#[derive(Clone, Debug)]
pub(super) enum Pat {
    Str(String),
    Re(String),
    List(Vec<Pat>),
    Truthy,
    Falsy,
}

impl Pat {
    pub(super) fn truthy(&self) -> bool {
        match self {
            Pat::Str(text) => !text.is_empty(),
            Pat::Falsy => false,
            _ => true,
        }
    }

    pub(super) fn source(&self) -> &str {
        match self {
            Pat::Str(text) | Pat::Re(text) => text,
            _ => "",
        }
    }

    pub(super) fn probe_source(&self) -> &str {
        match self {
            Pat::Str(text) | Pat::Re(text) => text,
            other if other.truthy() => r"\b\B",
            _ => "",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum ScopeVal {
    Str(String),
    Map(Vec<(usize, String)>),
    Null,
}

#[derive(Clone, Debug)]
pub(super) enum Kw {
    Str(String),
    List(Vec<String>),
    Obj { pattern: Option<Pat>, has_pattern: bool, entries: Vec<(String, Kw)> },
    Falsy,
}

impl Kw {
    pub(super) fn truthy(&self) -> bool {
        match self {
            Kw::Str(text) => !text.is_empty(),
            Kw::Falsy => false,
            _ => true,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Contained {
    Mode(ModeKey),
    SelfRef,
    List(Vec<Contained>),
}

#[derive(Clone, Debug)]
pub(super) enum SubLang {
    Str(String),
    List(Vec<String>),
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Callback {
    SameAsBeginBegin,
    SameAsBeginEnd,
    ShebangBegin,
    GcodeBegin,
    HeredocBegin,
    HeredocEnd,
    JsxOpeningTag,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RawMode {
    pub aliases: Field<Vec<String>>,
    pub case_insensitive: Field<bool>,
    pub unicode_regex: Field<bool>,
    pub class_name_aliases: Field<Vec<(String, String)>>,
    pub disable_autodetect: Field<bool>,
    pub superset_of: Field<String>,
    pub begin: Field<Pat>,
    pub end: Field<Pat>,
    pub match_: Field<Pat>,
    pub illegal: Field<Pat>,
    pub before_match: Field<Pat>,
    pub scope: Field<ScopeVal>,
    pub class_name: Field<ScopeVal>,
    pub begin_scope: Field<ScopeVal>,
    pub end_scope: Field<ScopeVal>,
    pub keywords: Field<Kw>,
    pub begin_keywords: Field<String>,
    pub relevance: Field<f64>,
    pub contains: Field<Vec<Contained>>,
    pub variants: Field<Vec<ModeKey>>,
    pub starts: Field<ModeKey>,
    pub ends_with_parent: Field<bool>,
    pub ends_parent: Field<bool>,
    pub exclude_begin: Field<bool>,
    pub exclude_end: Field<bool>,
    pub return_begin: Field<bool>,
    pub return_end: Field<bool>,
    pub skip: Field<bool>,
    pub starts_blanks: Field<bool>,
    pub sub_language: Field<SubLang>,
    pub on_begin: Field<Callback>,
    pub on_end: Field<Callback>,
}

pub(super) fn get<T>(field: &Field<T>) -> Option<&T> {
    field.as_ref().and_then(Option::as_ref)
}

pub(super) fn flag(field: &Field<bool>) -> bool {
    get(field).copied().unwrap_or(false)
}

macro_rules! each_field {
    ($m:ident) => {
        $m!(aliases case_insensitive unicode_regex class_name_aliases disable_autodetect superset_of begin end match_
            illegal before_match scope class_name begin_scope end_scope keywords begin_keywords relevance contains
            variants starts ends_with_parent ends_parent exclude_begin exclude_end return_begin return_end skip
            starts_blanks sub_language on_begin on_end)
    };
}

impl RawMode {
    pub(super) fn inherit(&self, over: &RawMode) -> RawMode {
        let mut out = self.clone();
        macro_rules! take {
            ($($name:ident)*) => {
                $(if over.$name.is_some() {
                    out.$name = over.$name.clone();
                })*
            };
        }
        each_field!(take);
        out
    }
}

pub(super) struct Data {
    pub modes: Vec<RawMode>,
    pub languages: HashMap<String, ModeKey>,
    pub ids: Vec<String>,
    pub aliases: HashMap<String, String>,
    pub deps: HashMap<String, Vec<String>>,
    pub core: Vec<String>,
}

pub(super) static DATA: LazyLock<Data> = LazyLock::new(|| {
    let text = crate::bundled_assets::HLJS_GRAMMARS.decode();
    let value: Value = serde_json::from_str(&text).expect("bundled grammars parse");
    Data::from_json(&value)
});

impl Data {
    fn from_json(value: &Value) -> Data {
        let modes = value["modes"].as_array().map(|modes| modes.iter().map(mode).collect()).unwrap_or_default();
        let languages = value["languages"]
            .as_object()
            .map(|map| map.iter().filter_map(|(id, root)| Some((id.clone(), root.as_u64()? as ModeKey))).collect())
            .unwrap_or_default();
        let strings = |value: &Value| -> Vec<String> {
            value.as_array().map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect()).unwrap_or_default()
        };
        Data {
            modes,
            languages,
            ids: strings(&value["ids"]),
            aliases: value["aliases"]
                .as_object()
                .map(|map| map.iter().filter_map(|(alias, id)| Some((alias.clone(), id.as_str()?.to_string()))).collect())
                .unwrap_or_default(),
            deps: value["deps"].as_object().map(|map| map.iter().map(|(id, list)| (id.clone(), strings(list))).collect()).unwrap_or_default(),
            core: strings(&value["core"]),
        }
    }
}

fn is_undefined(value: &Value) -> bool {
    value.get("undef").and_then(Value::as_bool) == Some(true)
}

fn field<T>(object: &serde_json::Map<String, Value>, key: &str, read: impl Fn(&Value) -> T) -> Field<T> {
    let value = object.get(key)?;
    if is_undefined(value) {
        return Some(None);
    }
    Some(Some(read(value)))
}

fn field_opt<T>(object: &serde_json::Map<String, Value>, key: &str, read: impl Fn(&Value) -> Option<T>) -> Field<T> {
    let value = object.get(key)?;
    if is_undefined(value) {
        return Some(None);
    }
    Some(read(value))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn pat(value: &Value) -> Pat {
    match value {
        Value::String(text) => Pat::Str(text.clone()),
        Value::Array(items) => Pat::List(items.iter().map(pat).collect()),
        Value::Object(object) => match object.get("re").and_then(Value::as_str) {
            Some(source) => Pat::Re(source.to_string()),
            None => Pat::Truthy,
        },
        other if truthy(other) => Pat::Truthy,
        _ => Pat::Falsy,
    }
}

fn scope_val(value: &Value) -> ScopeVal {
    match value {
        Value::String(text) => ScopeVal::Str(text.clone()),
        Value::Object(object) => ScopeVal::Map(
            object
                .iter()
                .filter_map(|(key, scope)| Some((key.parse().ok()?, scope.as_str().unwrap_or("").to_string())))
                .collect(),
        ),
        _ => ScopeVal::Null,
    }
}

fn kw(value: &Value) -> Kw {
    match value {
        Value::String(text) => Kw::Str(text.clone()),
        Value::Array(items) => Kw::List(items.iter().map(|item| item.as_str().unwrap_or("").to_string()).collect()),
        Value::Object(object) => Kw::Obj {
            pattern: object.get("$pattern").map(pat),
            has_pattern: object.contains_key("$pattern"),
            entries: object.iter().filter(|(key, _)| key.as_str() != "$pattern").map(|(key, value)| (key.clone(), kw(value))).collect(),
        },
        _ => Kw::Falsy,
    }
}

fn contained(value: &Value) -> Contained {
    match value {
        Value::Array(items) => Contained::List(items.iter().map(contained).collect()),
        Value::Number(index) => Contained::Mode(index.as_u64().unwrap_or(0) as ModeKey),
        _ => Contained::SelfRef,
    }
}

fn callback(value: &Value) -> Callback {
    match value.get("fn").and_then(Value::as_str).unwrap_or("") {
        "same_as_begin.begin" => Callback::SameAsBeginBegin,
        "same_as_begin.end" => Callback::SameAsBeginEnd,
        "shebang.begin" => Callback::ShebangBegin,
        "gcode.begin" => Callback::GcodeBegin,
        "heredoc.begin" => Callback::HeredocBegin,
        "heredoc.end" => Callback::HeredocEnd,
        "jsx.opening_tag" => Callback::JsxOpeningTag,
        other => panic!("bundled grammars name an unknown callback {other}"),
    }
}

fn mode(value: &Value) -> RawMode {
    let Some(object) = value.as_object() else { return RawMode::default() };
    let boolean = |value: &Value| truthy(value);
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    RawMode {
        aliases: field(object, "aliases", |value| match value {
            Value::String(alias) => vec![alias.clone()],
            other => other.as_array().map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        }),
        case_insensitive: field(object, "case_insensitive", boolean),
        unicode_regex: field(object, "unicodeRegex", boolean),
        class_name_aliases: field(object, "classNameAliases", |value| {
            value.as_object().map(|map| map.iter().map(|(from, to)| (from.clone(), text(to))).collect()).unwrap_or_default()
        }),
        disable_autodetect: field(object, "disableAutodetect", boolean),
        superset_of: field(object, "supersetOf", text),
        begin: field(object, "begin", pat),
        end: field(object, "end", pat),
        match_: field(object, "match", pat),
        illegal: field(object, "illegal", pat),
        before_match: field(object, "beforeMatch", pat),
        scope: field(object, "scope", scope_val),
        class_name: field(object, "className", scope_val),
        begin_scope: field(object, "beginScope", scope_val),
        end_scope: field(object, "endScope", scope_val),
        keywords: field(object, "keywords", kw),
        begin_keywords: field(object, "beginKeywords", text),
        relevance: field(object, "relevance", |value| value.as_f64().unwrap_or(f64::NAN)),
        contains: field_opt(object, "contains", |value| value.as_array().map(|items| items.iter().map(contained).collect())),
        variants: field_opt(object, "variants", |value| {
            value.as_array().map(|items| items.iter().filter_map(|item| item.as_u64().map(|index| index as ModeKey)).collect())
        }),
        starts: field_opt(object, "starts", |value| value.as_u64().map(|index| index as ModeKey)),
        ends_with_parent: field(object, "endsWithParent", boolean),
        ends_parent: field(object, "endsParent", boolean),
        exclude_begin: field(object, "excludeBegin", boolean),
        exclude_end: field(object, "excludeEnd", boolean),
        return_begin: field(object, "returnBegin", boolean),
        return_end: field(object, "returnEnd", boolean),
        skip: field(object, "skip", boolean),
        starts_blanks: field(object, "startsBlanks", boolean),
        sub_language: field(object, "subLanguage", |value| match value {
            Value::String(name) => SubLang::Str(name.clone()),
            Value::Array(items) => SubLang::List(items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect()),
            _ => SubLang::Null,
        }),
        on_begin: field(object, "on:begin", callback),
        on_end: field(object, "on:end", callback),
    }
}
