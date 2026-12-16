use super::marked::{self, string, trim, trim_end, trim_start, utf16, JsMatch, JsRegex, JsStr, LinkDef, Links, Overrides, Parser, Token};
use std::sync::LazyLock;

const PLAN_TEMPLATE: &str = include_str!("../../assets/artifact/artifact-plan.html");
const MARKDOWN_STYLESHEET: &str = include_str!("../../assets/artifact/markdown-stylesheet.html");
const STRUCTURE_SCAN_LIMIT: usize = 65536;

struct Rx {
    hash_heading: JsRegex,
    frontmatter_open: JsRegex,
    frontmatter_close: JsRegex,
    blank_line: JsRegex,
    bom: JsRegex,
    line_breaks: JsRegex,
    template_comment: JsRegex,
    frontmatter_line: JsRegex,
    comment: JsRegex,
    tag_open: JsRegex,
    link_markup: JsRegex,
    backticks: JsRegex,
    markers: JsRegex,
    underscores: JsRegex,
    whitespace: JsRegex,
    section: JsRegex,
    placeholder: JsRegex,
    lone_heading: JsRegex,
    trailing_newlines: JsRegex,
    section_tag: JsRegex,
    img_alt: JsRegex,
    any_tag: JsRegex,
    entity: JsRegex,
    workshop_placeholder: JsRegex,
    char_ref: JsRegex,
    leftover_ref: JsRegex,
    href_unsafe: JsRegex,
    label_unsafe: JsRegex,
    href_needs_angle: JsRegex,
    newline: JsRegex,
    parens: JsRegex,
}

