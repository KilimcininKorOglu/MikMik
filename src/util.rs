use serde_json::{Map, Value};

#[path = "util/js_sort.rs"]
pub mod js_sort;

#[derive(Debug, thiserror::Error)]
#[error("response exceeds {0} bytes")]
pub struct BodyTooLarge(pub usize);

/// Check the decoded stream as well as the size hint: compressed and chunked
/// responses may have no known length, and the hint isn't an allocation budget.
pub async fn copy_bounded_body(mut response: reqwest::Response, limit: usize, out: &mut impl std::io::Write) -> anyhow::Result<usize> {
    if response.content_length().is_some_and(|size| size > limit as u64) {
        return Err(BodyTooLarge(limit).into());
    }
    let mut written = 0;
    while let Some(chunk) = response.chunk().await.map_err(reqwest::Error::without_url)? {
        if chunk.len() > limit - written {
            return Err(BodyTooLarge(limit).into());
        }
        out.write_all(&chunk)?;
        written += chunk.len();
    }
    Ok(written)
}

pub async fn bounded_body(response: reqwest::Response, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    copy_bounded_body(response, limit, &mut body).await?;
    Ok(body)
}

/// JavaScript `Number(text)` for a string: JS white space trimmed, empty is
/// 0, `Infinity` with an optional sign, `0x`/`0o`/`0b` integers, decimal
/// literals; anything else is `NaN`.
pub fn js_string_to_number(text: &str) -> f64 {
    let js_space = |ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}';
    let text = text.trim_matches(js_space);
    if text.is_empty() {
        return 0.0;
    }
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|prefix| text.strip_prefix(prefix)) {
            if digits.is_empty() || !digits.chars().all(|ch| ch.is_digit(radix)) {
                return f64::NAN;
            }
            return u128::from_str_radix(digits, radix).map_or_else(
                |_| digits.chars().fold(0.0, |value, ch| value * f64::from(radix) + f64::from(ch.to_digit(radix).unwrap_or(0))),
                |value| value as f64,
            );
        }
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust also reads `inf`, `nan` and `infinity`, which JS does not.
    if text.chars().any(|ch| ch.is_ascii_alphabetic() && !matches!(ch, 'e' | 'E')) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

pub trait ValueExt {
    fn field(&self, key: &str) -> Option<&Value>;

    fn str_at(&self, key: &str) -> Option<&str> {
        self.field(key)?.as_str()
    }

    fn non_empty_str(&self, key: &str) -> Option<&str> {
        self.str_at(key).filter(|text| !text.is_empty())
    }

    fn bool_at(&self, key: &str) -> Option<bool> {
        self.field(key)?.as_bool()
    }

    fn u64_at(&self, key: &str) -> Option<u64> {
        self.field(key)?.as_u64()
    }

    fn i64_at(&self, key: &str) -> Option<i64> {
        self.field(key)?.as_i64()
    }

    fn f64_at(&self, key: &str) -> Option<f64> {
        self.field(key)?.as_f64()
    }

    fn array_at(&self, key: &str) -> Option<&Vec<Value>> {
        self.field(key)?.as_array()
    }

    fn obj_at(&self, key: &str) -> Option<&Map<String, Value>> {
        self.field(key)?.as_object()
    }
}

impl ValueExt for Value {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl ValueExt for Map<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl ValueExt for std::collections::BTreeMap<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

impl ValueExt for std::collections::HashMap<String, Value> {
    fn field(&self, key: &str) -> Option<&Value> {
        self.get(key)
    }
}

#[macro_export]
macro_rules! lazy_fn {
    ($vis:vis $name:ident: $ty:ty = $init:expr) => {
        $vis fn $name() -> &'static $ty {
            static CELL: ::std::sync::LazyLock<$ty> = ::std::sync::LazyLock::new(|| $init);
            &CELL
        }
    };
}
pub use lazy_fn;

#[inline(never)]
pub fn compile_re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).unwrap_or_else(|error| panic!("static regex {pattern:?}: {error}"))
}

#[inline(never)]
pub fn compile_fancy_re(pattern: &str) -> fancy_regex::Regex {
    fancy_regex::Regex::new(pattern).unwrap_or_else(|error| panic!("static regex {pattern:?}: {error}"))
}

#[macro_export]
macro_rules! re {
    ($vis:vis static $name:ident = $pattern:expr) => {
        $vis static $name: ::std::sync::LazyLock<::regex::Regex> =
            ::std::sync::LazyLock::new(|| $crate::util::compile_re($pattern));
    };
    ($pattern:expr) => {{
        static RE: ::std::sync::LazyLock<::regex::Regex> = ::std::sync::LazyLock::new(|| $crate::util::compile_re($pattern));
        &*RE
    }};
}
pub use re;

#[macro_export]
macro_rules! fancy_re {
    ($vis:vis static $name:ident = $pattern:expr) => {
        $vis static $name: ::std::sync::LazyLock<::fancy_regex::Regex> =
            ::std::sync::LazyLock::new(|| $crate::util::compile_fancy_re($pattern));
    };
    ($pattern:expr) => {{
        static RE: ::std::sync::LazyLock<::fancy_regex::Regex> =
            ::std::sync::LazyLock::new(|| $crate::util::compile_fancy_re($pattern));
        &*RE
    }};
}
pub use fancy_re;

