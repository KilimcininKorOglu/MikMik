use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{fg, Asset};
use crate::tui::markdown::Theme;

#[derive(Clone, Copy)]
enum Ink {
    Plain,
    Dim,
    Bold,
    Body,
    BodyOnEyes,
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
    &[("       ", Ink::Plain), ("▟▙     ▟▙", Ink::Body), ("                                        ", Ink::Plain), ("*", Ink::Dim), (" ", Ink::Plain)],
    &[("       ", Ink::Plain), ("█████████", Ink::Body), ("                         ", Ink::Plain), ("*", Ink::Bold), ("                ", Ink::Plain)],
    &[("       ", Ink::Plain), ("██▄███▄██", Ink::BodyOnEyes), ("      *                                   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("▀███████▀", Ink::Body), ("..........................................", Ink::Plain)],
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
    &[("       ", Ink::Plain), ("▟▙     ▟▙", Ink::Body), ("                          ▒▒░░▒▒      ▒ ▒▒", Ink::Plain)],
    &[("       ", Ink::Plain), ("█████████", Ink::Body), ("                            ▒▒         ▒▒ ", Ink::Plain)],
    &[("       ", Ink::Plain), ("██▄███▄██", Ink::BodyOnEyes), ("                           ░          ▒   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("▀███████▀", Ink::Body), ("..........................░..........▒....", Ink::Plain)],
];

const DARK_APPLE: [&[(&str, Ink)]; 4] = [
    &[("       ", Ink::Plain), ("▟▙     ▟▙", Ink::Body), ("                                      ", Ink::Plain), ("*", Ink::Dim), ("   ", Ink::Plain)],
    &[("       ", Ink::Plain), ("         ", Ink::BodyFill), ("                        ", Ink::Plain), ("*", Ink::Bold), ("                 ", Ink::Plain)],
    &[("       ", Ink::Plain), ("  ", Ink::BodyFill), ("▄", Ink::BodyOnEyes), ("   ", Ink::BodyFill), ("▄", Ink::BodyOnEyes), ("  ", Ink::BodyFill), ("      *                                   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("▀", Ink::Body), ("       ", Ink::BodyFill), ("▀", Ink::Body), ("..........................................", Ink::Plain)],
];
const LIGHT_APPLE: [&[(&str, Ink)]; 4] = [
    &[("       ", Ink::Plain), ("▟▙     ▟▙", Ink::Body), ("                          ▒▒░░▒▒      ▒ ▒▒", Ink::Plain)],
    &[("       ", Ink::Plain), ("         ", Ink::BodyFill), ("                            ▒▒         ▒▒ ", Ink::Plain)],
    &[("       ", Ink::Plain), ("  ", Ink::BodyFill), ("▄", Ink::BodyOnEyes), ("   ", Ink::BodyFill), ("▄", Ink::BodyOnEyes), ("  ", Ink::BodyFill), ("                           ░          ▒   ", Ink::Plain)],
    &[(".......", Ink::Plain), ("▀", Ink::Body), ("       ", Ink::BodyFill), ("▀", Ink::Body), ("..........................░..........▒....", Ink::Plain)],
];

pub(super) fn rows(theme: &str, asset: &Asset, tall: bool, apple: bool) -> Vec<Line<'static>> {
    let title = Style::default().fg(fg(asset.header.first().and_then(|run| run.fg)));
    let mut dim = Style::default().fg(fg(asset.sub_fg));
    if asset.sub_dim {
        dim = dim.add_modifier(Modifier::DIM);
    }
    let (body, eye) = Theme::for_name(theme).cat_styles();
    let style = |ink: Ink| match ink {
        Ink::Plain => Style::default(),
        Ink::Dim => dim,
        Ink::Bold => Style::default().add_modifier(Modifier::BOLD),
        Ink::Body => body,
        Ink::BodyOnEyes => eye,
        Ink::BodyFill => Style { bg: body.fg, ..Style::default() },
    };
    let version = if tall { concat!("v", env!("CLAUDE_CODE_VERSION"), " ") } else { concat!("v", env!("CLAUDE_CODE_VERSION")) };
    let mut lines = vec![Line::from(vec![Span::styled("Welcome to MikMik ", title), Span::styled(version, dim)])];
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
    fn every_welcome_art_fills_the_same_box() {
        for row in DARK_ART.iter().chain(&LIGHT_ART).chain(&DARK_APPLE).chain(&LIGHT_APPLE) {
            let width: usize = row.iter().map(|(text, _)| text.chars().count()).sum();
            assert_eq!(width, 58);
        }
    }

    #[test]
    fn every_welcome_art_ends_on_the_yellow_cat() {
        for art in [&DARK_ART[11..], &LIGHT_ART[11..], &DARK_APPLE[..], &LIGHT_APPLE[..]] {
            let ears: String = art[0].iter().filter(|(_, ink)| matches!(ink, Ink::Body)).map(|(text, _)| *text).collect();
            assert_eq!(ears, "▟▙     ▟▙");
            let eyes = art[2].iter().filter(|(_, ink)| matches!(ink, Ink::BodyOnEyes)).map(|(text, _)| text.matches('▄').count());
            assert_eq!(eyes.sum::<usize>(), 2);
        }
    }
}
