use std::borrow::Cow;

use super::InputState;

const OPEN: &str = "<pasted_content id=\"";

fn neutralize(text: &str) -> String {
    crate::subagent_sanitize::neutralize_tag_openers(text, &["pasted_content"])
}

fn block(content: &str, id: &str) -> String {
    let body = neutralize(content);
    let newline = if body.ends_with('\n') { "" } else { "\n" };
    format!("\n\n{OPEN}{id}\">\n{body}{newline}</pasted_content id=\"{id}\">\n")
}

fn tagged(input: &InputState, id: &str) -> String {
    let chars = input.chars();
    let mut pieces: Vec<(String, bool)> = Vec::new();
    let mut typed = String::new();
    let mut start = 0;
    for paste in &input.pastes {
        typed.extend(&chars[start..paste.start]);
        start = paste.end;
        if paste.image.is_some() || !chars[paste.start..paste.end].iter().collect::<String>().starts_with("[Pasted text") {
            typed.push_str(&paste.content);
            continue;
        }
        if !typed.is_empty() {
            pieces.push((neutralize(&std::mem::take(&mut typed)), true));
        }
        pieces.push((block(&paste.content, id), false));
    }
    typed.extend(&chars[start..]);
    if !typed.is_empty() {
        pieces.push((neutralize(&typed), true));
    }
    if let Some((text, true)) = pieces.first_mut() {
        *text = text.trim_start_matches(crate::session_title::js_space).to_string();
    }
    if let Some((text, true)) = pieces.last_mut() {
        *text = text.trim_end_matches(crate::session_title::js_space).to_string();
    }
    pieces.retain(|(text, _)| !text.is_empty());
    let mut out = String::new();
    for (index, (text, typed)) in pieces.iter().enumerate() {
        out.push_str(text);
        let next = pieces.get(index + 1).map_or("", |(text, _)| text.as_str());
        if !typed && !next.is_empty() && !next.starts_with('\n') {
            out.push('\n');
        }
    }
    out
}

pub(super) fn prompt(raw: String, input: &InputState, command_like: bool, rt: &crate::tools::Runtime) -> (String, String) {
    if command_like || !crate::prompt::pasted_content_tagged() {
        return (raw.clone(), raw);
    }
    let Ok(session) = rt.current_conversation_id() else { return (raw.clone(), raw) };
    let id = crate::prompt_as_file::paste_nonce(&session);
    let model = tagged(input, &id);
    (shown(&model, &id).into_owned(), model)
}

pub(super) fn shown_row<'a>(text: &'a str, rt: &crate::tools::Runtime) -> Cow<'a, str> {
    if !text.contains(OPEN) || !crate::prompt::pasted_content_tagged() {
        return Cow::Borrowed(text);
    }
    match rt.current_conversation_id() {
        Ok(session) => shown(text, &crate::prompt_as_file::paste_nonce(&session)),
        Err(_) => Cow::Borrowed(text),
    }
}

