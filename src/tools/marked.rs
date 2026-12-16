mod jsre;
mod rules;

use jsre::{Match, Regex};
use std::sync::LazyLock;

pub(crate) use jsre::{Match as JsMatch, Regex as JsRegex};

pub(crate) type JsStr = Vec<u16>;

pub(crate) fn utf16(s: &str) -> JsStr {
    s.encode_utf16().collect()
}

pub(crate) fn string(s: &[u16]) -> String {
    String::from_utf16_lossy(s)
}

fn push(out: &mut JsStr, s: &str) {
    out.extend(s.encode_utf16());
}

fn cat(parts: &[&[u16]]) -> JsStr {
    parts.concat()
}

fn substring(s: &[u16], start: usize) -> &[u16] {
    &s[start.min(s.len())..]
}

pub(crate) fn is_space(c: u16) -> bool {
    jsre::is_js_space(c as u32)
}

pub(crate) fn trim(s: &[u16]) -> &[u16] {
    trim_end(trim_start(s))
}

pub(crate) fn trim_start(s: &[u16]) -> &[u16] {
    let start = s.iter().position(|&c| !jsre::is_js_space(c as u32)).unwrap_or(s.len());
    &s[start..]
}

pub(crate) fn trim_end(s: &[u16]) -> &[u16] {
    let end = s.iter().rposition(|&c| !jsre::is_js_space(c as u32)).map_or(0, |i| i + 1);
    &s[..end]
}

fn slice(s: &[u16], start: isize, end: isize) -> &[u16] {
    let len = s.len() as isize;
    let clamp = |i: isize| if i < 0 { (len + i).max(0) } else { i.min(len) } as usize;
    let (a, b) = (clamp(start), clamp(end));
    if a < b { &s[a..b] } else { &[] }
}

fn code_points(s: &[u16]) -> usize {
    char::decode_utf16(s.iter().copied()).count()
}

