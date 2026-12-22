use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

const KEYS: usize = 10;

fn theme_keys(theme: &str) -> Option<[(u8, u8, u8); KEYS]> {
    Some(match theme {
        "dark" => [
            (215, 119, 87), (153, 153, 153), (177, 185, 249), (78, 186, 101), (80, 80, 80),
            (255, 255, 255), (255, 107, 128), (255, 193, 7), (215, 119, 87), (0, 0, 0),
        ],
        "light" => [
            (215, 119, 87), (102, 102, 102), (87, 105, 247), (44, 122, 57), (175, 175, 175),
            (0, 0, 0), (171, 43, 63), (150, 108, 30), (215, 119, 87), (0, 0, 0),
        ],
        "dark-daltonized" => [
            (255, 153, 51), (153, 153, 153), (153, 204, 255), (51, 153, 255), (80, 80, 80),
            (255, 255, 255), (255, 102, 102), (255, 204, 0), (215, 119, 87), (0, 0, 0),
        ],
        "light-daltonized" => [
            (255, 153, 51), (102, 102, 102), (51, 102, 255), (0, 102, 153), (175, 175, 175),
            (0, 0, 0), (204, 0, 0), (255, 153, 0), (215, 119, 87), (0, 0, 0),
        ],
        _ => return None,
    })
}

fn chalk_256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return ((r as f32 - 8.0) / 247.0 * 24.0).round() as u8 + 232;
    }
    let step = |v: u8| (v as f32 / 255.0 * 5.0).round() as u8;
    16 + 36 * step(r) + 6 * step(g) + step(b)
}

fn key_for_index(theme: &str, index: u8) -> Option<Color> {
    theme_keys(theme)?
        .into_iter()
        .find(|&(r, g, b)| chalk_256(r, g, b) == index)
        .map(|(r, g, b)| Color::Rgb(r, g, b))
}

pub(crate) fn remap(theme: &str, spans: &mut [Span<'static>]) {
    if theme_keys(theme).is_none() {
        return;
    }
    let swap = |color: &mut Option<Color>| {
        if let Some(Color::Indexed(index)) = *color {
            if index >= 16 {
                if let Some(rgb) = key_for_index(theme, index) {
                    *color = Some(rgb);
                }
            }
        }
    };
    for span in spans {
        swap(&mut span.style.fg);
        swap(&mut span.style.bg);
    }
}

struct DiffPalette {
    foreground: Color,
    delete_line: Color,
    delete_word: Color,
    delete_decoration: Color,
    add_line: Color,
    add_word: Color,
    add_decoration: Color,
    storage: Color,
    title: Color,
    variable: Color,
    string: Color,
}

fn diff_palette(theme: &str) -> Option<DiffPalette> {
    let rgb = |(r, g, b): (u8, u8, u8)| Color::Rgb(r, g, b);
    let daltonized = theme.ends_with("-daltonized");
    Some(match theme {
        "dark" | "dark-daltonized" => DiffPalette {
            foreground: rgb((248, 248, 242)),
            delete_line: rgb((61, 1, 0)),
            delete_word: rgb((92, 2, 0)),
            delete_decoration: rgb((220, 90, 90)),
            add_line: rgb(if daltonized { (0, 27, 41) } else { (2, 40, 0) }),
            add_word: rgb(if daltonized { (0, 48, 71) } else { (4, 71, 0) }),
            add_decoration: rgb(if daltonized { (81, 160, 200) } else { (80, 200, 80) }),
            storage: rgb((102, 217, 239)),
            title: rgb((166, 226, 46)),
            variable: rgb((255, 255, 255)),
            string: rgb((230, 219, 116)),
        },
        "light" | "light-daltonized" => DiffPalette {
            foreground: rgb((51, 51, 51)),
            delete_line: rgb((255, 220, 220)),
            delete_word: rgb((255, 199, 199)),
            delete_decoration: rgb((207, 34, 46)),
            add_line: rgb(if daltonized { (219, 237, 255) } else { (220, 255, 220) }),
            add_word: rgb(if daltonized { (179, 217, 255) } else { (178, 255, 178) }),
            add_decoration: rgb(if daltonized { (36, 87, 138) } else { (36, 138, 61) }),
            storage: rgb((167, 29, 93)),
            title: rgb((121, 93, 163)),
            variable: rgb((0, 134, 179)),
            string: rgb((24, 54, 145)),
        },
        _ => return None,
    })
}

pub(crate) fn code_rows(theme: &str) -> Option<Vec<(Vec<Span<'static>>, Option<Color>)>> {
    let p = diff_palette(theme)?;
    let fg = |color: Color| Style::default().fg(color);
    let on = |color: Color, bg: Color| Style::default().fg(color).bg(bg);
    let span = |text: &str, style: Style| Span::styled(text.to_string(), style);
    let gap = || Span::raw(" ");
    Some(vec![
        (
            vec![
                gap(),
                span(" 1", fg(p.foreground).add_modifier(Modifier::DIM)),
                gap(),
                span(" ", fg(p.foreground)),
                span("function", fg(p.storage)),
                span(" ", fg(p.foreground)),
                span("greet", fg(p.title)),
                span("()", fg(p.foreground)),
                gap(),
                span("{", fg(p.foreground)),
            ],
            None,
        ),
        (
            vec![
                gap(),
                span(" 2 -", on(p.delete_decoration, p.delete_line)),
                span("  console.log(\"Hello, ", on(p.foreground, p.delete_line)),
                span("World", on(p.foreground, p.delete_word)),
                span("!\");", on(p.foreground, p.delete_line)),
            ],
            Some(p.delete_line),
        ),
        (
            vec![
                gap(),
                span(" 2 +", on(p.add_decoration, p.add_line)),
                span("  ", on(p.foreground, p.add_line)),
                span("console", on(p.variable, p.add_line)),
                span(".", on(p.foreground, p.add_line)),
                span("log", on(p.title, p.add_line)),
                span("(", on(p.foreground, p.add_line)),
                span("\"Hello, ", on(p.string, p.add_line)),
                span("MikMik", on(p.string, p.add_word)),
                span("!\"", on(p.string, p.add_line)),
                span(");", on(p.foreground, p.add_line)),
            ],
            Some(p.add_line),
        ),
        (
            vec![gap(), span(" 3", fg(p.foreground).add_modifier(Modifier::DIM)), gap(), span(" }", fg(p.foreground))],
            None,
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_keys_reproduce_the_captured_indices() {
        assert_eq!(chalk_256(215, 119, 87), 174);
        assert_eq!(chalk_256(153, 153, 153), 246);
        assert_eq!(key_for_index("dark", 174), Some(Color::Rgb(215, 119, 87)));
        assert_eq!(key_for_index("dark-daltonized", 174), Some(Color::Rgb(215, 119, 87)), "the clawd body");
        assert_eq!(key_for_index("dark-daltonized", 215), Some(Color::Rgb(255, 153, 51)), "the welcome title");
        assert_eq!(key_for_index("light", 105), Some(Color::Rgb(87, 105, 247)));
        assert_eq!(key_for_index("dark-ansi", 174), None);
    }
}