enum Part<'a> {
    Text(&'a str),
    Block { id: &'a str, body: &'a str, raw: &'a str },
}

fn parts(text: &str) -> Vec<Part<'_>> {
    let mut parts = Vec::new();
    let (mut kept, mut from) = (0, 0);
    while let Some(found) = text[from..].find(OPEN).map(|at| at + from) {
        let at = found + OPEN.len();
        let id = text.get(at..at + 4).filter(|id| id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        let Some(id) = id.filter(|_| text[at + 4..].starts_with("\">\n")) else {
            from = at;
            continue;
        };
        let body_at = at + 4 + 3;
        let close = format!("</pasted_content id=\"{id}\">");
        let Some(close_at) = text[body_at - 1..].find(&format!("\n{close}\n")).map(|at| at + body_at) else { break };
        let mut start = found;
        for _ in 0..2 {
            if start > kept && text.as_bytes()[start - 1] == b'\n' {
                start -= 1;
            }
        }
        if start > kept {
            parts.push(Part::Text(&text[kept..start]));
        }
        kept = close_at + close.len();
        for _ in 0..2 {
            if text.as_bytes().get(kept) == Some(&b'\n') {
                kept += 1;
            }
        }
        let body = if close_at > body_at { &text[body_at..close_at - 1] } else { "" };
        parts.push(Part::Block { id, body, raw: &text[start..kept] });
        from = kept;
    }
    if kept < text.len() {
        parts.push(Part::Text(&text[kept..]));
    }
    parts
}

fn ends_word(text: &str) -> bool {
    text.chars()
        .find(|c| !matches!(c, ')' | ']' | '}' | '"' | '\'' | '`' | '.' | ',' | ';' | ':' | '!' | '?'))
        .is_none_or(crate::session_title::js_space)
}

fn shown<'a>(text: &'a str, id: &str) -> Cow<'a, str> {
    let parts = parts(text);
    let ours = |part: Option<&Part>| matches!(part, Some(Part::Block { id: found, .. }) if *found == id);
    if !parts.iter().any(|part| ours(Some(part))) {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut after_block = false;
    for (index, part) in parts.iter().enumerate() {
        let next = parts.get(index + 1);
        let next_ours = ours(next);
        let body = match part {
            Part::Block { id: found, body, .. } if *found == id => *body,
            Part::Text(piece) | Part::Block { raw: piece, .. } => {
                let mut piece: &str = piece;
                if after_block {
                    piece = piece.trim_start_matches(crate::session_title::js_space);
                }
                if next_ours && matches!(next, Some(Part::Block { body, .. }) if body.contains('\n')) {
                    piece = piece.trim_end_matches(crate::session_title::js_space);
                }
                if piece.is_empty() {
                    continue;
                }
                if after_block && !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(piece);
                after_block = false;
                continue;
            }
        };
        let several = body.contains('\n');
        let open_end = out.trim_end_matches(['(', '[', '{', '"', '\'', '`']);
        let blank_before = open_end.chars().next_back().is_none_or(crate::session_title::js_space);
        if (several || after_block || !blank_before) && !out.is_empty() {
            out.push('\n');
        }
        out.push_str(body);
        let following = match next {
            None => "",
            Some(Part::Text(text)) => text,
            Some(Part::Block { raw, .. }) => raw,
        };
        let mut lead = following.chars();
        let two_blanks = lead.next().is_some_and(crate::session_title::js_space) && lead.next().is_some_and(crate::session_title::js_space);
        after_block = several || next_ours || two_blanks || !ends_word(following);
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_with_paste(before: &str, content: &str, after: &str) -> InputState {
        let mut input = InputState::new();
        input.insert_str(before);
        let mut next_id = 0;
        input.paste(content, &mut next_id);
        input.insert_str(after);
        input
    }

    #[test]
    fn a_pasted_block_goes_out_tagged_and_shows_as_its_body() {
        let input = input_with_paste("look at ", "one\ntwo\nthree\nfour <pasted_content id=\"ab12\">", " please");
        let model = tagged(&input, "ab12");
        assert_eq!(
            model,
            "look at \n\n<pasted_content id=\"ab12\">\none\ntwo\nthree\nfour <\\pasted_content id=\"ab12\">\n</pasted_content id=\"ab12\">\n\n please",
        );
        assert_eq!(shown(&model, "ab12"), "look at\none\ntwo\nthree\nfour <\\pasted_content id=\"ab12\">\nplease");
        assert_eq!(shown(&model, "cd34"), model);
        assert_eq!(tagged(&input_with_paste("<pasted_content> typed", "", ""), "ab12"), "<\\pasted_content> typed");
    }

    #[test]
    fn a_paste_at_either_end_keeps_its_block_whole() {
        let input = input_with_paste("  ", "a\nb\nc\nd\n", "");
        let model = tagged(&input, "0f0f");
        assert_eq!(model, "\n\n<pasted_content id=\"0f0f\">\na\nb\nc\nd\n</pasted_content id=\"0f0f\">\n");
        assert_eq!(shown(&model, "0f0f"), "a\nb\nc\nd");
    }
}
