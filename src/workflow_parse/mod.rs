mod ident;
mod lexer;
mod parser;
mod regexp;

use parser::{Fail, Instrument, Parser};

const ADVICE: &str = "Workflow scripts must be plain JavaScript \u{2014} common causes are TypeScript syntax (type annotations, interfaces, generics) and broken string quoting or escaping.";
/// 2.1.346's refusal of a script that nests too deeply (@82630479), shown on
/// its own: no parse-error prefix and no advice.
const OVERFLOW: &str = "The script nests too deeply to be read. Split its longest expression into several statements.";
const AWAIT_USING_REFUSAL: &str = "'await using' declarations are not supported in workflow scripts.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub message: String,
    pub location: Option<(usize, usize)>,
}

struct Parsed {
    result: Result<(), SyntaxError>,
    input: Vec<u16>,
    first_statement_end: Option<usize>,
    instrument: Option<Instrument>,
}

fn parse(text: String, instrument: bool) -> Parsed {
    let worker = std::thread::Builder::new()
        .name("workflow-parse".to_owned())
        .stack_size(1 << 30)
        .spawn(move || {
            let mut parser = Parser::new(&text);
            if instrument { parser.instrument = Some(Instrument::default()); }
            let result = parser.parse().map_err(|fail| match fail {
                Fail::Raise { pos, message } => {
                    let (line, column) = lexer::line_info(&parser.input, pos);
                    SyntaxError { message: format!("{message} ({line}:{column})"), location: Some((line, column)) }
                }
                Fail::InvalidTemplateEscape => unreachable!("template escapes are caught by the template reader"),
                Fail::Overflow => SyntaxError { message: OVERFLOW.to_owned(), location: None },
            });
            Parsed { result, input: parser.input, first_statement_end: parser.first_statement_end, instrument: parser.instrument }
        });
    match worker.map(|handle| handle.join()) {
        Ok(Ok(parsed)) => parsed,
        _ => Parsed {
            result: Err(SyntaxError { message: OVERFLOW.to_owned(), location: None }),
            input: Vec::new(),
            first_statement_end: None,
            instrument: None,
        },
    }
}

pub fn check(source: &str) -> Result<(), SyntaxError> {
    parse(source.to_owned(), false).result
}

pub fn report(source: &str, error: &SyntaxError) -> String {
    const WIDTH: usize = 80;
    let message = &error.message;
    if error.location.is_none() && message == OVERFLOW {
        return OVERFLOW.to_owned();
    }
    let units: Vec<u16> = source.encode_utf16().collect();
    let line = error.location.and_then(|(line, column)| {
        units.split(|&unit| unit == 10).nth(line.wrapping_sub(1)).map(|text| (text, column))
    });
    let Some((text, column)) = line else {
        return format!("Script parse error: {message}. {ADVICE}");
    };
    let at = column.min(text.len());
    let start = (at as i64 - (WIDTH / 2) as i64).min(text.len() as i64 - WIDTH as i64).max(0) as usize;
    let window = String::from_utf16_lossy(&text[start..(start + WIDTH).min(text.len())]);
    let caret = format!("{}^", " ".repeat(at - start));
    format!("Script parse error: {message}\n\n{window}\n{caret}\n\n{ADVICE}")
}