static RX: LazyLock<Rx> = LazyLock::new(|| Rx {
    hash_heading: JsRegex::new(r"^ {0,3}#{1,6}(?:[ \t]+(.*))?$", "m"),
    frontmatter_open: JsRegex::new(r"^---[ \t]*\n", ""),
    frontmatter_close: JsRegex::new(r"^---[ \t]*$", "m"),
    blank_line: JsRegex::new(r"^[ \t]*$", "m"),
    bom: JsRegex::new(r"^\uFEFF", ""),
    line_breaks: JsRegex::new(r"\r\n|\r", "g"),
    template_comment: JsRegex::new(r"^\uFEFF?<!--[\s\S]*?-->\s*", ""),
    frontmatter_line: JsRegex::new(r#"^(?:[ \t]*$|[ \t]+\S|- |[\w"'.-][^:#]*:(?:[ \t]|$))"#, ""),
    comment: JsRegex::new(r"<!--[\s\S]*?-->", "g"),
    tag_open: JsRegex::new(r"<\w", ""),
    link_markup: JsRegex::new(r"!?\[([^\]]{0,400})\]\([^\s)]{0,1500}\)", "g"),
    backticks: JsRegex::new(r"`+", "g"),
    markers: JsRegex::new(r"[*`]|~~", "g"),
    underscores: JsRegex::new(r"(?<![\p{L}\p{N}])(?<!_)_+(?!_)|(?<!_)_+(?!_)(?![\p{L}\p{N}])", "gu"),
    whitespace: JsRegex::new(r"\s+", "g"),
    section: JsRegex::new(r"<section\b[\s\S]*<\/section>", ""),
    placeholder: JsRegex::new(r"\{\{(TITLE|TAB_TITLE|EYEBROW|SUMMARY)\}\}", "g"),
    lone_heading: JsRegex::new(r"^\s*<h[1-6][^>]*>([\s\S]*?)<\/h[1-6]>\s*$", ""),
    trailing_newlines: JsRegex::new(r"\n*$", ""),
    section_tag: JsRegex::new(r"<\/?section\b", "i"),
    img_alt: JsRegex::new(r#"<img\b[^>]*\balt="([^"]*)"[^>]*>"#, "gi"),
    any_tag: JsRegex::new(r"<[^>]*>", "g"),
    entity: JsRegex::new(r"&(#x[0-9a-f]+|#\d+|amp|lt|gt|quot|apos);", "gi"),
    workshop_placeholder: JsRegex::new(r"^<!--ws-decision-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}-\d+-->\s*$", ""),
    char_ref: JsRegex::new(r"&(?:#[xX]([0-9a-fA-F]+);?|#(\d+);?|([a-zA-Z][a-zA-Z0-9]*);)", "g"),
    leftover_ref: JsRegex::new(r"&(?:#|[a-zA-Z][a-zA-Z0-9]*;)", ""),
    href_unsafe: JsRegex::new(r"[<>\n]", ""),
    label_unsafe: JsRegex::new(r"[\]\n]", ""),
    href_needs_angle: JsRegex::new(r"[\s()]", ""),
    newline: JsRegex::new(r"\n", ""),
    parens: JsRegex::new(r"[()]", ""),
});

fn starts_with(s: &[u16], prefix: &str) -> bool {
    s.starts_with(&utf16(prefix))
}

fn contains(s: &[u16], needle: &str) -> bool {
    let needle = utf16(needle);
    s.windows(needle.len()).any(|w| w == needle.as_slice())
}

fn index_of(s: &[u16], needle: &str, from: usize) -> Option<usize> {
    let needle = utf16(needle);
    (from..=s.len().saturating_sub(needle.len())).find(|&i| s[i..].starts_with(&needle))
}

pub(crate) fn escape_html(s: &[u16]) -> JsStr {
    let mut out = JsStr::with_capacity(s.len());
    for &unit in s {
        match unit {
            0x26 => out.extend(utf16("&amp;")),
            0x3C => out.extend(utf16("&lt;")),
            0x3E => out.extend(utf16("&gt;")),
            0x22 => out.extend(utf16("&quot;")),
            0x27 => out.extend(utf16("&apos;")),
            _ => out.push(unit),
        }
    }
    out
}

fn mermaid_block(text: &[u16], lang: Option<&[u16]>) -> Option<JsStr> {
    let info = trim(lang.unwrap_or(&[]));
    let word = &info[..info.iter().position(|&c| marked::is_space(c)).unwrap_or(info.len())];
    if string(&marked::to_lower(word)) != "mermaid" {
        return None;
    }
    Some([utf16("<pre class=\"mermaid\">"), escape_html(text), utf16("</pre>\n")].concat())
}

struct Plain;

impl Overrides for Plain {
    fn code(&self, text: &[u16], lang: Option<&[u16]>) -> Option<JsStr> {
        mermaid_block(text, lang)
    }
}

struct InertHtml;

impl Overrides for InertHtml {
    fn walk_tokens(&self, token: &mut Token) {
        if let Token::Text { escaped, .. } = token {
            *escaped = false;
        }
    }

    fn code(&self, text: &[u16], lang: Option<&[u16]>) -> Option<JsStr> {
        mermaid_block(text, lang)
    }

    fn html(&self, text: &[u16]) -> Option<JsStr> {
        if RX.workshop_placeholder.test(text) {
            return Some(text.to_vec());
        }
        if lone_comment(text) {
            return Some(Vec::new());
        }
        Some(escape_html(text))
    }

    fn link(&self, parser: &Parser<'_>, href: &[u16], tokens: &[Token]) -> Option<JsStr> {
        if safe_url(href) {
            return None;
        }
        Some([parser.parse_inline(tokens), utf16(" ("), escape_html(href), utf16(")")].concat())
    }

    fn image(&self, href: &[u16], title: Option<&[u16]>, text: &[u16]) -> Option<JsStr> {
        if !safe_url(href) {
            return Some(escape_html(if text.is_empty() { href } else { text }));
        }
        let mut out = [utf16("<img src=\""), escape_html(href), utf16("\" alt=\""), escape_html(text), utf16("\"")].concat();
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            out.extend([utf16(" title=\""), escape_html(title), utf16("\"")].concat());
        }
        out.extend(utf16(">"));
        Some(out)
    }
}

fn lone_comment(text: &[u16]) -> bool {
    let n = trim_end(text);
    if !starts_with(n, "<!--") || !n.ends_with(&utf16("-->")) || n.len() < 7 {
        return false;
    }
    let inner = &n[4..n.len() - 3];
    !starts_with(inner, ">")
        && !starts_with(inner, "->")
        && !contains(inner, "-->")
        && !contains(inner, "--!>")
        && !contains(inner, "<!--")
        && !inner.ends_with(&utf16("<!-"))
}

fn safe_url(href: &[u16]) -> bool {
    let mut overflow = false;
    let decoded = RX.char_ref.replace(href, |m| {
        let code = |digits: &[u16], radix: u32| {
            let value = digits.iter().try_fold(0u64, |acc, &d| {
                let digit = char::from_u32(d as u32)?.to_digit(radix)? as u64;
                Some(acc.saturating_mul(radix as u64).saturating_add(digit))
            });
            value.filter(|&v| v <= 0x10FFFF)
        };
        let point = if let Some(hex) = m.get(href, 1) {
            code(hex, 16)
        } else if let Some(dec) = m.get(href, 2) {
            code(dec, 10)
        } else {
            let name = string(m.get(href, 3).unwrap());
            let named = match name.as_str() {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                "colon" => ":",
                "semi" => ";",
                "sol" => "/",
                "Tab" => "\t",
                "NewLine" => "\n",
                _ => return href[m.start()..m.end()].to_vec(),
            };
            return utf16(named);
        };
        match point {
            None => {
                overflow = true;
                Vec::new()
            }
            Some(p) if p >= 0x10000 => {
                let v = p as u32 - 0x10000;
                vec![(0xD800 + (v >> 10)) as u16, (0xDC00 + (v & 0x3FF)) as u16]
            }
            Some(p) => vec![p as u16],
        }
    });
    if overflow || RX.leftover_ref.test(&decoded) {
        return false;
    }
    let base = reqwest::Url::parse("https://artifact.invalid/").expect("static base URL");
    base.join(&string(&decoded)).is_ok_and(|url| matches!(url.scheme(), "https" | "http" | "mailto"))
}

fn render_markdown(src: &[u16], neutralize_raw_html: bool) -> Result<JsStr, String> {
    if neutralize_raw_html { marked::parse(src, &InertHtml) } else { marked::parse(src, &Plain) }
}

fn normalize(src: &[u16]) -> JsStr {
    RX.line_breaks.replace_with(&RX.bom.replace_with(src, ""), "\n")
}

fn strip_closing_hashes(s: &[u16]) -> &[u16] {
    let mut n = s.len();
    while n > 0 && marked::is_space(s[n - 1]) {
        n -= 1;
    }
    let end = n;
    while n > 0 && s[n - 1] == b'#' as u16 {
        n -= 1;
    }
    if n == end || (n > 0 && s[n - 1] != b' ' as u16) {
        return &s[..end];
    }
    while n > 0 && marked::is_space(s[n - 1]) {
        n -= 1;
    }
    &s[..n]
}

fn past_frontmatter(e: &[u16]) -> &[u16] {
    let Some(open) = RX.frontmatter_open.exec(e) else { return e };
    let s = &e[open.end()..];
    let Some(close) = RX.frontmatter_close.exec(s) else { return e };
    if RX.blank_line.exec(s).is_some_and(|blank| blank.start() < close.start()) {
        return e;
    }
    s.get(close.end() + 1..).unwrap_or(&[])
}

fn first_heading_text(e: &[u16]) -> Option<JsStr> {
    let n = past_frontmatter(e);
    if n.len() <= STRUCTURE_SCAN_LIMIT {
        let lexed = marked::lex(n).ok()?;
        return lexed.tokens.iter().find(|t| t.kind() == "heading").and_then(|t| t.text().cloned());
    }
    let m = RX.hash_heading.exec(n)?;
    let text = m.get(n, 1)?;
    let stripped = strip_closing_hashes(text);
    Some(stripped[..stripped.len().min(STRUCTURE_SCAN_LIMIT)].to_vec())
}

fn only_comments(raw: &[u16]) -> bool {
    let mut n = trim(raw);
    while starts_with(n, "<!--") {
        let Some(end) = index_of(n, "-->", 4) else { return false };
        n = trim_start(&n[end + 3..]);
    }
    n.is_empty()
}

struct Leading {
    token: Token,
    offset: usize,
    links: Links,
}

fn first_block(e: &[u16], from: usize) -> Option<Leading> {
    let lexed = marked::lex(e).ok()?;
    let mut r = 0;
    for token in lexed.tokens {
        let raw = token.raw();
        if !e.get(r..).is_some_and(|rest| rest.starts_with(raw)) {
            return None;
        }
        let w = r + raw.len();
        if w <= from || (r < from && trim(&e[from..w]).is_empty()) {
            r = w;
            continue;
        }
        if r < from {
            return None;
        }
        if token.kind() == "space" || (token.kind() == "html" && only_comments(raw)) {
            r = w;
            continue;
        }
        return Some(Leading { token, offset: r, links: lexed.links });
    }
    None
}

fn leading_heading(e: &[u16]) -> (Option<Leading>, Option<JsStr>) {
    let n = e.len() - past_frontmatter(e).len();
    let s = &e[..n];
    let body = if s.last() == Some(&(b'\n' as u16)) { &s[..s.len() - 1] } else { s };
    let lines: Vec<&[u16]> = body.split(|&c| c == b'\n' as u16).collect();
    let inner: &[&[u16]] = if lines.len() >= 2 { &lines[1..lines.len() - 1] } else { &[] };
    let yaml = inner.iter().all(|line| RX.frontmatter_line.test(line) && !RX.hash_heading.test(line));
    let heading = first_block(e, if yaml { n } else { 0 }).filter(|lead| lead.token.kind() == "heading");
    let packed = if yaml {
        None
    } else if let Some(m) = RX.hash_heading.exec(s) {
        Some(strip_closing_hashes(m.get(s, 1).unwrap_or(&[])).to_vec())
    } else {
        inner.iter().find(|line| !RX.frontmatter_line.test(line) || RX.hash_heading.test(line)).map(|line| trim(line).to_vec())
    };
    (heading, packed)
}

fn link_definitions(links: &Links) -> JsStr {
    let mut out = JsStr::new();
    for (label, LinkDef { href, title }) in links.entries() {
        if href.is_empty() || RX.href_unsafe.test(href) || RX.label_unsafe.test(label) {
            continue;
        }
        let target = if RX.href_needs_angle.test(href) { [utf16("<"), href.clone(), utf16(">")].concat() } else { href.clone() };
        let h = title.clone().unwrap_or_default();
        let quoted = if h.is_empty() || RX.newline.test(&h) {
            JsStr::new()
        } else if !h.contains(&(b'"' as u16)) {
            [utf16(" \""), h, utf16("\"")].concat()
        } else if !h.contains(&(b'\'' as u16)) {
            [utf16(" '"), h, utf16("'")].concat()
        } else if !RX.parens.test(&h) {
            [utf16(" ("), h, utf16(")")].concat()
        } else {
            JsStr::new()
        };
        out.extend([utf16("["), label.clone(), utf16("]: "), target, quoted, utf16("\n")].concat());
    }
    out
}

fn heading_html(token: &Token, links: &Links, render: &dyn Fn(&[u16]) -> Result<JsStr, String>) -> Result<JsStr, String> {
    let source = [RX.trailing_newlines.replace_with(token.raw(), "\n\n"), link_definitions(links)].concat();
    let rendered = render(&source)?;
    let inner = RX.lone_heading.exec(&rendered).and_then(|m| m.get(&rendered, 1).map(|h| trim(h).to_vec()));
    match inner {
        Some(h) if !RX.section_tag.test(&h) => Ok(RX.whitespace.replace_with(&h, " ")),
        _ => {
            let text = token.text().cloned().unwrap_or_default();
            Ok(escape_html(trim(&RX.whitespace.replace_with(&text, " "))))
        }
    }
}

fn html_text(html: &[u16]) -> JsStr {
    let alts = RX.img_alt.replace_with(html, " $1 ");
    let bare = RX.any_tag.replace_with(&alts, "");
    let decoded = RX.entity.replace(&bare, |m: &JsMatch| {
        let whole = bare[m.start()..m.end()].to_vec();
        let r = string(&marked::to_lower(m.get(&bare, 1).unwrap()));
        let named = match r.as_str() {
            "amp" => Some("&"),
            "lt" => Some("<"),
            "gt" => Some(">"),
            "quot" => Some("\""),
            "apos" => Some("'"),
            _ => None,
        };
        if let Some(named) = named {
            return utf16(named);
        }
        let (digits, radix) = match r.strip_prefix("#x") {
            Some(hex) => (hex.to_string(), 16),
            None => (r[1..].to_string(), 10),
        };
        let value = digits.chars().try_fold(0u64, |acc, d| Some(acc.saturating_mul(radix).saturating_add(d.to_digit(radix as u32)? as u64)));
        match value.and_then(|v| u32::try_from(v).ok()).filter(|&v| v > 0).and_then(char::from_u32) {
            Some(c) => utf16(&c.to_string()),
            None => whole,
        }
    });
    trim(&RX.whitespace.replace_with(&decoded, " ")).to_vec()
}

fn strip_markup(e: &[u16]) -> JsStr {
    let mut e = e.to_vec();
    for _ in 0..3 {
        let s = RX.link_markup.replace(&e, |m: &JsMatch| {
            let whole = &e[m.start()..m.end()];
            let label = m.get(&e, 1).unwrap_or(&[]);
            if (m.start() > 0 && e[m.start() - 1] == b'\\' as u16) || label.last() == Some(&(b'\\' as u16)) {
                whole.to_vec()
            } else {
                label.to_vec()
            }
        });
        if s == e {
            break;
        }
        e = s;
    }
    RX.underscores.replace_with(&RX.markers.replace_with(&e, ""), "")
}

fn plain_title(e: &[u16]) -> JsStr {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    while let Some(m) = RX.backticks.exec_from(e, from) {
        runs.push((m.start(), m.end() - m.start()));
        from = m.end();
    }
    let mut out = JsStr::new();
    let (mut r, mut h) = (0, 0);
    while h < runs.len() {
        let (start, len) = runs[h];
        match (h + 1..runs.len()).find(|&y| runs[y].1 == len) {
            Some(y) => {
                let (close, _) = runs[y];
                out.extend(strip_markup(&e[r..start]));
                out.extend_from_slice(&e[start + len..close]);
                r = close + len;
                h = y + 1;
            }
            None => h += 1,
        }
    }
    out.extend(strip_markup(&e[r..]));
    out
}

fn title_from_text(e: &[u16], fallback: &[u16]) -> JsStr {
    let t = trim(&RX.whitespace.replace_with(&plain_title(e), " ")).to_vec();
    if t.is_empty() { fallback.to_vec() } else { t }
}

fn title(e: &[u16], heading: Option<&Leading>, packed: Option<JsStr>, fallback: &[u16], render: &dyn Fn(&[u16]) -> Result<JsStr, String>) -> Result<(JsStr, JsStr), String> {
    if let Some(lead) = heading {
        let r = heading_html(&lead.token, &lead.links, render)?;
        let h = html_text(&r);
        if h.is_empty() && !RX.tag_open.test(&RX.comment.replace_with(&r, "")) {
            return Ok((escape_html(fallback), fallback.to_vec()));
        }
        let title = if h.is_empty() { fallback.to_vec() } else { h };
        return Ok((r, title));
    }
    let candidate = [first_heading_text(e), packed].into_iter().flatten().find(|r| !trim(r).is_empty());
    Ok(match candidate {
        None => (escape_html(fallback), fallback.to_vec()),
        Some(s) => (JsStr::new(), title_from_text(&s, fallback)),
    })
}

fn short_title(e: &[u16], fallback: &[u16]) -> JsStr {
    let head: JsStr = char::decode_utf16(e.iter().copied())
        .take(120)
        .flat_map(|unit| match unit {
            Ok(c) => {
                let mut buf = [0u16; 2];
                c.encode_utf16(&mut buf).to_vec()
            }
            Err(lone) => vec![lone.unpaired_surrogate()],
        })
        .collect();
    let t = trim(&head).to_vec();
    if t.is_empty() { fallback.to_vec() } else { t }
}

struct Slots<'a> {
    title_html: &'a [u16],
    tab_title: &'a [u16],
    eyebrow: &'a [u16],
    summary: &'a [u16],
    body: &'a [u16],
}

