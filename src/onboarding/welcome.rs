use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{bg, fg, Asset};

#[derive(Clone, Copy)]
enum Ink {
    Plain,
    Dim,
    Bold,
    Body,
    BodyOnBackground,
    FaceOnBody,
    BodyFill,
}

const DARK_ART: [&[(&str, Ink)]; 15] = [
    &[("..........................................................", Ink::Plain)],
    &[("                                                          ", Ink::Plain)],
    &[("     *                                       █████▓▓░     ", Ink::Plain)],
    &[("                                 *         ███▓░     ░░   ", Ink::Plain)],
    &[("            ░░░░░░                        ███▓░           ", Ink::Plain)],
    &[("    ░░░   ░░░░░░░░░░                      ███▓░           ", Ink::Plain)],
    &[("   ░░░░░░░░░░░░░░░░░░░    ", Ink::Plain), ("*", Ink::Bold), ("                ██▓░░      ▓   ", Ink::Plain)],
    &[("                                             ░▓▓███▓▓░    ", Ink::Plain)],
    &[(" *                                 ░░░░                   ", Ink::Dim)],
    &[("                                 ░░░░░░░░                 ", Ink::Dim)],
    &[("                               ░░░░░░░░░░░░░░░░           ", Ink::Dim)],
    &[("      ", Ink::Plain), (" █████████ ", Ink::Body), ("                                       ", Ink::Plain), ("*", Ink::Dim), (" ", Ink::Plain)],
    &[("      ", Ink::Plain), ("██▄█████▄██", Ink::Body), ("                        ", Ink::Plain), ("*", Ink::Bold), ("                ", Ink::Plain)],
    &[("      ", Ink::Plain), (" █████████ ", Ink::Body), ("     *                                   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("█ █   █ █", Ink::Body), ("..........................................", Ink::Plain)],
];
const LIGHT_ART: [&[(&str, Ink)]; 15] = [
    &[("..........................................................", Ink::Plain)],
    &[("                                                          ", Ink::Plain)],
    &[("                                                          ", Ink::Plain)],
    &[("                                                          ", Ink::Plain)],
    &[("            ░░░░░░                                        ", Ink::Plain)],
    &[("    ░░░   ░░░░░░░░░░                                      ", Ink::Plain)],
    &[("   ░░░░░░░░░░░░░░░░░░░                                    ", Ink::Plain)],
    &[("                                                          ", Ink::Plain)],
    &[("                           ░░░░", Ink::Dim), ("                     ██    ", Ink::Plain)],
    &[("                         ░░░░░░░░░░", Ink::Dim), ("               ██▒▒██  ", Ink::Plain)],
    &[("                                            ▒▒      ██   ▒", Ink::Plain)],
    &[("      ", Ink::Plain), (" █████████ ", Ink::Body), ("                         ▒▒░░▒▒      ▒ ▒▒", Ink::Plain)],
    &[("      ", Ink::Plain), ("██▄█████▄██", Ink::BodyOnBackground), ("                           ▒▒         ▒▒ ", Ink::Plain)],
    &[("      ", Ink::Plain), (" █████████ ", Ink::Body), ("                          ░          ▒   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("█ █   █ █", Ink::Body), ("..........................░..........▒....", Ink::Plain)],
];

const DARK_APPLE: [&[(&str, Ink)]; 4] = [
    &[("                                                      ", Ink::Plain), ("*", Ink::Dim), ("   ", Ink::Plain)],
    &[("      ", Ink::Plain), ("\u{2597}", Ink::Body), (" \u{2597}     \u{2596} ", Ink::FaceOnBody), ("\u{2596}", Ink::Body), ("                       ", Ink::Plain), ("*", Ink::Bold), ("                 ", Ink::Plain)],
    &[("       ", Ink::Plain), ("         ", Ink::BodyFill), ("      *                                   ", Ink::Plain)],
    &[(".......", Ink::Plain), (" ", Ink::BodyFill), (" ", Ink::Plain), (" ", Ink::BodyFill), ("   ", Ink::Plain), (" ", Ink::BodyFill), (" ", Ink::Plain), (" ", Ink::BodyFill), ("..........................................", Ink::Plain)],
];
const LIGHT_APPLE: [&[(&str, Ink)]; 4] = [
    &[("                                          \u{2592}\u{2592}\u{2591}\u{2591}\u{2592}\u{2592}      \u{2592} \u{2592}\u{2592}", Ink::Plain)],
    &[("      ", Ink::Plain), ("\u{2597}", Ink::Body), (" \u{2597}     \u{2596} ", Ink::FaceOnBody), ("\u{2596}", Ink::Body), ("                           \u{2592}\u{2592}         \u{2592}\u{2592} ", Ink::Plain)],
    &[("       ", Ink::Plain), ("         ", Ink::BodyFill), ("                           \u{2591}          \u{2592}   ", Ink::Plain)],
    &[(".......", Ink::Plain), (" ", Ink::BodyFill), (" ", Ink::Plain), (" ", Ink::BodyFill), ("   ", Ink::Plain), (" ", Ink::BodyFill), (" ", Ink::Plain), (" ", Ink::BodyFill), ("..........................\u{2591}..........\u{2592}....", Ink::Plain)],
];

pub(super) fn rows(theme: &str, asset: &Asset, tall: bool, apple: bool) -> Vec<Line<'static>> {
    let claude = Style::default().fg(fg(asset.header.first().and_then(|run| run.fg)));
    let mut dim = Style::default().fg(fg(asset.sub_fg));
    if asset.sub_dim {
        dim = dim.add_modifier(Modifier::DIM);
    }
    // The body's colour from the art's last row (`.......█ █   █ █...`), its
    // background from the row that sets one (the light art's face).
    let body_run = asset.art.last().and_then(|row| row.get(1));
    let body = Style::default().fg(fg(body_run.and_then(|run| run.fg)));
    let face = asset.art.iter().flatten().find_map(|run| run.bg);
    let body_color = body_run.and_then(|run| run.fg);
    let face_color = face.or(Some(16));
    let style = |ink: Ink| match ink {
        Ink::Plain => Style::default(),
        Ink::Dim => dim,
        Ink::Bold => Style::default().add_modifier(Modifier::BOLD),
        Ink::Body => body,
        Ink::BodyOnBackground => body.bg(bg(face)),
        Ink::FaceOnBody => Style::default().fg(fg(face_color)).bg(bg(body_color)),
        Ink::BodyFill => Style::default().bg(bg(body_color)),
    };
    let version = if tall { concat!("v", env!("CLAUDE_CODE_VERSION"), " ") } else { concat!("v", env!("CLAUDE_CODE_VERSION")) };
    let mut lines = vec![Line::from(vec![Span::styled("Welcome to Dario Code ", claude), Span::styled(version, dim)])];
    if !tall {
        return lines;
    }
    let light = theme.starts_with("light");
    let art: &[&[(&str, Ink)]] = if light { &LIGHT_ART } else { &DARK_ART };
    let apple_rows: &[&[(&str, Ink)]] = if !apple {
        &[]
    } else if light {
        &LIGHT_APPLE
    } else {
        &DARK_APPLE
    };
    for row in art[..art.len() - apple_rows.len()].iter().chain(apple_rows) {
        lines.push(Line::from(row.iter().map(|&(text, ink)| Span::styled(text, style(ink))).collect::<Vec<_>>()));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_app_art_fills_the_same_box_as_the_other() {
        for art in [&DARK_APPLE, &LIGHT_APPLE] {
            for row in art.iter() {
                let width: usize = row.iter().map(|(text, _)| text.chars().count()).sum();
                assert_eq!(width, 58);
            }
        }
    }
}