fn is_js_space(unit: u16) -> bool {
    matches!(unit, 9..=13 | 32 | 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

pub fn script_body(source: &str) -> Option<String> {
    let parsed = parse(source.to_owned(), false);
    parsed.result.ok()?;
    let rest = &parsed.input[parsed.first_statement_end.unwrap_or(0)..];
    let lead = rest.iter().take_while(|&&unit| unit == 59 || is_js_space(unit)).count();
    let rest = match rest[..lead].iter().rposition(|&unit| unit == 10) {
        Some(newline) => &rest[newline + 1..],
        None => rest,
    };
    let start = rest.iter().take_while(|&&unit| is_js_space(unit)).count();
    Some(String::from_utf16_lossy(&rest[start..]))
}

pub struct Instrumented {
    pub body: String,
    pub functions: Vec<([usize; 4], Option<String>)>,
    pub lowered: Vec<[usize; 5]>,
    pub tails: Vec<[usize; 2]>,
}

pub struct Launch {
    pub script: Instrumented,
    pub compile_error: Option<String>,
    pub refusal: Option<String>,
}

pub fn instrument(body: &str) -> Result<Launch, String> {
    use std::collections::BTreeMap;
    const HEAD: &str = "(async () => {'use strict';\n";
    const TAIL: &str = "\n})()";
    let parsed = parse(format!("{HEAD}{body}{TAIL}"), true);
    parsed.result.map_err(|error| error.message)?;
    let instrument = parsed.instrument.unwrap_or_default();
    let mut input = parsed.input;
    for &(at, text) in &instrument.replaces {
        for (offset, unit) in text.encode_utf16().enumerate() { input[at + offset] = unit; }
    }
    let mut oracle: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for &(at, text) in instrument.inserts.iter().rev() { oracle.entry(at).or_default().push(text); }
    let mut closes: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut opens: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, lowering) in instrument.lowering.iter().enumerate() {
        if lowering.close { closes.entry(lowering.pos).or_default().push(index); }
    }
    for (index, lowering) in instrument.lowering.iter().enumerate().rev() {
        if !lowering.close { opens.entry(lowering.pos).or_default().push(index); }
    }
    let n = input.len();
    let (mut text, mut reference) = (Vec::with_capacity(n + n / 4), Vec::with_capacity(n + n / 4));
    let (mut text_before, mut text_at, mut reference_at) = (vec![0; n + 1], vec![0; n + 1], vec![0; n + 1]);
    let mut lowered_start = vec![0; instrument.lowering.len()];
    for p in 0..=n {
        text_before[p] = text.len();
        let inserts = oracle.get(&p).map(Vec::as_slice).unwrap_or(&[]);
        let split = inserts.iter().take_while(|&&insert| insert == "))").count();
        for insert in &inserts[..split] {
            text.extend(insert.encode_utf16());
            reference.extend(insert.encode_utf16());
        }
        for &index in closes.get(&p).into_iter().flatten().chain(opens.get(&p).into_iter().flatten()) {
            lowered_start[index] = text.len();
            text.extend(instrument.lowering[index].text.encode_utf16());
        }
        for insert in &inserts[split..] {
            text.extend(insert.encode_utf16());
            reference.extend(insert.encode_utf16());
        }
        text_at[p] = text.len();
        reference_at[p] = reference.len();
        if p < n {
            text.push(input[p]);
            reference.push(input[p]);
        }
    }
    // The head is one line, so the wrapper's lines are `workflow.js`'s.
    let wrapper_arrow = 1;
    let functions = instrument.functions.iter().filter(|(start, ..)| *start != wrapper_arrow).map(|(start, end, name)| {
        let (line, column) = lexer::line_info(&text, text_at[*start]);
        let (end_line, end_column) = lexer::line_info(&text, text_before[*end]);
        ([line, column + 1, end_line, end_column + 1], name.clone())
    }).collect();
    let reference_column = |offset: usize, after: usize| {
        let (line, column) = lexer::line_info(&reference, reference_at[offset]);
        (line, column + 1 + after)
    };
    let lowered = instrument.lowering.iter().zip(&lowered_start).map(|(lowering, &start)| {
        let (line, column) = lexer::line_info(&text, start);
        let length = lowering.text.encode_utf16().count();
        let (target_line, target_column) = match lowering.target {
            parser::Target::None => (0, 0),
            parser::Target::At(offset) => reference_column(offset, 0),
            // The column after the function's closing brace.
            parser::Target::FunctionEnd(id) => reference_column(instrument.fn_ends[id].saturating_sub(1), 1),
        };
        [line, column + 1, column + length, target_line, target_column]
    }).collect();
    let tails = instrument.tails.iter().map(|&paren| {
        let (line, column) = lexer::line_info(&text, text_at[paren]);
        [line, column + 1]
    }).collect();
    let head = HEAD.encode_utf16().count();
    let tail_start = n - TAIL.encode_utf16().count();
    Ok(Launch {
        script: Instrumented { body: String::from_utf16_lossy(&text[text_before[head]..text_at[tail_start]]), functions, lowered, tails },
        compile_error: instrument.compile_error,
        refusal: instrument.refusal.or_else(|| instrument.await_using.then(|| AWAIT_USING_REFUSAL.to_owned())),
    })
}

#[cfg(test)]
mod tests;
