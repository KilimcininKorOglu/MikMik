use indexmap::IndexMap;

use super::js::{number, Js};

pub type Fields = IndexMap<String, Js>;

pub struct Ctx {
    pub issues: Vec<Js>,
    pub path: Vec<Js>,
}

pub fn push(ctx: &mut Ctx, mut fields: Fields, fallback: &str) {
    let mut path = ctx.path.clone();
    if let Some(Js::Arr(own)) = fields.get("path") {
        path.extend(own.iter().cloned());
    }
    fields.insert("path".into(), Js::Arr(path));
    let message = match fields.get("message") {
        None | Some(Js::Undefined) | Some(Js::Null) => Js::Str(fallback.into()),
        Some(message) => message.clone(),
    };
    fields.insert("message".into(), message);
    ctx.issues.push(Js::Obj(fields));
}

pub fn fields<const N: usize>(pairs: [(&str, Js); N]) -> Fields {
    pairs.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

pub fn custom(message: impl Into<String>) -> Fields {
    fields([("code", Js::Str("custom".into())), ("message", Js::Str(message.into()))])
}

pub fn custom_at(path: Vec<Js>, message: impl Into<String>) -> Fields {
    fields([("code", Js::Str("custom".into())), ("path", Js::Arr(path)), ("message", Js::Str(message.into()))])
}

pub fn key(name: &str) -> Js {
    Js::Str(name.into())
}

pub struct Adder<'a> {
    ctx: &'a mut Ctx,
    fatal: bool,
}

impl Adder<'_> {
    pub fn add(&mut self, fields: Fields) {
        self.fatal |= fields.get("fatal").is_some_and(Js::truthy);
        push(self.ctx, fields, "Invalid input");
    }
}

type Refinement = Box<dyn Fn(&Js, &mut Adder)>;
type Transform = Box<dyn Fn(Js, &mut Adder) -> Js>;

#[derive(Clone, Copy, Default)]
pub struct Wording {
    pub required: Option<&'static str>,
    pub invalid: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq)]
enum SizeKind {
    Min,
    Max,
    Exact,
}

pub struct Size {
    kind: SizeKind,
    bound: usize,
    message: Option<String>,
}

pub enum StrStep {
    Size(Size),
    Trim,
    Check { test: Box<dyn Fn(&str) -> bool>, validation: &'static str, fallback: &'static str, message: Option<String> },
}

pub enum NumStep {
    Limit { minimum: bool, bound: f64, inclusive: bool, message: Option<String> },
    Int(Option<String>),
}