#[macro_export]
macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $($(#[$variant_meta:meta])* $variant:ident = $text:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis enum $name {
            $($(#[$variant_meta])* $variant),+
        }

        impl $name {
            #[allow(dead_code)]
            $vis const fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            #[allow(dead_code)]
            $vis fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}
pub use string_enum;

pub fn once_mut<T: ?Sized, R>(f: impl FnOnce(&mut T) -> R) -> impl FnMut(&mut T) -> R {
    let mut f = Some(f);
    move |value: &mut T| (f.take().expect("a once_mut callback runs once"))(value)
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64)
}

pub fn now_ms_i64() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn now_ms_f64() -> f64 {
    now_ms() as f64
}

pub fn now_ms_frac() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
}

pub fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

pub fn plural_s(count: usize, word: &str) -> String {
    if count == 1 { word.to_string() } else { format!("{word}s") }
}

pub fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", plural(count, one, many))
}

pub fn counted_s(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
pub mod test_kit {
    use std::path::PathBuf;

    pub fn scratch(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn bounded_body_checks_known_and_streamed_sizes_before_writing() {
        let known = reqwest::Response::from(http::Response::new("abcd"));
        let mut out = Vec::new();
        assert!(copy_bounded_body(known, 3, &mut out).await.unwrap_err().is::<BodyTooLarge>());
        assert!(out.is_empty());
        let streamed = || {
            let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>("ab"), Ok("cd")]);
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(chunks)))
        };
        assert_eq!(bounded_body(streamed(), 4).await.unwrap(), b"abcd");
        assert!(copy_bounded_body(streamed(), 3, &mut out).await.unwrap_err().is::<BodyTooLarge>());
        assert_eq!(out, b"ab");
        let empty = reqwest::Response::from(http::Response::new(""));
        assert!(bounded_body(empty, 0).await.unwrap().is_empty());
    }

    #[test]
    fn value_ext_reads_typed_fields_and_nothing_else() {
        let value = json!({"s": "x", "e": "", "b": true, "u": 7, "i": -7, "f": 1.5, "a": [1], "o": {"k": 1}});
        assert_eq!(value.str_at("s"), Some("x"));
        assert_eq!(value.non_empty_str("e"), None);
        assert_eq!(value.non_empty_str("s"), Some("x"));
        assert_eq!(value.bool_at("b"), Some(true));
        assert_eq!(value.u64_at("u"), Some(7));
        assert_eq!(value.u64_at("i"), None);
        assert_eq!(value.i64_at("i"), Some(-7));
        assert_eq!(value.f64_at("f"), Some(1.5));
        assert_eq!(value.array_at("a").map(Vec::len), Some(1));
        assert!(value.obj_at("o").is_some_and(|object| object.contains_key("k")));
        assert_eq!(value.str_at("b"), None);
        assert_eq!(value.str_at("missing"), None);
        assert_eq!(json!(["s"]).str_at("s"), None);
        assert_eq!(value.as_object().unwrap().str_at("s"), Some("x"));
    }

    string_enum! {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Pane {
            Tmux = "tmux",
            Iterm2 = "iterm2",
        }
    }

    #[test]
    fn string_enum_round_trips_and_refuses_other_text() {
        assert_eq!(Pane::Iterm2.as_str(), "iterm2");
        assert_eq!(Pane::parse("tmux"), Some(Pane::Tmux));
        assert_eq!(Pane::parse("Tmux"), None);
        assert_eq!(Pane::parse(""), None);
    }

    #[test]
    fn regex_macros_compile_once_and_match() {
        re!(static DIGITS = r"^\d+$");
        assert!(DIGITS.is_match("123") && !DIGITS.is_match("12a"));
        let seen: Vec<*const regex::Regex> = (0..2).map(|_| re!(r"^a+$") as *const _).collect();
        assert_eq!(seen[0], seen[1], "one invocation compiles once");
        assert!(fancy_re!(r"^a(?=b)").is_match("ab").unwrap());
        assert!(!fancy_re!(r"^a(?=b)").is_match("ac").unwrap());
    }

    #[test]
    fn plurals_pick_the_singular_only_for_one() {
        assert_eq!(plural(1, "task", "tasks"), "task");
        assert_eq!(plural(0, "task", "tasks"), "tasks");
        assert_eq!(plural_s(2, "file"), "files");
        assert_eq!(counted(1, "entry", "entries"), "1 entry");
        assert_eq!(counted_s(3, "file"), "3 files");
    }

    #[test]
    fn once_mut_runs_its_callback() {
        let mut seen = 0;
        let mut call = once_mut(|value: &mut i32| {
            seen += *value;
            *value += 1;
        });
        let mut value = 41;
        call(&mut value);
        assert_eq!(value, 42);
        drop(call);
        assert_eq!(seen, 41);
    }
}
