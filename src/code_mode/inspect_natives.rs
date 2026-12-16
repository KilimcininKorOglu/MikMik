use boa_engine::{
    builtins::{object::OrdinaryObject, promise::PromiseState},
    js_string,
    native_function::NativeFunction,
    object::{builtins::JsArray, ObjectInitializer},
    property::{Attribute, PropertyKey},
    string::CodePoint,
    Context, JsResult, JsString, JsValue,
};
use std::{borrow::Cow, fmt::Write};

// The REPL copies data before inspecting it. For plain data the copy and
// util.inspect's descriptor walk can instead be one read-only walk. Never call
// a getter, proxy or coercion here: on a miss the JS path must run exactly once.
#[derive(Default)]
struct DataPrinter {
    // Scratch space reused by siblings; offsets delimit entries before we know
    // whether the parent fits on one line.
    levels: Vec<(String, Vec<usize>)>,
    current_depth: usize,
    visited: std::collections::HashSet<boa_engine::object::JsObject>,
}

fn ascii(text: &JsString) -> Option<Cow<'_, str>> {
    use boa_engine::string::JsStrVariant;
    // Built-ins such as padStart can return UTF-16 even for ASCII text.
    match text.as_str().variant() {
        JsStrVariant::Latin1(bytes) if bytes.is_ascii() => Some(Cow::Borrowed(std::str::from_utf8(bytes).ok()?)),
        JsStrVariant::Utf16(units) if units.iter().all(|&unit| unit < 128) =>
            Some(Cow::Owned(units.iter().map(|&unit| unit as u8 as char).collect())),
        _ => None,
    }
}

impl DataPrinter {
    fn print(&mut self, value: &JsValue, cx: &mut Context, depth: usize, out: &mut String) -> Option<()> {
        if let Some(text) = value.as_string() {
            let text = ascii(&text)?;
            if text.len() > 30_000 || text.bytes().any(|b| b < 32 || matches!(b, 127 | b'\'' | b'\\')) {
                return None;
            }
            out.push('\'');
            out.push_str(&text);
            out.push('\'');
        } else if let Some(number) = value.as_number() {
            if number == 0.0 && number.is_sign_negative() {
                out.push_str("-0");
            } else if number == number as i32 as f64 {
                write!(out, "{}", number as i32).ok()?;
            } else {
                out.push_str(&ascii(&value.to_string(cx).ok()?)?);
            }
        } else if let Some(flag) = value.as_boolean() {
            out.push_str(if flag { "true" } else { "false" });
        } else if value.is_null() {
            out.push_str("null");
        } else if value.is_undefined() {
            out.push_str("undefined");
        } else {
            let object = value.as_object()?;
            if depth > 10 || !self.visited.insert(object.clone()) {
                return None;
            }
            let array = object.is_array();
            let constructors = cx.intrinsics().constructors();
            let prototype = if array {
                constructors.array().prototype()
            } else if object.is::<OrdinaryObject>() {
                constructors.object().prototype()
            } else {
                return None;
            };
            if object.prototype()? != prototype {
                return None;
            }
            let keys = object.own_property_keys(cx).ok()?;
            let count = if array {
                // Longer arrays can be grouped into columns by inspect.js.
                let length = object.borrow().properties().get(&js_string!("length").into())?;
                let n = length.value()?.as_number()? as usize;
                if n > 6 || keys.len() != n + 1 { return None; }
                n
            } else {
                keys.len()
            };
            let (open, close) = if array { ('[', ']') } else { ('{', '}') };
            out.push(open);
            if count != 0 {
                self.current_depth = depth + 1;
                if self.levels.len() <= depth { self.levels.push(Default::default()); }
                let (mut text, mut ends) = std::mem::take(&mut self.levels[depth]);
                let mut string_record = depth == 0 && !array;
                for (i, key) in keys.iter().take(count).enumerate() {
                    let descriptor = object.borrow().properties().get(key)?;
                    let item = descriptor.value()?;
                    if array {
                        if key != &PropertyKey::from(i) { return None; }
                    } else {
                        if descriptor.enumerable() != Some(true) { return None; }
                        let PropertyKey::String(name) = key else { return None };
                        let name = ascii(name)?;
                        let name = name.as_ref();
                        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit())
                            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                            || matches!(name, "__proto__" | "constructor" | "then")
                        {
                            return None;
                        }
                        string_record &= item.is_string() && !matches!(name, "stdout" | "stderr" | "error" | "result");
                        text.push_str(name);
                        text.push_str(": ");
                    }
                    self.print(item, cx, depth + 1, &mut text)?;
                    ends.push(text.len());
                }
                // __render uses a separate key:\nvalue presentation for these.
                if string_record { return None; }
                // inspect.js: reduceToSingleString + isBelowBreakLength, with
                // compact=3, breakLength=80, two spaces per level. ASCII only.
                let compact = self.current_depth - (depth + 1) < 3
                    && text.len() + 2 * count + depth * 2 + 11 <= 80
                    && !text.contains('\n');
                let mut start = 0;
                for &end in &ends {
                    if start != 0 { out.push(','); }
                    if compact {
                        out.push(' ');
                    } else {
                        out.push('\n');
                        out.extend(std::iter::repeat_n(' ', 2 * depth + 2));
                    }
                    out.push_str(&text[start..end]);
                    start = end;
                }
                if compact {
                    out.push(' ');
                } else {
                    out.push('\n');
                    out.extend(std::iter::repeat_n(' ', 2 * depth));
                }
                text.clear();
                ends.clear();
                self.levels[depth] = (text, ends);
            }
            out.push(close);
        }
        Some(())
    }
}