fn fill_template(template: &[u16], slots: &Slots<'_>) -> Option<JsStr> {
    let s = RX.template_comment.replace_with(template, "");
    if !RX.section.test(&s) {
        return None;
    }
    let filled = RX.placeholder.replace(&s, |m: &JsMatch| match string(m.get(&s, 1).unwrap()).as_str() {
        "TITLE" => slots.title_html.to_vec(),
        "TAB_TITLE" => escape_html(slots.tab_title),
        "EYEBROW" => escape_html(slots.eyebrow),
        _ => escape_html(slots.summary),
    });
    Some(RX.section.replace(&filled, |_| [utf16("<section>"), slots.body.to_vec(), utf16("</section>")].concat()))
}

pub(super) struct Rendered {
    pub(super) html: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) title: String,
    pub(super) templated: bool,
}

pub(super) fn plan_page(source: &str, name: &str) -> Result<Rendered, String> {
    let s = normalize(&utf16(source));
    let fallback = utf16(name);
    let skip_scan = s.len() > STRUCTURE_SCAN_LIMIT;
    let (heading, packed) = if skip_scan { (None, None) } else { leading_heading(&s) };
    let render = |src: &[u16]| render_markdown(src, false);
    let (title_html, title) = title(&s, heading.as_ref(), packed, &fallback, &render)?;
    let tab = short_title(&title, &fallback);
    let rest = match &heading {
        Some(lead) => [&s[..lead.offset], &s[lead.offset + lead.token.raw().len()..]].concat(),
        None => s.clone(),
    };
    let body = render(&rest)?;
    let eyebrow = utf16(&format!("Markdown \u{b7} {name}"));
    let slots = Slots { title_html: &title_html, tab_title: &fallback, eyebrow: &eyebrow, summary: &[], body: &body };
    let html = match fill_template(&utf16(PLAN_TEMPLATE), &slots) {
        Some(page) => Rendered { html: string(&page), title: string(&tab), templated: true },
        None => Rendered { html: string(&[utf16(MARKDOWN_STYLESHEET), render(&s)?].concat()), title: string(&tab), templated: false },
    };
    Ok(html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn expected(value: &Value) -> Result<JsStr, String> {
        match value {
            Value::String(s) => Ok(utf16(s)),
            Value::Object(o) if o.contains_key("utf16") => {
                Ok(o["utf16"].as_array().unwrap().iter().map(|u| u.as_u64().unwrap() as u16).collect())
            }
            Value::Object(o) => Err(o["error"].as_str().unwrap().to_string()),
            _ => panic!("unexpected corpus value {value}"),
        }
    }

    #[test]
    fn corpus_matches_reference() {
        let corpus: Vec<Value> = serde_json::from_str(include_str!("marked/corpus.json")).unwrap();
        let file = utf16("notes.md");
        let mut failures = Vec::new();
        let mut check = |name: &str, field: &str, got: Result<JsStr, String>, want: Result<JsStr, String>| {
            if got != want {
                let show = |r: &Result<JsStr, String>| match r {
                    Ok(s) => format!("{:?}", string(s)),
                    Err(e) => format!("Err({e:?})"),
                };
                failures.push(format!("{name} {field}\n  got:  {}\n  want: {}", show(&got), show(&want)));
            }
        };
        for sample in &corpus {
            let name = sample["name"].as_str().unwrap();
            let md = expected(&sample["md"]).unwrap();
            check(name, "plain", render_markdown(&md, false), expected(&sample["plain"]));
            check(name, "inert", render_markdown(&md, true), expected(&sample["inert"]));

            let s = normalize(&md);
            let (heading, packed) = if s.len() > STRUCTURE_SCAN_LIMIT { (None, None) } else { leading_heading(&s) };
            let render = |src: &[u16]| render_markdown(src, false);
            let titled = title(&s, heading.as_ref(), packed, &file, &render).map(|(html, _)| html);
            check(name, "title_html", titled, expected(&sample["title_html"]));
            let rest = match &heading {
                Some(lead) => [&s[..lead.offset], &s[lead.offset + lead.token.raw().len()..]].concat(),
                None => s.clone(),
            };
            check(name, "body", render(&rest), expected(&sample["body"]));

            let page = plan_page(&string(&md), "notes.md").unwrap();
            check(name, "title", Ok(utf16(&page.title)), expected(&sample["title"]));
            if let Some(want) = sample.get("page") {
                check(name, "page", Ok(utf16(&page.html)), expected(want));
            }
        }
        assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
    }
}
