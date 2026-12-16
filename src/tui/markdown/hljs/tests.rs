use std::io::Read as _;

use serde_json::Value;

use super::*;

fn steps() -> Vec<Value> {
    let packed: &[u8] = include_bytes!("reference.json.gz");
    let mut text = String::new();
    flate2::read::GzDecoder::new(packed).read_to_string(&mut text).expect("fixtures unpack");
    let value: Value = serde_json::from_str(&text).expect("fixtures parse");
    value["steps"].as_array().cloned().unwrap_or_default()
}

fn tone_name(tone: Tone) -> String {
    match tone {
        Tone::Default => "default".into(),
        Tone::Rgb(r, g, b) => format!("rgb({r},{g},{b})"),
        Tone::Ansi(index) => format!("ansi({index})"),
    }
}

fn pieces_json(pieces: &[(Option<String>, String)]) -> Value {
    Value::Array(pieces.iter().map(|(scope, text)| serde_json::json!([scope, text])).collect())
}

const TOP: [&str; 30] = [
    "javascript", "typescript", "python", "rust", "go", "java", "c", "cpp", "csharp", "ruby", "php", "swift", "kotlin", "scala", "bash",
    "shell", "sql", "json", "yaml", "xml", "css", "scss", "markdown", "dockerfile", "makefile", "lua", "perl", "r", "dart", "ini",
];

#[test]
fn every_language_colours_its_lines_as_the_reference_does() {
    let schemes = [("dark", Scheme::Dark), ("light", Scheme::Light), ("ansi", Scheme::Ansi { light: false })];
    let mut mismatches = Vec::new();
    let mut checked = 0;
    let mut top_lines = 0;
    with(|highlighter| {
        for step in steps() {
            if let Some(name) = step["ensure"].as_str() {
                let got = highlighter.ensure_language(name);
                assert_eq!(got.as_deref(), step["got"].as_str(), "registering {name}");
                continue;
            }
            if let Some(path) = step["file"].as_str() {
                let lines: Vec<&str> = step["lines"].as_array().unwrap().iter().map(|line| line.as_str().unwrap()).collect();
                let mut file = FileLines::new(path, lines.first().copied());
                assert_eq!(file.language(), step["lang"].as_str(), "the language of {path}");
                for (index, line) in lines.iter().enumerate() {
                    let want = &step["rows"][index];
                    let got: Value = match file.line(line) {
                        Some(pieces) => Value::Array(
                            pieces.iter().map(|(scope, text)| serde_json::json!([tone_name(Scheme::Dark.tone(scope.as_deref())), text])).collect(),
                        ),
                        None => serde_json::json!([["default", format!("{line}\n")]]),
                    };
                    if &got != want {
                        mismatches.push(format!("{path} line {index}: want {want}, got {got}"));
                    }
                }
                continue;
            }
            let language = step["lang"].as_str().unwrap();
            let text = step["text"].as_str().unwrap();
            checked += 1;
            if TOP.contains(&language) {
                top_lines += 1;
            }
            let got = highlighter.line_pieces(language, &format!("{text}\n"));
            if step["failed"].as_bool() == Some(true) {
                if got.is_some() {
                    mismatches.push(format!("{language} {text:?}: the reference gave up on it"));
                }
                continue;
            }
            let Some(got) = got else {
                mismatches.push(format!("{language} {text:?}: gave up where the reference did not"));
                continue;
            };
            if pieces_json(&got) != step["pieces"] {
                mismatches.push(format!("{language} {text:?}:\n  want {}\n  got  {}", step["pieces"], pieces_json(&got)));
                continue;
            }
            for (name, scheme) in schemes {
                let tones: Vec<String> = got.iter().map(|(scope, _)| tone_name(scheme.tone(scope.as_deref()))).collect();
                if serde_json::json!(tones) != step["colours"][name] {
                    mismatches.push(format!("{language} {text:?} on {name}: want {}, got {tones:?}", step["colours"][name]));
                }
            }
        }
    });
    assert!(checked > 1500 && top_lines > 300, "the fixtures cover every language ({checked} lines, {top_lines} in the top 30)");
    assert!(mismatches.is_empty(), "{} of {checked} lines differ:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
fn a_line_too_long_for_its_grammar_draws_plain_and_the_rest_keep_colour() {
    let long = "word\n".repeat(2_000);
    with(|highlighter| {
        highlighter.ensure_language("http");
        highlighter.ensure_language("javascript");
        let code: Vec<u16> = long.encode_utf16().collect();
        assert!(matches!(highlighter.highlight(&code, "http"), Err(Fail::Limit)));
        assert!(highlighter.highlight(&code, "javascript").is_ok());
        let line: Vec<u16> = format!("{}\n", "a ".repeat(4_500)).encode_utf16().collect();
        assert!(matches!(highlighter.highlight(&line, "javascript"), Err(Fail::Limit)));
    });
}

#[test]
fn quadratic_runs_are_counted_as_the_reference_counts_them() {
    let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
    assert_eq!(quadratic(&units(&"x".repeat(256)), None), 0.0, "256 units cost nothing");
    let run = "x".repeat(300);
    assert_eq!(quadratic(&units(&format!("{run} {run}")), None), 601.0 * 601.0);
    assert_eq!(quadratic(&units(&format!("{run}\n{run}")), None), 2.0 * 300.0 * 300.0);
    let marked = format!("{}{}", "`".repeat(10), "y".repeat(290));
    assert_eq!(quadratic_work(&units(&marked), "markdown"), 10.0 * 300.0);
    assert_eq!(quadratic_work(&units(&format!("<script>{marked}")), "markdown"), 308.0 * 308.0);
    assert_eq!(quadratic_work(&units(&marked), "json"), 0.0, "JSON is not among the quadratic grammars");
}