fn inspect_data(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let mut out = String::new();
    if let Some(value) = args.first().filter(|v| v.is_object()) {
        if DataPrinter::default().print(value, cx, 0, &mut out).is_some() {
            return Ok(JsString::from(out).into());
        }
    }
    Ok(JsValue::undefined())
}

fn promise(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(promise) = args.first().and_then(JsValue::as_promise) else {
        return Ok(JsValue::undefined());
    };
    let (state, result) = match promise.state() {
        PromiseState::Pending => (0, JsValue::undefined()),
        PromiseState::Fulfilled(value) => (1, value),
        PromiseState::Rejected(reason) => (2, reason),
    };
    Ok(JsArray::from_iter([JsValue::from(state), result], context).into())
}

fn string_width(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let Some(text) = args.first().and_then(JsValue::as_string) else {
        return Ok(JsValue::from(0));
    };
    let width: usize = text
        .code_points()
        .map(|point| match point {
            CodePoint::Unicode(ch) => bun_width::char_width(ch),
            CodePoint::UnpairedSurrogate(_) => 1,
        })
        .sum();
    Ok(JsValue::from(width as f64))
}

fn is_ordinary(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(args.first().and_then(JsValue::as_object).is_some_and(|object| object.is::<OrdinaryObject>())))
}

fn is_promise(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(args.first().and_then(JsValue::as_promise).is_some()))
}

fn is_error(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    Ok(JsValue::from(args.first().and_then(JsValue::as_object).is_some_and(|object| object.is::<boa_engine::builtins::error::Error>())))
}

pub fn install(context: &mut Context) -> JsResult<()> {
    let natives = ObjectInitializer::new(context)
        .function(NativeFunction::from_fn_ptr(inspect_data), js_string!("inspectData"), 1)
        .function(NativeFunction::from_fn_ptr(is_ordinary), js_string!("isOrdinary"), 1)
        .function(NativeFunction::from_fn_ptr(promise), js_string!("promise"), 1)
        .function(NativeFunction::from_fn_ptr(string_width), js_string!("stringWidth"), 1)
        .function(NativeFunction::from_fn_ptr(is_promise), js_string!("isPromise"), 1)
        .function(NativeFunction::from_fn_ptr(is_error), js_string!("isError"), 1)
        .build();
    context.register_global_property(js_string!("__inspectNatives"), natives, Attribute::all())
}
