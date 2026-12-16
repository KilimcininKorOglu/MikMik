mod note;
pub(crate) mod yaml;

use std::path::Path;

pub(crate) use note::stamp;

fn in_memory_folder(path: &Path, cwd: &Path, bare: bool) -> bool {
    path.extension().is_some_and(|ext| ext == "md")
        && crate::config::auto_memory_path(cwd, bare).is_some_and(|dir| crate::tools::normalize(path).starts_with(crate::tools::normalize(&dir)))
}

pub fn is_note(cwd: &Path, raw: &str) -> bool {
    let path = if Path::new(raw).is_absolute() { Path::new(raw).to_path_buf() } else { cwd.join(raw) };
    in_memory_folder(&path, cwd, false)
}

pub fn stamped(rt: &crate::tools::Runtime, path: &Path, content: &str) -> Option<String> {
    if !in_memory_folder(path, &rt.cwd(), rt.bare) {
        return None;
    }
    let session = rt.api.current_session_id().ok()?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let written = stamp(content, &session, &now);
    (written != content).then_some(written)
}

#[cfg(test)]
mod tests {
    use super::yaml::{self, Yaml};
    use super::*;

    const SESSION: &str = "11111111-2222-3333-4444-555555555555";
    const NOW: &str = "2026-12-06T10:47:31.724Z";


    #[test]
    fn a_note_without_frontmatter_is_left_alone() {
        assert_eq!(stamp("no frontmatter here\n", SESSION, NOW), "no frontmatter here\n");
        assert_eq!(stamp("\u{feff}---\nname: x\n---\nb\n", SESSION, NOW), "\u{feff}---\nname: x\n---\nb\n");
    }
    #[test]
    fn dates_existing_notes_without_disturbing_yaml_values() {
        for extra in [
            "# retained comment\n",
            "details: |\n  first line\n  second line\n",
            "details: {first: one, second: [two, three]}\n",
        ] {
            let input = format!("---\nname: x\n{extra}metadata:\n  originSessionId: old-session\n---\nbody\n");
            let expected = format!("---\nname: x\n{extra}metadata:\n  originSessionId: old-session\n  modified: {NOW}\n---\nbody\n");
            assert_eq!(stamp(&input, SESSION, NOW), expected);
        }
    }

    #[test]
    fn names_become_slugs() {
        assert_eq!(note::slug("Tabs Pref"), "tabs-pref");
        assert_eq!(note::slug("already_ok-1"), "already_ok-1");
        assert_eq!(note::slug("  --Weird__Name!! "), "weird-name");
        assert_eq!(note::slug(""), "");
    }

    #[test]
    fn numbers_print_as_javascript_prints_them() {
        for (value, text) in [(7.0, "7"), (1000.0, "1000"), (0.1, "0.1"), (1e21, "1e+21"), (1e-7, "1e-7"), (123456789012345680000.0, "123456789012345680000"), (-2.5, "-2.5"), (f64::INFINITY, ".inf")] {
            assert_eq!(yaml::js_number(value), text);
        }
    }

    #[test]
    fn block_and_folded_scalars_read_with_their_chomping() {
        let read = |text: &str| yaml::parse(text).unwrap();
        let map = |key: &str, value: &str| Yaml::Map(vec![(key.to_string(), Yaml::Text(value.to_string()))]);
        assert_eq!(read("a: |\n  x\n  y\n"), map("a", "x\ny\n"));
        assert_eq!(read("a: |-\n  x\n\nb: 1"), Yaml::Map(vec![("a".into(), Yaml::Text("x".into())), ("b".into(), Yaml::Number(1.0))]));
        assert_eq!(read("a: >\n  x\n  y\n\n  z\n"), map("a", "x y\nz\n"));
        assert_eq!(read("a: |+\n  x\n\n"), map("a", "x\n\n"));
    }

    #[test]
    fn flow_collections_read_across_lines_and_comments() {
        let document = yaml::parse("a: [1, {b: c}, 'd e'] # note\nf: {g: [\n  h, i]}\n").unwrap();
        let expected = Yaml::Map(vec![
            ("a".into(), Yaml::List(vec![Yaml::Number(1.0), Yaml::Map(vec![("b".into(), Yaml::Text("c".into()))]), Yaml::Text("d e".into())])),
            ("f".into(), Yaml::Map(vec![("g".into(), Yaml::List(vec![Yaml::Text("h".into()), Yaml::Text("i".into())]))])),
        ]);
        assert_eq!(document, expected);
    }
}