pub enum Schema {
    Str(Vec<StrStep>),
    Num { coerce: bool, steps: Vec<NumStep> },
    Kind(&'static str),
    Any,
    Literal(Js),
    Enum(Vec<&'static str>),
    Array { item: Box<Schema>, wording: Wording, exact: Option<Size>, min: Option<Size>, max: Option<Size> },
    Object { shape: Vec<(&'static str, Schema)>, strict: bool },
    Record { key: Box<Schema>, value: Box<Schema> },
    Union(Vec<Schema>),
    Discriminated { tag: &'static str, options: Vec<Schema> },
    Optional(Box<Schema>),
    Nullable(Box<Schema>),
    Default(Box<Schema>, Js),
    Refine(Box<Schema>, Refinement),
    Transform(Box<Schema>, Transform),
    Pipe(Box<Schema>, Box<Schema>),
}

pub fn string() -> Schema {
    Schema::Str(Vec::new())
}

pub fn num() -> Schema {
    Schema::Num { coerce: false, steps: Vec::new() }
}

pub fn coerced() -> Schema {
    Schema::Num { coerce: true, steps: Vec::new() }
}

pub fn boolean() -> Schema {
    Schema::Kind("boolean")
}

pub fn unknown() -> Schema {
    Schema::Any
}

pub fn literal(value: Js) -> Schema {
    Schema::Literal(value)
}

pub fn one_of(options: &[&'static str]) -> Schema {
    Schema::Enum(options.to_vec())
}

pub fn array(item: Schema) -> Schema {
    array_worded(item, Wording::default())
}

pub fn array_worded(item: Schema, wording: Wording) -> Schema {
    Schema::Array { item: Box::new(item), wording, exact: None, min: None, max: None }
}

pub fn strict(shape: Vec<(&'static str, Schema)>) -> Schema {
    Schema::Object { shape, strict: true }
}

pub fn object(shape: Vec<(&'static str, Schema)>) -> Schema {
    Schema::Object { shape, strict: false }
}

pub fn record(value: Schema) -> Schema {
    record_keyed(string(), value)
}

pub fn record_keyed(key: Schema, value: Schema) -> Schema {
    Schema::Record { key: Box::new(key), value: Box::new(value) }
}

pub fn union(options: Vec<Schema>) -> Schema {
    Schema::Union(options)
}

pub fn discriminated(tag: &'static str, options: Vec<Schema>) -> Schema {
    Schema::Discriminated { tag, options }
}

impl Schema {
    pub fn shape_keys(&self) -> Vec<&'static str> {
        match self {
            Schema::Object { shape, .. } => shape.iter().map(|(name, _)| *name).collect(),
            Schema::Optional(inner) | Schema::Nullable(inner) | Schema::Default(inner, _) | Schema::Refine(inner, _) | Schema::Transform(inner, _) | Schema::Pipe(inner, _) => inner.shape_keys(),
            _ => Vec::new(),
        }
    }

    pub fn optional(self) -> Schema {
        Schema::Optional(Box::new(self))
    }

    pub fn nullable(self) -> Schema {
        Schema::Nullable(Box::new(self))
    }

    pub fn nullish(self) -> Schema {
        self.nullable().optional()
    }

    pub fn default(self, value: Js) -> Schema {
        Schema::Default(Box::new(self), value)
    }

    pub fn strict(self) -> Schema {
        match self {
            Schema::Object { shape, .. } => Schema::Object { shape, strict: true },
            other => other,
        }
    }

    pub fn super_refine(self, refine: impl Fn(&Js, &mut Adder) + 'static) -> Schema {
        Schema::Refine(Box::new(self), Box::new(refine))
    }

    pub fn refine(self, test: impl Fn(&Js) -> bool + 'static, message: &'static str) -> Schema {
        self.super_refine(move |value, ctx| {
            if !test(value) {
                ctx.add(custom(message));
            }
        })
    }

    pub fn refine_at(self, test: impl Fn(&Js) -> bool + 'static, path: &'static [&'static str], message: &'static str) -> Schema {
        self.super_refine(move |value, ctx| {
            if !test(value) {
                ctx.add(custom_at(path.iter().map(|segment| key(segment)).collect(), message));
            }
        })
    }

    pub fn refine_with(self, test: impl Fn(&Js) -> bool + 'static, message: impl Fn(&Js) -> String + 'static) -> Schema {
        self.super_refine(move |value, ctx| {
            if !test(value) {
                ctx.add(custom(message(value)));
            }
        })
    }

    pub fn transform(self, transform: impl Fn(Js, &mut Adder) -> Js + 'static) -> Schema {
        Schema::Transform(Box::new(self), Box::new(transform))
    }

    pub fn map(self, map: impl Fn(Js) -> Js + 'static) -> Schema {
        self.transform(move |value, _| map(value))
    }

    pub fn pipe(self, next: Schema) -> Schema {
        Schema::Pipe(Box::new(self), Box::new(next))
    }

    fn size(self, kind: SizeKind, bound: usize, message: Option<&str>) -> Schema {
        let size = Size { kind, bound, message: message.map(str::to_string) };
        match self {
            Schema::Str(mut steps) => {
                steps.push(StrStep::Size(size));
                Schema::Str(steps)
            }
            Schema::Array { item, wording, mut exact, mut min, mut max } => {
                match kind {
                    SizeKind::Min => min = Some(size),
                    SizeKind::Max => max = Some(size),
                    SizeKind::Exact => exact = Some(size),
                }
                Schema::Array { item, wording, exact, min, max }
            }
            other => other,
        }
    }

    pub fn min(self, bound: usize) -> Schema {
        self.size(SizeKind::Min, bound, None)
    }

    pub fn min_msg(self, bound: usize, message: &str) -> Schema {
        self.size(SizeKind::Min, bound, Some(message))
    }

    pub fn max(self, bound: usize) -> Schema {
        self.size(SizeKind::Max, bound, None)
    }

    fn str_step(self, step: StrStep) -> Schema {
        match self {
            Schema::Str(mut steps) => {
                steps.push(step);
                Schema::Str(steps)
            }
            other => other,
        }
    }

    pub fn trim(self) -> Schema {
        self.str_step(StrStep::Trim)
    }

    pub fn regex(self, test: impl Fn(&str) -> bool + 'static, message: &str) -> Schema {
        self.str_step(StrStep::Check { test: Box::new(test), validation: "regex", fallback: "Invalid", message: Some(message.into()) })
    }

    pub fn email(self) -> Schema {
        self.str_step(StrStep::Check { test: Box::new(email), validation: "email", fallback: "Invalid email", message: None })
    }

    pub fn url(self) -> Schema {
        self.str_step(StrStep::Check {
            test: Box::new(|text| reqwest::Url::parse(text).is_ok()),
            validation: "url",
            fallback: "Invalid url",
            message: None,
        })
    }

    fn num_step(self, step: NumStep) -> Schema {
        match self {
            Schema::Num { coerce, mut steps } => {
                steps.push(step);
                Schema::Num { coerce, steps }
            }
            other => other,
        }
    }

    fn limit(self, minimum: bool, bound: f64, inclusive: bool) -> Schema {
        self.num_step(NumStep::Limit { minimum, bound, inclusive, message: None })
    }

    pub fn nmin(self, bound: f64) -> Schema {
        self.limit(true, bound, true)
    }

    pub fn gt(self, bound: f64) -> Schema {
        self.limit(true, bound, false)
    }

    pub fn nmax(self, bound: f64) -> Schema {
        self.limit(false, bound, true)
    }

    pub fn positive(self) -> Schema {
        self.gt(0.0)
    }

    pub fn nonnegative(self) -> Schema {
        self.nmin(0.0)
    }

    pub fn int(self) -> Schema {
        self.num_step(NumStep::Int(None))
    }

    pub fn parse(&self, value: &Js) -> Result<Js, String> {
        let mut ctx = Ctx { issues: Vec::new(), path: Vec::new() };
        let read = self.read(value, &mut ctx);
        if ctx.issues.is_empty() {
            return Ok(read.unwrap_or(Js::Undefined));
        }
        Err(Js::Arr(ctx.issues).to_json_pretty())
    }

    pub fn read(&self, value: &Js, ctx: &mut Ctx) -> Option<Js> {
        match self {
            Schema::Str(steps) => {
                let Js::Str(text) = value else { return invalid_type("string", value, ctx, None) };
                let mut text = text.clone();
                for step in steps {
                    match step {
                        StrStep::Size(size) => check_size(size, "string", utf16_len(&text), ctx),
                        StrStep::Trim => text = js_trim(&text).to_string(),
                        StrStep::Check { test, validation, fallback, message } => {
                            if !test(&text) {
                                let message = message.clone().map_or(Js::Undefined, Js::Str);
                                push(ctx, fields([("validation", key(validation)), ("code", key("invalid_string")), ("message", message)]), fallback);
                            }
                        }
                    }
                }
                Some(Js::Str(text))
            }
            Schema::Num { coerce, steps } => {
                let n = if *coerce { to_number(value) } else { value.as_num().unwrap_or(f64::NAN) };
                if !*coerce && !matches!(value, Js::Num(_)) {
                    return invalid_type("number", value, ctx, None);
                }
                if n.is_nan() {
                    return invalid_type("number", &Js::Num(n), ctx, None);
                }
                for step in steps {
                    match step {
                        NumStep::Limit { minimum, bound, inclusive, message } => {
                            let past = if *minimum { n < *bound } else { n > *bound };
                            if past || (!*inclusive && n == *bound) {
                                let side = if *minimum { "minimum" } else { "maximum" };
                                let code = if *minimum { "too_small" } else { "too_big" };
                                let message = message.clone().map_or(Js::Undefined, Js::Str);
                                let fallback = format!(
                                    "Number must be {} than {}{}",
                                    if *minimum { "greater" } else { "less" },
                                    if *inclusive { "or equal to " } else { "" },
                                    number(*bound)
                                );
                                push(
                                    ctx,
                                    fields([
                                        ("code", key(code)),
                                        (side, Js::Num(*bound)),
                                        ("type", key("number")),
                                        ("inclusive", Js::Bool(*inclusive)),
                                        ("exact", Js::Bool(false)),
                                        ("message", message),
                                    ]),
                                    &fallback,
                                );
                            }
                        }
                        NumStep::Int(message) => {
                            if !(n.is_finite() && n.fract() == 0.0) {
                                let message = message.clone().map_or(Js::Undefined, Js::Str);
                                push(
                                    ctx,
                                    fields([("code", key("invalid_type")), ("expected", key("integer")), ("received", key("float")), ("message", message)]),
                                    "Expected integer, received float",
                                );
                            }
                        }
                    }
                }
                Some(Js::Num(n))
            }
            Schema::Kind(kind) => {
                if value.kind() == *kind {
                    Some(value.clone())
                } else {
                    invalid_type(kind, value, ctx, None)
                }
            }
            Schema::Any => Some(value.clone()),
            Schema::Literal(expected) => {
                if value == expected && !matches!(value, Js::Num(n) if n.is_nan()) {
                    return Some(value.clone());
                }
                push(
                    ctx,
                    fields([("received", value.clone()), ("code", key("invalid_literal")), ("expected", expected.clone())]),
                    &format!("Invalid literal value, expected {}", expected.to_json_pretty()),
                );
                None
            }
            Schema::Enum(options) => {
                let listed = quoted_list(options, " | ");
                let Js::Str(text) = value else {
                    let received = value.kind();
                    push(ctx, fields([("expected", Js::Str(listed.clone())), ("received", key(received)), ("code", key("invalid_type"))]), &type_message(&listed, received));
                    return None;
                };
                if options.contains(&text.as_str()) {
                    return Some(value.clone());
                }
                push(
                    ctx,
                    fields([
                        ("received", value.clone()),
                        ("code", key("invalid_enum_value")),
                        ("options", Js::Arr(options.iter().map(|option| key(option)).collect())),
                    ]),
                    &format!("Invalid enum value. Expected {listed}, received '{text}'"),
                );
                None
            }
            Schema::Array { item, wording, exact, min, max } => {
                let Js::Arr(items) = value else { return invalid_type("array", value, ctx, Some(wording)) };
                for size in [exact, min, max].into_iter().flatten() {
                    check_size(size, "array", items.len(), ctx);
                }
                let mut out = Vec::with_capacity(items.len());
                let mut stopped = false;
                for (index, element) in items.iter().enumerate() {
                    ctx.path.push(Js::Num(index as f64));
                    let read = item.read(element, ctx);
                    ctx.path.pop();
                    match read {
                        Some(read) => out.push(read),
                        None => stopped = true,
                    }
                }
                (!stopped).then_some(Js::Arr(out))
            }
            Schema::Object { shape, strict } => {
                let Js::Obj(map) = value else { return invalid_type("object", value, ctx, None) };
                let mut out = IndexMap::new();
                let mut stopped = false;
                for (name, schema) in shape {
                    let input = map.get(*name).unwrap_or(&Js::Undefined);
                    ctx.path.push(key(name));
                    let read = schema.read(input, ctx);
                    ctx.path.pop();
                    match read {
                        None => stopped = true,
                        Some(read) => {
                            if (!read.is_undefined() || map.contains_key(*name)) && *name != "__proto__" {
                                out.insert(name.to_string(), read);
                            }
                        }
                    }
                }
                if *strict {
                    let unknown: Vec<&str> = map.keys().map(String::as_str).filter(|name| !shape.iter().any(|(known, _)| known == name)).collect();
                    if !unknown.is_empty() {
                        push(
                            ctx,
                            fields([("code", key("unrecognized_keys")), ("keys", Js::Arr(unknown.iter().map(|name| key(name)).collect()))]),
                            &format!("Unrecognized key(s) in object: {}", quoted_list(&unknown, ", ")),
                        );
                    }
                }
                (!stopped).then_some(Js::Obj(out))
            }
            Schema::Record { key: key_schema, value: value_schema } => {
                let Js::Obj(map) = value else { return invalid_type("object", value, ctx, None) };
                let mut out = IndexMap::new();
                let mut stopped = false;
                for (name, entry) in map {
                    ctx.path.push(key(name));
                    let read_key = key_schema.read(&Js::Str(name.clone()), ctx);
                    ctx.path.pop();
                    ctx.path.push(key(name));
                    let read_value = value_schema.read(entry, ctx);
                    ctx.path.pop();
                    stopped |= read_key.is_none() || read_value.is_none();
                    if let (false, Some(read_key), Some(read_value)) = (stopped, read_key, read_value) {
                        if read_key.as_str() != Some("__proto__") {
                            out.insert(read_key.key_string(), read_value);
                        }
                    }
                }
                (!stopped).then_some(Js::Obj(out))
            }
            Schema::Union(options) => {
                let mut every = Vec::with_capacity(options.len());
                let mut first: Option<(Js, Vec<Js>)> = None;
                for option in options {
                    let mut own = Ctx { issues: Vec::new(), path: ctx.path.clone() };
                    let read = option.read(value, &mut own);
                    if own.issues.is_empty() {
                        return read;
                    }
                    if let (Some(read), None) = (&read, &first) {
                        first = Some((read.clone(), own.issues.clone()));
                    }
                    every.push(own.issues);
                }
                if let Some((read, issues)) = first {
                    ctx.issues.extend(issues);
                    return Some(read);
                }
                let errors = every.into_iter().map(|issues| Js::Obj(fields([("issues", Js::Arr(issues)), ("name", key("ZodError"))]))).collect();
                push(ctx, fields([("code", key("invalid_union")), ("unionErrors", Js::Arr(errors))]), "Invalid input");
                None
            }
            Schema::Discriminated { tag, options } => {
                let Js::Obj(map) = value else { return invalid_type("object", value, ctx, None) };
                let tags: Vec<Js> = options.iter().filter_map(|option| tag_of(option, tag)).collect();
                let wanted = map.get(*tag).unwrap_or(&Js::Undefined);
                if let Some(option) = options.iter().find(|option| tag_of(option, tag).as_ref() == Some(wanted)) {
                    return option.read(value, ctx);
                }
                let listed = tags.iter().map(|tag| match tag {
                    Js::Str(text) => format!("'{text}'"),
                    other => other.key_string(),
                });
                push(
                    ctx,
                    fields([("code", key("invalid_union_discriminator")), ("options", Js::Arr(tags.clone())), ("path", Js::Arr(vec![key(tag)]))]),
                    &format!("Invalid discriminator value. Expected {}", listed.collect::<Vec<_>>().join(" | ")),
                );
                None
            }
            Schema::Optional(inner) => {
                if value.is_undefined() {
                    Some(Js::Undefined)
                } else {
                    inner.read(value, ctx)
                }
            }
            Schema::Nullable(inner) => {
                if matches!(value, Js::Null) {
                    Some(Js::Null)
                } else {
                    inner.read(value, ctx)
                }
            }
            Schema::Default(inner, fallback) => {
                if value.is_undefined() {
                    inner.read(fallback, ctx)
                } else {
                    inner.read(value, ctx)
                }
            }
            Schema::Refine(inner, refine) => {
                let read = inner.read(value, ctx)?;
                let mut adder = Adder { ctx, fatal: false };
                refine(&read, &mut adder);
                (!adder.fatal).then_some(read)
            }
            Schema::Transform(inner, transform) => {
                let before = ctx.issues.len();
                let read = inner.read(value, ctx)?;
                if ctx.issues.len() > before {
                    return None;
                }
                let mut adder = Adder { ctx, fatal: false };
                let out = transform(read, &mut adder);
                (!adder.fatal).then_some(out)
            }
            Schema::Pipe(inner, next) => {
                let before = ctx.issues.len();
                let read = inner.read(value, ctx);
                if ctx.issues.len() > before {
                    return read;
                }
                next.read(&read?, ctx)
            }
        }
    }
}

fn tag_of(option: &Schema, tag: &str) -> Option<Js> {
    match option {
        Schema::Object { shape, .. } => shape.iter().find(|(name, _)| *name == tag).and_then(|(_, schema)| match schema {
            Schema::Literal(value) => Some(value.clone()),
            _ => None,
        }),
        _ => None,
    }
}

fn type_message(expected: &str, received: &str) -> String {
    if received == "undefined" {
        "Required".into()
    } else {
        format!("Expected {expected}, received {received}")
    }
}

fn invalid_type(expected: &str, value: &Js, ctx: &mut Ctx, wording: Option<&Wording>) -> Option<Js> {
    let received = value.kind();
    let worded = wording.and_then(|wording| if value.is_undefined() { wording.required } else { wording.invalid });
    let fallback = worded.map_or_else(|| type_message(expected, received), str::to_string);
    push(ctx, fields([("code", key("invalid_type")), ("expected", key(expected)), ("received", key(received))]), &fallback);
    None
}

fn check_size(size: &Size, kind: &str, length: usize, ctx: &mut Ctx) {
    let short = size.kind != SizeKind::Max && length < size.bound;
    if !short && (size.kind == SizeKind::Min || length <= size.bound) {
        return;
    }
    let exact = size.kind == SizeKind::Exact;
    let word = if exact {
        "exactly"
    } else if short {
        "at least"
    } else {
        "at most"
    };
    let message = size.message.clone().map_or(Js::Undefined, Js::Str);
    let (code, side) = if short { ("too_small", "minimum") } else { ("too_big", "maximum") };
    let fallback = if kind == "string" {
        format!("String must contain {word} {} character(s)", size.bound)
    } else {
        format!("Array must contain {word} {} element(s)", size.bound)
    };
    push(
        ctx,
        fields([
            ("code", key(code)),
            (side, Js::Num(size.bound as f64)),
            ("type", key(kind)),
            ("inclusive", Js::Bool(true)),
            ("exact", Js::Bool(exact)),
            ("message", message),
        ]),
        &fallback,
    );
}

fn quoted_list(items: &[&str], separator: &str) -> String {
    items.iter().map(|item| format!("'{item}'")).collect::<Vec<_>>().join(separator)
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

fn email(text: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i-u)^[\w'+.-]*[\w+-]@(?:[a-z\d][a-z\d-]*\.)+[a-z]{2,}$").unwrap());
    !text.starts_with('.') && !text.contains("..") && PATTERN.is_match(text)
}

pub fn to_number(value: &Js) -> f64 {
    match value {
        Js::Undefined => f64::NAN,
        Js::Null => 0.0,
        Js::Bool(flag) => f64::from(u8::from(*flag)),
        Js::Num(n) => *n,
        Js::Str(text) => string_to_number(text),
        Js::Arr(items) if items.iter().any(|item| matches!(item, Js::Obj(_))) => f64::NAN,
        Js::Arr(_) => string_to_number(&value.key_string()),
        Js::Obj(_) => f64::NAN,
    }
}

pub fn string_to_number(text: &str) -> f64 {
    let text = js_trim(text);
    if text.is_empty() {
        return 0.0;
    }
    let radix = match text.get(..2) {
        Some("0x" | "0X") => Some(16),
        Some("0o" | "0O") => Some(8),
        Some("0b" | "0B") => Some(2),
        _ => None,
    };
    if let Some(radix) = radix {
        let digits = &text[2..];
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return f64::NAN;
        }
        return digits.chars().fold(0.0, |total, c| total * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0)));
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned == "Infinity" {
        return if text.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    static DECIMAL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$").unwrap());
    if !DECIMAL.is_match(text) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_keep_the_reference_key_order() {
        let schema = strict(vec![("port", coerced().int().positive()), ("name", string().min(2)), ("kind", one_of(&["a", "b"]))]);
        let input = Js::Obj(
            [("port".to_string(), Js::Num(1.5)), ("name".to_string(), Js::Str("x".into())), ("extra".to_string(), Js::Null)].into_iter().collect(),
        );
        let message = schema.parse(&input).unwrap_err();
        assert_eq!(
            message,
            r#"[
  {
    "code": "invalid_type",
    "expected": "integer",
    "received": "float",
    "message": "Expected integer, received float",
    "path": [
      "port"
    ]
  },
  {
    "code": "too_small",
    "minimum": 2,
    "type": "string",
    "inclusive": true,
    "exact": false,
    "message": "String must contain at least 2 character(s)",
    "path": [
      "name"
    ]
  },
  {
    "expected": "'a' | 'b'",
    "received": "undefined",
    "code": "invalid_type",
    "path": [
      "kind"
    ],
    "message": "Required"
  },
  {
    "code": "unrecognized_keys",
    "keys": [
      "extra"
    ],
    "path": [],
    "message": "Unrecognized key(s) in object: 'extra'"
  }
]"#
        );
    }

    #[test]
    fn numbers_coerce_the_javascript_way() {
        assert_eq!(string_to_number(" 0x10 "), 16.0);
        assert_eq!(string_to_number(""), 0.0);
        assert!(string_to_number("12px").is_nan());
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(to_number(&Js::Arr(vec![Js::Str("7".into())])), 7.0);
    }
}