pub(crate) fn to_lower(s: &[u16]) -> JsStr {
    let mut out = JsStr::with_capacity(s.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut JsStr| {
        out.extend(run.to_lowercase().encode_utf16());
        run.clear();
    };
    for unit in char::decode_utf16(s.iter().copied()) {
        match unit {
            Ok(c) => run.push(c),
            Err(lone) => {
                flush(&mut run, &mut out);
                out.push(lone.unpaired_surrogate());
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

fn split(s: &[u16], sep: u16) -> Vec<&[u16]> {
    s.split(|&c| c == sep).collect()
}

fn first_line(s: &[u16]) -> &[u16] {
    &s[..s.iter().position(|&c| c == b'\n' as u16).unwrap_or(s.len())]
}

fn join(parts: &[&[u16]], sep: &[u16]) -> JsStr {
    parts.join(sep)
}

fn is_blank(s: &[u16]) -> bool {
    trim(s).is_empty()
}

const NL: u16 = b'\n' as u16;

fn rtrim(s: &[u16], ch: u16) -> &[u16] {
    let end = s.iter().rposition(|&c| c != ch).map_or(0, |i| i + 1);
    &s[..end]
}

fn any_position(m: &Match, s: &[u16], i: usize) -> bool {
    m.get(s, i).is_some_and(|g| !g.is_empty())
}

struct Rules {
    code_remove_indent: Regex,
    output_link_replace: Regex,
    indent_code_compensation: Regex,
    beginning_space: Regex,
    ending_hash: Regex,
    starting_space_char: Regex,
    ending_space_char: Regex,
    non_space_char: Regex,
    new_line_char_global: Regex,
    tab_char_global: Regex,
    multiple_space_global: Regex,
    blank_line: Regex,
    double_blank_line: Regex,
    blockquote_start: Regex,
    blockquote_setext_replace: Regex,
    blockquote_setext_replace2: Regex,
    list_replace_tabs: Regex,
    list_is_task: Regex,
    list_replace_task: Regex,
    any_line: Regex,
    href_brackets: Regex,
    table_delimiter: Regex,
    table_align_chars: Regex,
    table_row_blank_line: Regex,
    table_align_right: Regex,
    table_align_center: Regex,
    table_align_left: Regex,
    start_a_tag: Regex,
    end_a_tag: Regex,
    start_pre_script_tag: Regex,
    end_pre_script_tag: Regex,
    start_angle_bracket: Regex,
    end_angle_bracket: Regex,
    unicode_alpha_numeric: Regex,
    escape_test: Regex,
    escape_replace: Regex,
    escape_test_no_encode: Regex,
    escape_replace_no_encode: Regex,
    percent_decode: Regex,
    find_pipe: Regex,
    split_pipe: Regex,
    slash_pipe: Regex,
    carriage_return: Regex,
    not_space_start: Regex,
    ending_newline: Regex,
    next_bullet: [Regex; 4],
    hr_at: [Regex; 4],
    fences_begin: [Regex; 4],
    heading_begin: [Regex; 4],
    html_begin: [Regex; 4],
    list_item: [Regex; 5],
    block_blockquote: Regex,
    block_code: Regex,
    block_def: Regex,
    block_fences: Regex,
    block_heading: Regex,
    block_hr: Regex,
    block_html: Regex,
    block_lheading: Regex,
    block_list: Regex,
    block_newline: Regex,
    block_paragraph: Regex,
    block_table: Regex,
    block_text: Regex,
    backpedal: Regex,
    any_punctuation: Regex,
    autolink: Regex,
    block_skip: Regex,
    br: Regex,
    code: Regex,
    del: Regex,
    em_strong_l_delim: Regex,
    em_strong_r_delim_ast: Regex,
    em_strong_r_delim_und: Regex,
    escape: Regex,
    link: Regex,
    nolink: Regex,
    punctuation: Regex,
    reflink: Regex,
    reflink_search: Regex,
    tag: Regex,
    text: Regex,
    url: Regex,
}

fn rx((source, flags): (&str, &str)) -> Regex {
    Regex::new(source, flags)
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    use rules::*;
    let four = |table: [(&str, &str); 4]| table.map(rx);
    Rules {
        code_remove_indent: rx(OTHER_CODE_REMOVE_INDENT),
        output_link_replace: rx(OTHER_OUTPUT_LINK_REPLACE),
        indent_code_compensation: rx(OTHER_INDENT_CODE_COMPENSATION),
        beginning_space: rx(OTHER_BEGINNING_SPACE),
        ending_hash: rx(OTHER_ENDING_HASH),
        starting_space_char: rx(OTHER_STARTING_SPACE_CHAR),
        ending_space_char: rx(OTHER_ENDING_SPACE_CHAR),
        non_space_char: rx(OTHER_NON_SPACE_CHAR),
        new_line_char_global: rx(OTHER_NEW_LINE_CHAR_GLOBAL),
        tab_char_global: rx(OTHER_TAB_CHAR_GLOBAL),
        multiple_space_global: rx(OTHER_MULTIPLE_SPACE_GLOBAL),
        blank_line: rx(OTHER_BLANK_LINE),
        double_blank_line: rx(OTHER_DOUBLE_BLANK_LINE),
        blockquote_start: rx(OTHER_BLOCKQUOTE_START),
        blockquote_setext_replace: rx(OTHER_BLOCKQUOTE_SETEXT_REPLACE),
        blockquote_setext_replace2: rx(OTHER_BLOCKQUOTE_SETEXT_REPLACE2),
        list_replace_tabs: rx(OTHER_LIST_REPLACE_TABS),
        list_is_task: rx(OTHER_LIST_IS_TASK),
        list_replace_task: rx(OTHER_LIST_REPLACE_TASK),
        any_line: rx(OTHER_ANY_LINE),
        href_brackets: rx(OTHER_HREF_BRACKETS),
        table_delimiter: rx(OTHER_TABLE_DELIMITER),
        table_align_chars: rx(OTHER_TABLE_ALIGN_CHARS),
        table_row_blank_line: rx(OTHER_TABLE_ROW_BLANK_LINE),
        table_align_right: rx(OTHER_TABLE_ALIGN_RIGHT),
        table_align_center: rx(OTHER_TABLE_ALIGN_CENTER),
        table_align_left: rx(OTHER_TABLE_ALIGN_LEFT),
        start_a_tag: rx(OTHER_START_A_TAG),
        end_a_tag: rx(OTHER_END_A_TAG),
        start_pre_script_tag: rx(OTHER_START_PRE_SCRIPT_TAG),
        end_pre_script_tag: rx(OTHER_END_PRE_SCRIPT_TAG),
        start_angle_bracket: rx(OTHER_START_ANGLE_BRACKET),
        end_angle_bracket: rx(OTHER_END_ANGLE_BRACKET),
        unicode_alpha_numeric: rx(OTHER_UNICODE_ALPHA_NUMERIC),
        escape_test: rx(OTHER_ESCAPE_TEST),
        escape_replace: rx(OTHER_ESCAPE_REPLACE),
        escape_test_no_encode: rx(OTHER_ESCAPE_TEST_NO_ENCODE),
        escape_replace_no_encode: rx(OTHER_ESCAPE_REPLACE_NO_ENCODE),
        percent_decode: rx(OTHER_PERCENT_DECODE),
        find_pipe: rx(OTHER_FIND_PIPE),
        split_pipe: rx(OTHER_SPLIT_PIPE),
        slash_pipe: rx(OTHER_SLASH_PIPE),
        carriage_return: rx(OTHER_CARRIAGE_RETURN),
        not_space_start: rx(OTHER_NOT_SPACE_START),
        ending_newline: rx(OTHER_ENDING_NEWLINE),
        next_bullet: four(OTHER_NEXT_BULLET_REGEX),
        hr_at: four(OTHER_HR_REGEX),
        fences_begin: four(OTHER_FENCES_BEGIN_REGEX),
        heading_begin: four(OTHER_HEADING_BEGIN_REGEX),
        html_begin: four(OTHER_HTML_BEGIN_REGEX),
        list_item: [r"\d{1,9}\.", r"\d{1,9}\)", r"\*", r"\-", r"\+"]
            .map(|bull| Regex::new(&OTHER_LIST_ITEM_REGEX.0.replace("BULL", bull), OTHER_LIST_ITEM_REGEX.1)),
        block_blockquote: rx(BLOCK_BLOCKQUOTE),
        block_code: rx(BLOCK_CODE),
        block_def: rx(BLOCK_DEF),
        block_fences: rx(BLOCK_FENCES),
        block_heading: rx(BLOCK_HEADING),
        block_hr: rx(BLOCK_HR),
        block_html: rx(BLOCK_HTML),
        block_lheading: rx(BLOCK_LHEADING),
        block_list: rx(BLOCK_LIST),
        block_newline: rx(BLOCK_NEWLINE),
        block_paragraph: rx(BLOCK_PARAGRAPH),
        block_table: rx(BLOCK_TABLE),
        block_text: rx(BLOCK_TEXT),
        backpedal: rx(INLINE_BACKPEDAL),
        any_punctuation: rx(INLINE_ANY_PUNCTUATION),
        autolink: rx(INLINE_AUTOLINK),
        block_skip: rx(INLINE_BLOCK_SKIP),
        br: rx(INLINE_BR),
        code: rx(INLINE_CODE),
        del: rx(INLINE_DEL),
        em_strong_l_delim: rx(INLINE_EM_STRONG_L_DELIM),
        em_strong_r_delim_ast: rx(INLINE_EM_STRONG_R_DELIM_AST),
        em_strong_r_delim_und: rx(INLINE_EM_STRONG_R_DELIM_UND),
        escape: rx(INLINE_ESCAPE),
        link: rx(INLINE_LINK),
        nolink: rx(INLINE_NOLINK),
        punctuation: rx(INLINE_PUNCTUATION),
        reflink: rx(INLINE_REFLINK),
        reflink_search: rx(INLINE_REFLINK_SEARCH),
        tag: rx(INLINE_TAG),
        text: rx(INLINE_TEXT),
        url: rx(INLINE_URL),
    }
});

fn unescape_punctuation(s: &[u16]) -> JsStr {
    RULES.any_punctuation.replace_with(s, "$1")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Align {
    Left,
    Center,
    Right,
}

impl Align {
    fn name(self) -> &'static str {
        match self {
            Align::Left => "left",
            Align::Center => "center",
            Align::Right => "right",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cell {
    pub(crate) tokens: Vec<Token>,
    pub(crate) header: bool,
    pub(crate) align: Option<Align>,
    slot: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ListItem {
    pub(crate) task: bool,
    pub(crate) checked: bool,
    pub(crate) loose: bool,
    pub(crate) text: JsStr,
    pub(crate) tokens: Vec<Token>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token {
    Space { raw: JsStr },
    Code { raw: JsStr, lang: Option<JsStr>, text: JsStr },
    Heading { raw: JsStr, depth: usize, text: JsStr, tokens: Vec<Token>, slot: Option<usize> },
    Hr { raw: JsStr },
    Blockquote { raw: JsStr, text: JsStr, tokens: Vec<Token> },
    List { raw: JsStr, ordered: bool, start: Option<u64>, loose: bool, items: Vec<ListItem> },
    Html { raw: JsStr, text: JsStr },
    Table { raw: JsStr, header: Vec<Cell>, rows: Vec<Vec<Cell>> },
    Paragraph { raw: JsStr, text: JsStr, tokens: Vec<Token>, slot: Option<usize> },
    Text { raw: JsStr, text: JsStr, tokens: Option<Vec<Token>>, escaped: bool, slot: Option<usize> },
    Escape { raw: JsStr, text: JsStr },
    Link { raw: JsStr, href: JsStr, title: Option<JsStr>, text: JsStr, tokens: Vec<Token> },
    Image { raw: JsStr, href: JsStr, title: Option<JsStr>, text: JsStr },
    Strong { raw: JsStr, text: JsStr, tokens: Vec<Token> },
    Em { raw: JsStr, text: JsStr, tokens: Vec<Token> },
    Codespan { raw: JsStr, text: JsStr },
    Br { raw: JsStr },
    Del { raw: JsStr, text: JsStr, tokens: Vec<Token> },
}

impl Token {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Token::Space { .. } => "space",
            Token::Code { .. } => "code",
            Token::Heading { .. } => "heading",
            Token::Hr { .. } => "hr",
            Token::Blockquote { .. } => "blockquote",
            Token::List { .. } => "list",
            Token::Html { .. } => "html",
            Token::Table { .. } => "table",
            Token::Paragraph { .. } => "paragraph",
            Token::Text { .. } => "text",
            Token::Escape { .. } => "escape",
            Token::Link { .. } => "link",
            Token::Image { .. } => "image",
            Token::Strong { .. } => "strong",
            Token::Em { .. } => "em",
            Token::Codespan { .. } => "codespan",
            Token::Br { .. } => "br",
            Token::Del { .. } => "del",
        }
    }

    pub(crate) fn raw(&self) -> &JsStr {
        match self {
            Token::Space { raw }
            | Token::Code { raw, .. }
            | Token::Heading { raw, .. }
            | Token::Hr { raw }
            | Token::Blockquote { raw, .. }
            | Token::List { raw, .. }
            | Token::Html { raw, .. }
            | Token::Table { raw, .. }
            | Token::Paragraph { raw, .. }
            | Token::Text { raw, .. }
            | Token::Escape { raw, .. }
            | Token::Link { raw, .. }
            | Token::Image { raw, .. }
            | Token::Strong { raw, .. }
            | Token::Em { raw, .. }
            | Token::Codespan { raw, .. }
            | Token::Br { raw }
            | Token::Del { raw, .. } => raw,
        }
    }

    fn raw_mut(&mut self) -> &mut JsStr {
        match self {
            Token::Space { raw }
            | Token::Code { raw, .. }
            | Token::Heading { raw, .. }
            | Token::Hr { raw }
            | Token::Blockquote { raw, .. }
            | Token::List { raw, .. }
            | Token::Html { raw, .. }
            | Token::Table { raw, .. }
            | Token::Paragraph { raw, .. }
            | Token::Text { raw, .. }
            | Token::Escape { raw, .. }
            | Token::Link { raw, .. }
            | Token::Image { raw, .. }
            | Token::Strong { raw, .. }
            | Token::Em { raw, .. }
            | Token::Codespan { raw, .. }
            | Token::Br { raw }
            | Token::Del { raw, .. } => raw,
        }
    }

    pub(crate) fn text(&self) -> Option<&JsStr> {
        match self {
            Token::Code { text, .. }
            | Token::Heading { text, .. }
            | Token::Blockquote { text, .. }
            | Token::Html { text, .. }
            | Token::Paragraph { text, .. }
            | Token::Text { text, .. }
            | Token::Escape { text, .. }
            | Token::Link { text, .. }
            | Token::Image { text, .. }
            | Token::Strong { text, .. }
            | Token::Em { text, .. }
            | Token::Codespan { text, .. }
            | Token::Del { text, .. } => Some(text),
            _ => None,
        }
    }

    fn text_mut(&mut self) -> Option<&mut JsStr> {
        match self {
            Token::Paragraph { text, .. } | Token::Text { text, .. } => Some(text),
            _ => None,
        }
    }

    fn fill(&mut self, arena: &mut [Vec<Token>]) {
        let mut take = |slot: &mut Option<usize>, into: &mut Vec<Token>| {
            if let Some(i) = slot.take() {
                *into = std::mem::take(&mut arena[i]);
            }
        };
        match self {
            Token::Heading { tokens, slot, .. } | Token::Paragraph { tokens, slot, .. } => take(slot, tokens),
            Token::Text { tokens: Some(tokens), slot, .. } => take(slot, tokens),
            Token::Blockquote { tokens, .. } => tokens.iter_mut().for_each(|t| t.fill(arena)),
            Token::List { items, .. } => {
                for item in items {
                    item.tokens.iter_mut().for_each(|t| t.fill(arena));
                }
            }
            Token::Table { header, rows, .. } => {
                for cell in header.iter_mut().chain(rows.iter_mut().flatten()) {
                    if let Some(i) = cell.slot.take() {
                        cell.tokens = std::mem::take(&mut arena[i]);
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LinkDef {
    pub(crate) href: JsStr,
    pub(crate) title: Option<JsStr>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Links(Vec<(JsStr, LinkDef)>);

impl Links {
    fn get(&self, tag: &[u16]) -> Option<&LinkDef> {
        self.0.iter().find(|(key, _)| key == tag).map(|(_, def)| def)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn entries(&self) -> Vec<(&JsStr, &LinkDef)> {
        let index = |key: &JsStr| -> Option<u64> {
            let text = string(key);
            let value: u64 = text.parse().ok()?;
            (value < u32::MAX as u64 && value.to_string() == text).then_some(value)
        };
        let mut numeric: Vec<(u64, &JsStr, &LinkDef)> = self.0.iter().filter_map(|(k, d)| index(k).map(|i| (i, k, d))).collect();
        numeric.sort_by_key(|(i, ..)| *i);
        numeric
            .into_iter()
            .map(|(_, k, d)| (k, d))
            .chain(self.0.iter().filter(|(k, _)| index(k).is_none()).map(|(k, d)| (k, d)))
            .collect()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Lexed {
    pub(crate) tokens: Vec<Token>,
    pub(crate) links: Links,
}

struct State {
    in_link: bool,
    in_raw_block: bool,
    top: bool,
}

struct Lexer {
    links: Links,
    queue: Vec<(JsStr, usize)>,
    arena: Vec<Vec<Token>>,
    state: State,
}

fn infinite_loop(rest: &[u16]) -> String {
    format!("Infinite loop on byte: {}", rest[0])
}

impl Lexer {
    fn new() -> Lexer {
        Lexer { links: Links::default(), queue: Vec::new(), arena: Vec::new(), state: State { in_link: false, in_raw_block: false, top: true } }
    }

    fn inline(&mut self, src: JsStr) -> usize {
        self.arena.push(Vec::new());
        let slot = self.arena.len() - 1;
        self.queue.push((src, slot));
        slot
    }

    fn lex(mut self, src: &[u16]) -> Result<Lexed, String> {
        let src = RULES.carriage_return.replace_with(src, "\n");
        let mut tokens = Vec::new();
        self.block_tokens(&src, &mut tokens, false)?;
        let mut i = 0;
        while i < self.queue.len() {
            let (src, slot) = self.queue[i].clone();
            let mut inline = Vec::new();
            self.inline_tokens(&src, &mut inline)?;
            self.arena[slot] = inline;
            i += 1;
        }
        let mut arena = std::mem::take(&mut self.arena);
        tokens.iter_mut().for_each(|t| t.fill(&mut arena));
        Ok(Lexed { tokens, links: self.links })
    }

    fn block_tokens(&mut self, src: &[u16], tokens: &mut Vec<Token>, mut clipped: bool) -> Result<(), String> {
        let mut e: &[u16] = src;
        while !e.is_empty() {
            if let Some(raw) = self.space(e) {
                e = &e[raw.len()..];
                match tokens.last_mut() {
                    Some(last) if raw.len() == 1 => last.raw_mut().push(NL),
                    _ => tokens.push(Token::Space { raw }),
                }
                continue;
            }
            if let Some(token) = self.code(e) {
                e = substring(e, token.raw().len());
                match tokens.last_mut() {
                    Some(last @ (Token::Paragraph { .. } | Token::Text { .. })) => {
                        let (raw, text) = match &token {
                            Token::Code { raw, text, .. } => (raw.clone(), text.clone()),
                            _ => unreachable!(),
                        };
                        let r = last.raw_mut();
                        r.push(NL);
                        r.extend(raw);
                        let t = last.text_mut().unwrap();
                        t.push(NL);
                        t.extend(text);
                        let merged = t.clone();
                        if let Some(entry) = self.queue.last_mut() {
                            entry.0 = merged;
                        }
                    }
                    _ => tokens.push(token),
                }
                continue;
            }
            if let Some(token) = self.fences(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.heading(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.hr(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.blockquote(e)? {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.list(e)? {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.html(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some((raw, tag, def)) = self.def(e) {
                e = &e[raw.len()..];
                match tokens.last_mut() {
                    Some(last @ (Token::Paragraph { .. } | Token::Text { .. })) => {
                        let r = last.raw_mut();
                        r.push(NL);
                        r.extend_from_slice(&raw);
                        let t = last.text_mut().unwrap();
                        t.push(NL);
                        t.extend_from_slice(&raw);
                        let merged = t.clone();
                        if let Some(entry) = self.queue.last_mut() {
                            entry.0 = merged;
                        }
                    }
                    _ => {
                        if self.links.get(&tag).is_none() {
                            self.links.0.push((tag, def));
                        }
                    }
                }
                continue;
            }
            if let Some(token) = self.table(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.lheading(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if self.state.top {
                if let Some(token) = self.paragraph(e) {
                    let len = token.raw().len();
                    match tokens.last_mut() {
                        Some(last @ Token::Paragraph { .. }) if clipped => {
                            let (raw, text) = match &token {
                                Token::Paragraph { raw, text, .. } => (raw.clone(), text.clone()),
                                _ => unreachable!(),
                            };
                            let r = last.raw_mut();
                            r.push(NL);
                            r.extend(raw);
                            let t = last.text_mut().unwrap();
                            t.push(NL);
                            t.extend(text);
                            let merged = t.clone();
                            self.queue.pop();
                            if let Some(entry) = self.queue.last_mut() {
                                entry.0 = merged;
                            }
                        }
                        _ => tokens.push(token),
                    }
                    clipped = false;
                    e = &e[len..];
                    continue;
                }
            }
            if let Some(token) = self.text(e) {
                e = substring(e, token.raw().len());
                match tokens.last_mut() {
                    Some(last @ Token::Text { .. }) => {
                        let (raw, text) = match &token {
                            Token::Text { raw, text, .. } => (raw.clone(), text.clone()),
                            _ => unreachable!(),
                        };
                        let r = last.raw_mut();
                        r.push(NL);
                        r.extend(raw);
                        let t = last.text_mut().unwrap();
                        t.push(NL);
                        t.extend(text);
                        let merged = t.clone();
                        self.queue.pop();
                        if let Some(entry) = self.queue.last_mut() {
                            entry.0 = merged;
                        }
                    }
                    _ => tokens.push(token),
                }
                continue;
            }
            if !e.is_empty() {
                return Err(infinite_loop(e));
            }
        }
        self.state.top = true;
        Ok(())
    }

    fn space(&self, e: &[u16]) -> Option<JsStr> {
        let m = RULES.block_newline.exec(e)?;
        (m.end() > 0).then(|| e[..m.end()].to_vec())
    }

    fn code(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_code.exec(e)?;
        let raw = &e[..m.end()];
        let stripped = RULES.code_remove_indent.replace_with(raw, "");
        Some(Token::Code { raw: raw.to_vec(), lang: None, text: rtrim(&stripped, NL).to_vec() })
    }

    fn fences(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_fences.exec(e)?;
        let raw = &e[..m.end()];
        let text = indent_code_compensation(raw, m.get(e, 3).unwrap_or(&[]));
        let info = m.get(e, 2).unwrap_or(&[]);
        let lang = if info.is_empty() { info.to_vec() } else { unescape_punctuation(trim(info)) };
        Some(Token::Code { raw: raw.to_vec(), lang: Some(lang), text })
    }

    fn heading(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_heading.exec(e)?;
        let mut text = trim(m.get(e, 2).unwrap_or(&[])).to_vec();
        if RULES.ending_hash.test(&text) {
            let stripped = rtrim(&text, b'#' as u16);
            if stripped.is_empty() || RULES.ending_space_char.test(stripped) {
                text = trim(stripped).to_vec();
            }
        }
        let depth = m.get(e, 1).unwrap().len();
        let slot = self.inline(text.clone());
        Some(Token::Heading { raw: e[..m.end()].to_vec(), depth, text, tokens: Vec::new(), slot: Some(slot) })
    }

    fn hr(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_hr.exec(e)?;
        Some(Token::Hr { raw: rtrim(&e[..m.end()], NL).to_vec() })
    }

    fn blockquote(&mut self, e: &[u16]) -> Result<Option<Token>, String> {
        let Some(m) = RULES.block_blockquote.exec(e) else { return Ok(None) };
        let whole = rtrim(&e[..m.end()], NL).to_vec();
        let mut lines: Vec<JsStr> = split(&whole, NL).into_iter().map(<[u16]>::to_vec).collect();
        let (mut raw, mut text): (JsStr, JsStr) = (Vec::new(), Vec::new());
        let mut tokens: Vec<Token> = Vec::new();
        while !lines.is_empty() {
            let mut in_quote = false;
            let mut current: Vec<&[u16]> = Vec::new();
            let mut x = 0;
            while x < lines.len() {
                if RULES.blockquote_start.test(&lines[x]) {
                    current.push(&lines[x]);
                    in_quote = true;
                } else if !in_quote {
                    current.push(&lines[x]);
                } else {
                    break;
                }
                x += 1;
            }
            let current_raw = join(&current, &[NL]);
            lines.drain(..x);
            let setext = RULES.blockquote_setext_replace.replace_with(&current_raw, "\n    $1");
            let current_text = RULES.blockquote_setext_replace2.replace_with(&setext, "");
            raw = if raw.is_empty() { current_raw.clone() } else { cat(&[&raw, &[NL], &current_raw]) };
            text = if text.is_empty() { current_text.clone() } else { cat(&[&text, &[NL], &current_text]) };
            let top = self.state.top;
            self.state.top = true;
            self.block_tokens(&current_text, &mut tokens, true)?;
            self.state.top = top;
            if lines.is_empty() {
                break;
            }
            match tokens.last() {
                Some(Token::Code { .. }) => break,
                Some(last @ Token::Blockquote { .. }) => {
                    let (last_raw, last_text) = (last.raw().clone(), last.text().unwrap().clone());
                    let rest: Vec<&[u16]> = lines.iter().map(Vec::as_slice).collect();
                    let q = cat(&[&last_raw, &[NL], &join(&rest, &[NL])]);
                    let Some(quote) = self.blockquote(&q)? else { break };
                    raw = cat(&[&raw[..raw.len().saturating_sub(last_raw.len())], quote.raw()]);
                    text = cat(&[&text[..text.len().saturating_sub(last_text.len())], quote.text().unwrap()]);
                    *tokens.last_mut().unwrap() = quote;
                    break;
                }
                Some(last @ Token::List { .. }) => {
                    let last_raw = last.raw().clone();
                    let rest: Vec<&[u16]> = lines.iter().map(Vec::as_slice).collect();
                    let q = cat(&[&last_raw, &[NL], &join(&rest, &[NL])]);
                    let Some(list) = self.list(&q)? else { break };
                    raw = cat(&[&raw[..raw.len().saturating_sub(last_raw.len())], list.raw()]);
                    text = cat(&[&text[..text.len().saturating_sub(last_raw.len())], list.raw()]);
                    let consumed = list.raw().len();
                    *tokens.last_mut().unwrap() = list;
                    lines = split(&q[consumed.min(q.len())..], NL).into_iter().map(<[u16]>::to_vec).collect();
                    continue;
                }
                _ => {}
            }
        }
        Ok(Some(Token::Blockquote { raw, text, tokens }))
    }

    fn list(&mut self, src: &[u16]) -> Result<Option<Token>, String> {
        let Some(first) = RULES.block_list.exec(src) else { return Ok(None) };
        let bull = trim(first.get(src, 1).unwrap()).to_vec();
        let ordered = bull.len() > 1;
        let start = if ordered { string(&bull[..bull.len() - 1]).parse::<u64>().ok() } else { None };
        let item_rx = &RULES.list_item[match *bull.last().unwrap() {
            c if ordered && c == b'.' as u16 => 0,
            _ if ordered => 1,
            c if c == b'*' as u16 => 2,
            c if c == b'-' as u16 => 3,
            _ => 4,
        }];
        let mut raw_all: JsStr = Vec::new();
        let mut loose = false;
        let mut items: Vec<ListItem> = Vec::new();
        let mut ends_blank = false;
        let mut e: &[u16] = src;
        while !e.is_empty() {
            let mut blank_start_done = false;
            let mut item_text: JsStr = Vec::new();
            let Some(n) = item_rx.exec(e) else { break };
            if RULES.block_hr.test(e) {
                break;
            }
            let mut item_raw = e[..n.end()].to_vec();
            let bullet = n.get(e, 1).unwrap().to_vec();
            let content = n.get(e, 2).unwrap_or(&[]).to_vec();
            e = &e[item_raw.len()..];
            let mut line = RULES.list_replace_tabs.replace(first_line(&content), |m| vec![b' ' as u16; 3 * (m.end() - m.start())]);
            let mut next_line = first_line(e).to_vec();
            let mut blank = is_blank(&line);
            let indent: usize;
            if blank {
                indent = bullet.len() + 1;
            } else {
                let found = RULES.non_space_char.search(&content).map_or(-1, |i| i as isize);
                let q = if found > 4 { 1 } else { found };
                item_text = slice(&line, q, isize::MAX).to_vec();
                indent = (q + bullet.len() as isize).max(0) as usize;
            }
            if blank && RULES.blank_line.test(&next_line) {
                item_raw.extend_from_slice(&next_line);
                item_raw.push(NL);
                e = &e[(next_line.len() + 1).min(e.len())..];
                blank_start_done = true;
            }
            if !blank_start_done {
                let level = indent.clamp(1, 4) - 1;
                let (next_bullet, hr, fences, heading, html) =
                    (&RULES.next_bullet[level], &RULES.hr_at[level], &RULES.fences_begin[level], &RULES.heading_begin[level], &RULES.html_begin[level]);
                while !e.is_empty() {
                    let raw_line = first_line(e).to_vec();
                    next_line = raw_line.clone();
                    let expanded = RULES.tab_char_global.replace_with(&next_line, "    ");
                    if fences.test(&next_line) || heading.test(&next_line) || html.test(&next_line) || next_bullet.test(&next_line) || hr.test(&next_line) {
                        break;
                    }
                    let lead = RULES.non_space_char.search(&expanded).map_or(-1, |i| i as isize);
                    if lead >= indent as isize || is_blank(&next_line) {
                        item_text.push(NL);
                        item_text.extend_from_slice(slice(&expanded, indent as isize, isize::MAX));
                    } else {
                        if blank {
                            break;
                        }
                        let line_lead = RULES.non_space_char.search(&RULES.tab_char_global.replace_with(&line, "    ")).map_or(-1, |i| i as isize);
                        if line_lead >= 4 || fences.test(&line) || heading.test(&line) || hr.test(&line) {
                            break;
                        }
                        item_text.push(NL);
                        item_text.extend_from_slice(&next_line);
                    }
                    if !blank && is_blank(&next_line) {
                        blank = true;
                    }
                    item_raw.extend_from_slice(&raw_line);
                    item_raw.push(NL);
                    e = &e[(raw_line.len() + 1).min(e.len())..];
                    line = slice(&expanded, indent as isize, isize::MAX).to_vec();
                }
            }
            if !loose {
                if ends_blank {
                    loose = true;
                } else if RULES.double_blank_line.test(&item_raw) {
                    ends_blank = true;
                }
            }
            let mut task = false;
            let mut checked = false;
            if let Some(m) = RULES.list_is_task.exec(&item_text) {
                task = true;
                checked = &item_text[m.start()..m.end()] != utf16("[ ] ").as_slice();
                item_text = RULES.list_replace_task.replace_with(&item_text, "");
            }
            raw_all.extend_from_slice(&item_raw);
            items.push(ListItem { task, checked, loose: false, text: item_text, tokens: Vec::new() });
        }
        let Some(last) = items.last_mut() else { return Ok(None) };
        last.text = trim_end(&last.text).to_vec();
        let raw_all = trim_end(&raw_all).to_vec();
        for item in items.iter_mut() {
            self.state.top = false;
            let mut tokens = Vec::new();
            self.block_tokens(&item.text, &mut tokens, false)?;
            item.tokens = tokens;
            if !loose {
                loose = item.tokens.iter().any(|t| matches!(t, Token::Space { raw } if RULES.any_line.test(raw)));
            }
        }
        if loose {
            items.iter_mut().for_each(|item| item.loose = true);
        }
        Ok(Some(Token::List { raw: raw_all, ordered, start, loose, items }))
    }

    fn html(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_html.exec(e)?;
        let raw = e[..m.end()].to_vec();
        Some(Token::Html { text: raw.clone(), raw })
    }

    fn def(&self, e: &[u16]) -> Option<(JsStr, JsStr, LinkDef)> {
        let m = RULES.block_def.exec(e)?;
        let tag = RULES.multiple_space_global.replace_with(&to_lower(m.get(e, 1).unwrap()), " ");
        let href = match m.get(e, 2) {
            Some(h) if !h.is_empty() => unescape_punctuation(&RULES.href_brackets.replace_with(h, "$1")),
            _ => Vec::new(),
        };
        let title = m.get(e, 3).map(|t| if t.is_empty() { Vec::new() } else { unescape_punctuation(&t[1..t.len() - 1]) });
        Some((e[..m.end()].to_vec(), tag, LinkDef { href, title }))
    }

    fn table(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_table.exec(e)?;
        let delimiter = m.get(e, 2).unwrap();
        if !RULES.table_delimiter.test(delimiter) {
            return None;
        }
        let headers = split_cells(m.get(e, 1).unwrap(), None);
        let aligns_src = RULES.table_align_chars.replace_with(delimiter, "");
        let aligns = split(&aligns_src, b'|' as u16);
        let rows: Vec<JsStr> = match m.get(e, 3) {
            Some(body) if !is_blank(body) => {
                split(&RULES.table_row_blank_line.replace_with(body, ""), NL).into_iter().map(<[u16]>::to_vec).collect()
            }
            _ => Vec::new(),
        };
        if headers.len() != aligns.len() {
            return None;
        }
        let align: Vec<Option<Align>> = aligns
            .iter()
            .map(|a| {
                if RULES.table_align_right.test(a) {
                    Some(Align::Right)
                } else if RULES.table_align_center.test(a) {
                    Some(Align::Center)
                } else if RULES.table_align_left.test(a) {
                    Some(Align::Left)
                } else {
                    None
                }
            })
            .collect();
        let mut header = Vec::new();
        for (i, text) in headers.into_iter().enumerate() {
            let slot = self.inline(text);
            header.push(Cell { tokens: Vec::new(), header: true, align: align[i], slot: Some(slot) });
        }
        let mut body = Vec::new();
        for row in rows {
            let mut cells = Vec::new();
            for (i, text) in split_cells(&row, Some(header.len())).into_iter().enumerate() {
                let slot = self.inline(text);
                cells.push(Cell { tokens: Vec::new(), header: false, align: align.get(i).copied().flatten(), slot: Some(slot) });
            }
            body.push(cells);
        }
        Some(Token::Table { raw: e[..m.end()].to_vec(), header, rows: body })
    }

    fn lheading(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_lheading.exec(e)?;
        let text = m.get(e, 1).unwrap().to_vec();
        let depth = if m.get(e, 2).unwrap()[0] == b'=' as u16 { 1 } else { 2 };
        let slot = self.inline(text.clone());
        Some(Token::Heading { raw: e[..m.end()].to_vec(), depth, text, tokens: Vec::new(), slot: Some(slot) })
    }

    fn paragraph(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_paragraph.exec(e)?;
        let body = m.get(e, 1).unwrap();
        let text = if body.last() == Some(&NL) { body[..body.len() - 1].to_vec() } else { body.to_vec() };
        let slot = self.inline(text.clone());
        Some(Token::Paragraph { raw: e[..m.end()].to_vec(), text, tokens: Vec::new(), slot: Some(slot) })
    }

    fn text(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.block_text.exec(e)?;
        let raw = e[..m.end()].to_vec();
        let slot = self.inline(raw.clone());
        Some(Token::Text { text: raw.clone(), raw, tokens: Some(Vec::new()), escaped: false, slot: Some(slot) })
    }

    fn inline_tokens(&mut self, src: &[u16], tokens: &mut Vec<Token>) -> Result<(), String> {
        let mut masked = src.to_vec();
        if !self.links.is_empty() {
            let mut from = 0;
            while let Some(m) = RULES.reflink_search.exec_from(&masked, from) {
                let hit = &masked[m.start()..m.end()];
                let open = hit.iter().rposition(|&c| c == b'[' as u16).unwrap();
                let label = &hit[open + 1..hit.len() - 1];
                if self.links.0.iter().any(|(key, _)| key == label) {
                    masked = mask(&masked, &m);
                }
                from = m.end();
            }
        }
        let mut from = 0;
        while let Some(m) = RULES.block_skip.exec_from(&masked, from) {
            masked = mask(&masked, &m);
            from = m.end();
        }
        let mut from = 0;
        while let Some(m) = RULES.any_punctuation.exec_from(&masked, from) {
            masked = cat(&[&masked[..m.start()], &utf16("++"), &masked[m.end().min(masked.len())..]]);
            from = m.end();
        }

        let mut e: &[u16] = src;
        let mut keep_prev = false;
        let mut prev_char: JsStr = Vec::new();
        while !e.is_empty() {
            if !keep_prev {
                prev_char.clear();
            }
            keep_prev = false;
            if let Some(token) = self.escape(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.tag(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.link(e)? {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.reflink(e)? {
                e = substring(e, token.raw().len());
                match (&token, tokens.last_mut()) {
                    (Token::Text { raw, text, .. }, Some(Token::Text { raw: last_raw, text: last_text, .. })) => {
                        last_raw.extend_from_slice(raw);
                        last_text.extend_from_slice(text);
                    }
                    _ => tokens.push(token),
                }
                continue;
            }
            if let Some(token) = self.em_strong(e, &masked, &prev_char)? {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = self.codespan(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(m) = RULES.br.exec(e) {
                let raw = e[..m.end()].to_vec();
                e = &e[raw.len()..];
                tokens.push(Token::Br { raw });
                continue;
            }
            if let Some(token) = self.del(e)? {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if let Some(token) = autolink(e) {
                e = substring(e, token.raw().len());
                tokens.push(token);
                continue;
            }
            if !self.state.in_link {
                if let Some(token) = url(e) {
                    e = substring(e, token.raw().len());
                    tokens.push(token);
                    continue;
                }
            }
            if let Some(m) = RULES.text.exec(e) {
                let raw = e[..m.end()].to_vec();
                e = &e[raw.len()..];
                if let Some(&last) = raw.last() {
                    if last != b'_' as u16 {
                        prev_char = vec![last];
                    }
                }
                keep_prev = true;
                match tokens.last_mut() {
                    Some(Token::Text { raw: last_raw, text: last_text, .. }) => {
                        last_raw.extend_from_slice(&raw);
                        last_text.extend_from_slice(&raw);
                    }
                    _ => tokens.push(Token::Text { text: raw.clone(), raw, tokens: None, escaped: self.state.in_raw_block, slot: None }),
                }
                continue;
            }
            if !e.is_empty() {
                return Err(infinite_loop(e));
            }
        }
        Ok(())
    }

    fn inline_vec(&mut self, src: &[u16]) -> Result<Vec<Token>, String> {
        let mut tokens = Vec::new();
        self.inline_tokens(src, &mut tokens)?;
        Ok(tokens)
    }

    fn escape(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.escape.exec(e)?;
        Some(Token::Escape { raw: e[..m.end()].to_vec(), text: m.get(e, 1).unwrap().to_vec() })
    }

    fn tag(&mut self, e: &[u16]) -> Option<Token> {
        let m = RULES.tag.exec(e)?;
        let raw = &e[..m.end()];
        if !self.state.in_link && RULES.start_a_tag.test(raw) {
            self.state.in_link = true;
        } else if self.state.in_link && RULES.end_a_tag.test(raw) {
            self.state.in_link = false;
        }
        if !self.state.in_raw_block && RULES.start_pre_script_tag.test(raw) {
            self.state.in_raw_block = true;
        } else if self.state.in_raw_block && RULES.end_pre_script_tag.test(raw) {
            self.state.in_raw_block = false;
        }
        Some(Token::Html { raw: raw.to_vec(), text: raw.to_vec() })
    }

    fn link(&mut self, e: &[u16]) -> Result<Option<Token>, String> {
        let Some(m) = RULES.link.exec(e) else { return Ok(None) };
        let mut whole = e[..m.end()].to_vec();
        let label = m.get(e, 1).unwrap().to_vec();
        let mut dest = m.get(e, 2).unwrap().to_vec();
        let mut title_raw = m.get(e, 3).map(<[u16]>::to_vec);
        let trimmed = trim(&dest).to_vec();
        if RULES.start_angle_bracket.test(&trimmed) {
            if !RULES.end_angle_bracket.test(&trimmed) {
                return Ok(None);
            }
            let inner = rtrim(slice(&trimmed, 0, -1), b'\\' as u16);
            if (trimmed.len() - inner.len()) % 2 == 0 {
                return Ok(None);
            }
        } else if let Some(close) = closing_paren(&dest) {
            let cut = if whole.first() == Some(&(b'!' as u16)) { 5 } else { 4 } + label.len() + close;
            dest.truncate(close);
            whole = trim(&whole[..cut.min(whole.len())]).to_vec();
            title_raw = Some(Vec::new());
        }
        let title = match &title_raw {
            Some(t) if !t.is_empty() => slice(t, 1, -1).to_vec(),
            _ => Vec::new(),
        };
        let mut href = trim(&dest).to_vec();
        if RULES.start_angle_bracket.test(&href) {
            href = slice(&href, 1, -1).to_vec();
        }
        let def = LinkDef {
            href: if href.is_empty() { href } else { unescape_punctuation(&href) },
            title: Some(if title.is_empty() { title } else { unescape_punctuation(&title) }),
        };
        self.output_link(&whole, &label, &def, whole.clone()).map(Some)
    }

    fn output_link(&mut self, whole: &[u16], label: &[u16], def: &LinkDef, raw: JsStr) -> Result<Token, String> {
        let href = def.href.clone();
        let title = def.title.clone().filter(|t| !t.is_empty());
        let text = RULES.output_link_replace.replace_with(label, "$1");
        if whole.first() != Some(&(b'!' as u16)) {
            self.state.in_link = true;
            let tokens = self.inline_vec(&text)?;
            self.state.in_link = false;
            return Ok(Token::Link { raw, href, title, text, tokens });
        }
        Ok(Token::Image { raw, href, title, text })
    }

    fn reflink(&mut self, e: &[u16]) -> Result<Option<Token>, String> {
        let Some(m) = RULES.reflink.exec(e).or_else(|| RULES.nolink.exec(e)) else { return Ok(None) };
        let label = match m.get(e, 2) {
            Some(l) if !l.is_empty() => l,
            _ => m.get(e, 1).unwrap_or(&[]),
        };
        let key = to_lower(&RULES.multiple_space_global.replace_with(label, " "));
        let whole = e[..m.end()].to_vec();
        let Some(def) = self.links.get(&key).cloned() else {
            let first = vec![whole[0]];
            return Ok(Some(Token::Text { raw: first.clone(), text: first, tokens: None, escaped: false, slot: None }));
        };
        let label = m.get(e, 1).unwrap_or(&[]).to_vec();
        self.output_link(&whole, &label, &def, whole.clone()).map(Some)
    }

    fn em_strong(&mut self, e: &[u16], masked: &[u16], prev_char: &[u16]) -> Result<Option<Token>, String> {
        let Some(open) = RULES.em_strong_l_delim.exec(e) else { return Ok(None) };
        if any_position(&open, e, 3) && RULES.unicode_alpha_numeric.test(prev_char) {
            return Ok(None);
        }
        let punct_before = RULES.punctuation.exec(prev_char).is_some();
        if any_position(&open, e, 1) || any_position(&open, e, 2) {
            if !prev_char.is_empty() && !punct_before {
                return Ok(None);
            }
        }
        let delims = code_points(&e[open.start()..open.end()]) - 1;
        let mut left = delims as isize;
        let mut mid = 0isize;
        let closer = if e[0] == b'*' as u16 { &RULES.em_strong_r_delim_ast } else { &RULES.em_strong_r_delim_und };
        let rest = slice(masked, -(e.len() as isize) + delims as isize, isize::MAX);
        let mut from = 0;
        while let Some(m) = closer.exec_from(rest, from) {
            from = m.end();
            let Some(run_index) = (1..=6).find(|&i| any_position(&m, rest, i)) else { continue };
            let run = m.get(rest, run_index).unwrap();
            let mut len = code_points(run) as isize;
            if run_index == 3 || run_index == 4 {
                left += len;
                continue;
            } else if (run_index == 5 || run_index == 6) && delims % 3 != 0 && (delims as isize + len) % 3 == 0 {
                mid += len;
                continue;
            }
            left -= len;
            if left > 0 {
                continue;
            }
            len = len.min(len + left + mid);
            let first_len = char::decode_utf16(rest[m.start()..m.end()].iter().copied()).next().map_or(1, |c| c.map_or(1, char::len_utf16)) as isize;
            let end = delims as isize + m.start() as isize + first_len + len;
            let raw = slice(e, 0, end).to_vec();
            if (delims as isize).min(len) % 2 == 1 {
                let text = slice(&raw, 1, -1).to_vec();
                let tokens = self.inline_vec(&text)?;
                return Ok(Some(Token::Em { raw, text, tokens }));
            }
            let text = slice(&raw, 2, -2).to_vec();
            let tokens = self.inline_vec(&text)?;
            return Ok(Some(Token::Strong { raw, text, tokens }));
        }
        Ok(None)
    }

    fn codespan(&self, e: &[u16]) -> Option<Token> {
        let m = RULES.code.exec(e)?;
        let mut text = RULES.new_line_char_global.replace_with(m.get(e, 2).unwrap(), " ");
        let has_non_space = RULES.non_space_char.test(&text);
        let padded = RULES.starting_space_char.test(&text) && RULES.ending_space_char.test(&text);
        if has_non_space && padded {
            text = text[1..text.len() - 1].to_vec();
        }
        Some(Token::Codespan { raw: e[..m.end()].to_vec(), text })
    }

    fn del(&mut self, e: &[u16]) -> Result<Option<Token>, String> {
        let Some(m) = RULES.del.exec(e) else { return Ok(None) };
        let text = m.get(e, 2).unwrap().to_vec();
        let tokens = self.inline_vec(&text)?;
        Ok(Some(Token::Del { raw: e[..m.end()].to_vec(), text, tokens }))
    }
}

fn mask(s: &[u16], m: &Match) -> JsStr {
    let len = m.end() - m.start();
    let mut out = s[..m.start()].to_vec();
    out.push(b'[' as u16);
    out.extend(std::iter::repeat_n(b'a' as u16, len.saturating_sub(2)));
    out.push(b']' as u16);
    out.extend_from_slice(&s[m.end()..]);
    out
}

fn closing_paren(s: &[u16]) -> Option<usize> {
    if !s.contains(&(b')' as u16)) {
        return None;
    }
    let mut depth = 0isize;
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' as u16 {
            i += 1;
        } else if s[i] == b'(' as u16 {
            depth += 1;
        } else if s[i] == b')' as u16 {
            depth -= 1;
            if depth < 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn indent_code_compensation(raw: &[u16], text: &[u16]) -> JsStr {
    let Some(m) = RULES.indent_code_compensation.exec(raw) else { return text.to_vec() };
    let indent = m.get(raw, 1).unwrap().len();
    let lines: Vec<JsStr> = split(text, NL)
        .into_iter()
        .map(|line| match RULES.beginning_space.exec(line) {
            Some(space) if space.end() >= indent => line[indent..].to_vec(),
            _ => line.to_vec(),
        })
        .collect();
    let parts: Vec<&[u16]> = lines.iter().map(Vec::as_slice).collect();
    join(&parts, &[NL])
}

fn split_cells(row: &[u16], count: Option<usize>) -> Vec<JsStr> {
    let spaced = RULES.find_pipe.replace(row, |m| {
        let mut escaped = false;
        let mut p = m.start() as isize - 1;
        while p >= 0 && row[p as usize] == b'\\' as u16 {
            escaped = !escaped;
            p -= 1;
        }
        if escaped { utf16("|") } else { utf16(" |") }
    });
    let mut cells = RULES.split_pipe.split(&spaced);
    if is_blank(&cells[0]) {
        cells.remove(0);
    }
    if cells.last().is_some_and(|last| is_blank(last)) {
        cells.pop();
    }
    if let Some(count) = count {
        cells.resize(count, Vec::new());
    }
    cells.into_iter().map(|cell| RULES.slash_pipe.replace_with(trim(&cell), "|")).collect()
}

fn autolink(e: &[u16]) -> Option<Token> {
    let m = RULES.autolink.exec(e)?;
    let text = m.get(e, 1).unwrap().to_vec();
    let href = if m.get(e, 2) == Some(&[b'@' as u16][..]) { cat(&[&utf16("mailto:"), &text]) } else { text.clone() };
    let inner = Token::Text { raw: text.clone(), text: text.clone(), tokens: None, escaped: false, slot: None };
    Some(Token::Link { raw: e[..m.end()].to_vec(), href, title: None, text, tokens: vec![inner] })
}

fn url(e: &[u16]) -> Option<Token> {
    let m = RULES.url.exec(e)?;
    let mut whole = e[..m.end()].to_vec();
    let href = if m.get(e, 2) == Some(&[b'@' as u16][..]) {
        cat(&[&utf16("mailto:"), &whole])
    } else {
        loop {
            let before = whole.clone();
            whole = RULES.backpedal.exec(&whole).map(|b| before[b.start()..b.end()].to_vec()).unwrap_or_default();
            if before == whole {
                break;
            }
        }
        if m.get(e, 1) == Some(utf16("www.").as_slice()) { cat(&[&utf16("http://"), &whole]) } else { whole.clone() }
    };
    let inner = Token::Text { raw: whole.clone(), text: whole.clone(), tokens: None, escaped: false, slot: None };
    Some(Token::Link { raw: whole.clone(), href, title: None, text: whole, tokens: vec![inner] })
}

pub(crate) fn escape(s: &[u16], encode: bool) -> JsStr {
    let entity = |m: &Match| {
        utf16(match s[m.start()] {
            0x26 => "&amp;",
            0x3C => "&lt;",
            0x3E => "&gt;",
            0x22 => "&quot;",
            _ => "&#39;",
        })
    };
    if encode {
        if RULES.escape_test.test(s) {
            return RULES.escape_replace.replace(s, entity);
        }
    } else if RULES.escape_test_no_encode.test(s) {
        return RULES.escape_replace_no_encode.replace(s, entity);
    }
    s.to_vec()
}

fn clean_url(href: &[u16]) -> Option<JsStr> {
    const KEEP: &[u8] = b";,/?:@&=+$-_.!~*'()#";
    let mut out = String::new();
    for unit in char::decode_utf16(href.iter().copied()) {
        let c = unit.ok()?;
        if c.is_ascii_alphanumeric() || (c.is_ascii() && KEEP.contains(&(c as u8))) {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    Some(RULES.percent_decode.replace_with(&utf16(&out), "%"))
}

pub(crate) trait Overrides {
    fn code(&self, _text: &[u16], _lang: Option<&[u16]>) -> Option<JsStr> {
        None
    }
    fn html(&self, _text: &[u16]) -> Option<JsStr> {
        None
    }
    fn link(&self, _parser: &Parser<'_>, _href: &[u16], _tokens: &[Token]) -> Option<JsStr> {
        None
    }
    fn image(&self, _href: &[u16], _title: Option<&[u16]>, _text: &[u16]) -> Option<JsStr> {
        None
    }
    fn walk_tokens(&self, _token: &mut Token) {}
}

pub(crate) struct Parser<'a> {
    overrides: &'a dyn Overrides,
}

impl Parser<'_> {
    pub(crate) fn parse(&self, tokens: &[Token], top: bool) -> JsStr {
        let mut out = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let token = &tokens[i];
            match token {
                Token::Space { .. } => {}
                Token::Hr { .. } => push(&mut out, "<hr>\n"),
                Token::Heading { depth, tokens, .. } => {
                    push(&mut out, &format!("<h{depth}>"));
                    out.extend(self.parse_inline(tokens));
                    push(&mut out, &format!("</h{depth}>\n"));
                }
                Token::Code { text, lang, .. } => out.extend(self.code(text, lang.as_deref())),
                Token::Table { header, rows, .. } => out.extend(self.table(header, rows)),
                Token::Blockquote { tokens, .. } => {
                    push(&mut out, "<blockquote>\n");
                    out.extend(self.parse(tokens, true));
                    push(&mut out, "</blockquote>\n");
                }
                Token::List { ordered, start, items, .. } => out.extend(self.list(*ordered, *start, items)),
                Token::Html { text, .. } => out.extend(self.html(text)),
                Token::Paragraph { tokens, .. } => out.extend(self.paragraph(tokens)),
                Token::Text { .. } => {
                    let mut body = self.text(token);
                    while i + 1 < tokens.len() && matches!(tokens[i + 1], Token::Text { .. }) {
                        i += 1;
                        body.push(NL);
                        body.extend(self.text(&tokens[i]));
                    }
                    if top {
                        let wrapped = Token::Text { raw: body.clone(), text: body, tokens: None, escaped: true, slot: None };
                        out.extend(self.paragraph(std::slice::from_ref(&wrapped)));
                    } else {
                        out.extend(body);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        out
    }

    pub(crate) fn parse_inline(&self, tokens: &[Token]) -> JsStr {
        let mut out = Vec::new();
        for token in tokens {
            match token {
                Token::Escape { .. } | Token::Text { .. } => out.extend(self.text(token)),
                Token::Html { text, .. } => out.extend(self.html(text)),
                Token::Link { href, title, tokens, .. } => out.extend(self.link(href, title.as_deref(), tokens)),
                Token::Image { href, title, text, .. } => out.extend(self.image(href, title.as_deref(), text)),
                Token::Strong { tokens, .. } => {
                    push(&mut out, "<strong>");
                    out.extend(self.parse_inline(tokens));
                    push(&mut out, "</strong>");
                }
                Token::Em { tokens, .. } => {
                    push(&mut out, "<em>");
                    out.extend(self.parse_inline(tokens));
                    push(&mut out, "</em>");
                }
                Token::Codespan { text, .. } => {
                    push(&mut out, "<code>");
                    out.extend(escape(text, true));
                    push(&mut out, "</code>");
                }
                Token::Br { .. } => push(&mut out, "<br>"),
                Token::Del { tokens, .. } => {
                    push(&mut out, "<del>");
                    out.extend(self.parse_inline(tokens));
                    push(&mut out, "</del>");
                }
                _ => {}
            }
        }
        out
    }

    fn code(&self, text: &[u16], lang: Option<&[u16]>) -> JsStr {
        if let Some(html) = self.overrides.code(text, lang) {
            return html;
        }
        let info = lang.unwrap_or(&[]);
        let class = RULES.not_space_start.exec(info).map(|m| info[m.start()..m.end()].to_vec()).unwrap_or_default();
        let mut body = RULES.ending_newline.replace_with(text, "");
        body.push(NL);
        let body = escape(&body, true);
        let mut out = Vec::new();
        if class.is_empty() {
            push(&mut out, "<pre><code>");
        } else {
            push(&mut out, "<pre><code class=\"language-");
            out.extend(escape(&class, false));
            push(&mut out, "\">");
        }
        out.extend(body);
        push(&mut out, "</code></pre>\n");
        out
    }

    fn html(&self, text: &[u16]) -> JsStr {
        self.overrides.html(text).unwrap_or_else(|| text.to_vec())
    }

    fn list(&self, ordered: bool, start: Option<u64>, items: &[ListItem]) -> JsStr {
        let tag = if ordered { "ol" } else { "ul" };
        let mut out = utf16(&format!("<{tag}"));
        if ordered && start != Some(1) {
            push(&mut out, &format!(" start=\"{}\"", start.unwrap_or(0)));
        }
        push(&mut out, ">\n");
        for item in items {
            out.extend(self.list_item(item));
        }
        push(&mut out, &format!("</{tag}>\n"));
        out
    }

    fn list_item(&self, item: &ListItem) -> JsStr {
        let mut out = Vec::new();
        let mut tokens = item.tokens.clone();
        if item.task {
            let checkbox = utf16(if item.checked { "<input checked=\"\" disabled=\"\" type=\"checkbox\">" } else { "<input disabled=\"\" type=\"checkbox\">" });
            let prefix = cat(&[&checkbox, &[b' ' as u16]]);
            if item.loose {
                match tokens.first_mut() {
                    Some(Token::Paragraph { text, tokens: inner, .. }) => {
                        *text = cat(&[&prefix, text]);
                        if let Some(Token::Text { text: first, escaped, .. }) = inner.first_mut() {
                            *first = cat(&[&prefix, &escape(first, false)]);
                            *escaped = true;
                        }
                    }
                    _ => tokens.insert(0, Token::Text { raw: prefix.clone(), text: prefix, tokens: None, escaped: true, slot: None }),
                }
            } else {
                out.extend(prefix);
            }
        }
        out.extend(self.parse(&tokens, item.loose));
        cat(&[&utf16("<li>"), &out, &utf16("</li>\n")])
    }

    fn paragraph(&self, tokens: &[Token]) -> JsStr {
        cat(&[&utf16("<p>"), &self.parse_inline(tokens), &utf16("</p>\n")])
    }

    fn table(&self, header: &[Cell], rows: &[Vec<Cell>]) -> JsStr {
        let row = |cells: &[Cell]| {
            let mut out = utf16("<tr>\n");
            for cell in cells {
                out.extend(self.cell(cell));
            }
            push(&mut out, "</tr>\n");
            out
        };
        let mut out = utf16("<table>\n<thead>\n");
        out.extend(row(header));
        push(&mut out, "</thead>\n");
        let body: JsStr = rows.iter().flat_map(|cells| row(cells)).collect();
        if !body.is_empty() {
            push(&mut out, "<tbody>");
            out.extend(body);
            push(&mut out, "</tbody>");
        }
        push(&mut out, "</table>\n");
        out
    }

    fn cell(&self, cell: &Cell) -> JsStr {
        let tag = if cell.header { "th" } else { "td" };
        let open = match cell.align {
            Some(align) => format!("<{tag} align=\"{}\">", align.name()),
            None => format!("<{tag}>"),
        };
        cat(&[&utf16(&open), &self.parse_inline(&cell.tokens), &utf16(&format!("</{tag}>\n"))])
    }

    fn link(&self, href: &[u16], title: Option<&[u16]>, tokens: &[Token]) -> JsStr {
        if let Some(html) = self.overrides.link(self, href, tokens) {
            return html;
        }
        let text = self.parse_inline(tokens);
        let Some(href) = clean_url(href) else { return text };
        let mut out = cat(&[&utf16("<a href=\""), &href, &utf16("\"")]);
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            out.extend(cat(&[&utf16(" title=\""), &escape(title, false), &utf16("\"")]));
        }
        out.extend(cat(&[&utf16(">"), &text, &utf16("</a>")]));
        out
    }

    fn image(&self, href: &[u16], title: Option<&[u16]>, text: &[u16]) -> JsStr {
        if let Some(html) = self.overrides.image(href, title, text) {
            return html;
        }
        let Some(href) = clean_url(href) else { return escape(text, false) };
        let mut out = cat(&[&utf16("<img src=\""), &href, &utf16("\" alt=\""), text, &utf16("\"")]);
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            out.extend(cat(&[&utf16(" title=\""), &escape(title, false), &utf16("\"")]));
        }
        push(&mut out, ">");
        out
    }

    fn text(&self, token: &Token) -> JsStr {
        match token {
            Token::Text { tokens: Some(tokens), .. } => self.parse_inline(tokens),
            Token::Text { text, escaped: true, .. } => text.clone(),
            Token::Text { text, .. } | Token::Escape { text, .. } => escape(text, false),
            _ => Vec::new(),
        }
    }
}

fn walk(tokens: &mut [Token], overrides: &dyn Overrides) {
    for token in tokens {
        overrides.walk_tokens(token);
        match token {
            Token::Table { header, rows, .. } => {
                for cell in header.iter_mut().chain(rows.iter_mut().flatten()) {
                    walk(&mut cell.tokens, overrides);
                }
            }
            Token::List { items, .. } => items.iter_mut().for_each(|item| walk(&mut item.tokens, overrides)),
            Token::Heading { tokens, .. }
            | Token::Blockquote { tokens, .. }
            | Token::Paragraph { tokens, .. }
            | Token::Link { tokens, .. }
            | Token::Strong { tokens, .. }
            | Token::Em { tokens, .. }
            | Token::Del { tokens, .. } => walk(tokens, overrides),
            Token::Text { tokens: Some(tokens), .. } => walk(tokens, overrides),
            _ => {}
        }
    }
}

fn report(message: String) -> String {
    format!("{message}\nPlease report this to https://github.com/markedjs/marked.")
}

pub(crate) fn lex(src: &[u16]) -> Result<Lexed, String> {
    Lexer::new().lex(src)
}

pub(crate) fn parse(src: &[u16], overrides: &dyn Overrides) -> Result<JsStr, String> {
    let mut lexed = lex(src).map_err(report)?;
    walk(&mut lexed.tokens, overrides);
    Ok(Parser { overrides }.parse(&lexed.tokens, true))
}
