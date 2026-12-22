use std::io::IsTerminal;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

mod fence;
mod hljs;

pub fn color(r: u8, g: u8, b: u8) -> Color {
    if r == g && g == b {
        if r < 8 {
            return Color::Indexed(16);
        }
        if r > 248 {
            return Color::Indexed(231);
        }
        let step = ((r as f32 - 8.0) / 247.0 * 24.0).round() as u8;
        return Color::Indexed(232 + step);
    }
    let q = |v: u8| ((v as f32 / 255.0 * 5.0).round() as u16).min(5);
    Color::Indexed((16 + 36 * q(r) + 6 * q(g) + q(b)) as u8)
}

pub fn ansi_color(name: &str) -> Color {
    match name {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::Gray,
        "blackBright" => Color::DarkGray,
        "redBright" => Color::LightRed,
        "greenBright" => Color::LightGreen,
        "yellowBright" => Color::LightYellow,
        "blueBright" => Color::LightBlue,
        "magentaBright" => Color::LightMagenta,
        "cyanBright" => Color::LightCyan,
        "whiteBright" => Color::White,
        _ => Color::Reset,
    }
}

fn rainbow_rgb(color: &dyn Fn(u8, u8, u8) -> Color) -> [Color; 14] {
    [
        color(235, 95, 87),
        color(245, 139, 87),
        color(250, 195, 95),
        color(145, 200, 130),
        color(130, 170, 220),
        color(155, 130, 200),
        color(200, 130, 180),
        color(250, 155, 147),
        color(255, 185, 137),
        color(255, 225, 155),
        color(185, 230, 180),
        color(180, 205, 240),
        color(195, 180, 230),
        color(230, 180, 210),
    ]
}

fn rainbow_ansi() -> [Color; 14] {
    [
        ansi_color("red"),
        ansi_color("redBright"),
        ansi_color("yellow"),
        ansi_color("green"),
        ansi_color("cyan"),
        ansi_color("blue"),
        ansi_color("magenta"),
        ansi_color("redBright"),
        ansi_color("yellow"),
        ansi_color("yellowBright"),
        ansi_color("greenBright"),
        ansi_color("cyanBright"),
        ansi_color("blueBright"),
        ansi_color("magentaBright"),
    ]
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ContextPalette {
    Dark,
    Light,
    DarkAnsi,
    LightAnsi,
    DarkDaltonized,
    LightDaltonized,
}

pub const AGENT_COLORS: [&str; 8] = ["red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan"];

#[derive(Debug, Clone, Copy)]
pub struct Tokens {
    pub agents: [Color; 8],
    pub system_spinner: Color,
    pub system_spinner_shimmer: Color,
    pub inactive_shimmer: Color,
    pub user_bg_hover: Color,
    pub effort_ultra: Color,
    pub brief_you: Color,
    pub brief_claude: Color,
    pub fade: [Option<(u8, u8, u8)>; 3],
    pub auto_accept_shimmer: Color,
    pub skill: Color,
    pub permission_shimmer: Color,
    pub ide: Color,
    pub prompt_border_shimmer: Color,
    pub inverse_text: Color,
    pub remember: Color,
    pub background: Color,
    pub merged: Color,
    pub warning_shimmer: Color,
    pub professional_blue: Color,
    pub chrome_yellow: Color,
    pub composer_sidebar_bg: Color,
    pub selection_bg: Color,
    pub bash_message_bg: Color,
    pub memory_bg: Color,
    pub rate_limit_fill: Color,
    pub rate_limit_empty: Color,
    pub fast_mode: Color,
    pub fast_mode_shimmer: Color,
    pub truecolor: bool,
}

const FADE_KEYS: [&str; 3] = ["inactive", "inactiveShimmer", "warning"];

fn rgb_of(value: &str) -> Option<(u8, u8, u8)> {
    let start = value.find("rgb(")?;
    let inner = &value[start + 4..];
    let inner = &inner[..inner.find(')')?];
    let mut channels = inner.split(',').map(|part| {
        let part = part.trim();
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())).then(|| part.parse::<u32>().ok()).flatten()
    });
    let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
    if channels.next().is_some() {
        return None;
    }
    let clamp = |channel: u32| channel.min(255) as u8;
    Some((clamp(r), clamp(g), clamp(b)))
}

impl Tokens {
    fn of(base: &str, truecolor: bool) -> Tokens {
        let token = |key: &str| {
            crate::theme_custom::preset(base, key)
                .and_then(|value| crate::theme_custom::color_of(value, truecolor))
                .unwrap_or(Color::Reset)
        };
        Tokens {
            agents: AGENT_COLORS.map(|name| token(&format!("{name}_FOR_SUBAGENTS_ONLY"))),
            system_spinner: token("claudeBlue_FOR_SYSTEM_SPINNER"),
            system_spinner_shimmer: token("claudeBlueShimmer_FOR_SYSTEM_SPINNER"),
            inactive_shimmer: token("inactiveShimmer"),
            user_bg_hover: token("userMessageBackgroundHover"),
            effort_ultra: token("effortUltra"),
            brief_you: token("briefLabelYou"),
            brief_claude: token("briefLabelClaude"),
            fade: FADE_KEYS.map(|key| crate::theme_custom::preset(base, key).and_then(rgb_of)),
            auto_accept_shimmer: token("autoAcceptShimmer"),
            skill: token("skill"),
            permission_shimmer: token("permissionShimmer"),
            ide: token("ide"),
            prompt_border_shimmer: token("promptBorderShimmer"),
            inverse_text: token("inverseText"),
            remember: token("remember"),
            background: token("background"),
            merged: token("merged"),
            warning_shimmer: token("warningShimmer"),
            professional_blue: token("professionalBlue"),
            chrome_yellow: token("chromeYellow"),
            composer_sidebar_bg: token("composerSidebarBackground"),
            selection_bg: token("selectionBg"),
            bash_message_bg: token("bashMessageBackgroundColor"),
            memory_bg: token("memoryBackgroundColor"),
            rate_limit_fill: token("rate_limit_fill"),
            rate_limit_empty: token("rate_limit_empty"),
            fast_mode: token("fastMode"),
            fast_mode_shimmer: token("fastModeShimmer"),
            truecolor,
        }
    }

    pub(crate) fn set_raw(&mut self, key: &str, value: &str) {
        if let Some(index) = FADE_KEYS.iter().position(|candidate| *candidate == key) {
            self.fade[index] = rgb_of(value);
        }
    }

    pub fn rgb(&self, (r, g, b): (u8, u8, u8)) -> Color {
        if self.truecolor { Color::Rgb(r, g, b) } else { color(r, g, b) }
    }

    pub(crate) fn set(&mut self, key: &str, color: Color) -> bool {
        let slot = match key {
            "claudeBlue_FOR_SYSTEM_SPINNER" => &mut self.system_spinner,
            "claudeBlueShimmer_FOR_SYSTEM_SPINNER" => &mut self.system_spinner_shimmer,
            "inactiveShimmer" => &mut self.inactive_shimmer,
            "userMessageBackgroundHover" => &mut self.user_bg_hover,
            "effortUltra" => &mut self.effort_ultra,
            "briefLabelYou" => &mut self.brief_you,
            "briefLabelClaude" => &mut self.brief_claude,
            "autoAcceptShimmer" => &mut self.auto_accept_shimmer,
            "skill" => &mut self.skill,
            "permissionShimmer" => &mut self.permission_shimmer,
            "ide" => &mut self.ide,
            "promptBorderShimmer" => &mut self.prompt_border_shimmer,
            "inverseText" => &mut self.inverse_text,
            "remember" => &mut self.remember,
            "background" => &mut self.background,
            "merged" => &mut self.merged,
            "warningShimmer" => &mut self.warning_shimmer,
            "professionalBlue" => &mut self.professional_blue,
            "chromeYellow" => &mut self.chrome_yellow,
            "composerSidebarBackground" => &mut self.composer_sidebar_bg,
            "selectionBg" => &mut self.selection_bg,
            "bashMessageBackgroundColor" => &mut self.bash_message_bg,
            "memoryBackgroundColor" => &mut self.memory_bg,
            "rate_limit_fill" => &mut self.rate_limit_fill,
            "rate_limit_empty" => &mut self.rate_limit_empty,
            "fastMode" => &mut self.fast_mode,
            "fastModeShimmer" => &mut self.fast_mode_shimmer,
            other => {
                let Some(index) = other
                    .strip_suffix("_FOR_SUBAGENTS_ONLY")
                    .and_then(|name| AGENT_COLORS.iter().position(|candidate| *candidate == name))
                else {
                    return false;
                };
                &mut self.agents[index]
            }
        };
        *slot = color;
        true
    }
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub(super) context_palette: ContextPalette,
    pub tokens: Tokens,
    pub rainbow: [Color; 14],
    pub accent: Color,
    pub suggestion: Color,
    pub shimmer: Color,
    pub text: Color,
    pub body: Color,
    pub dim: Color,
    pub dim_mod: Modifier,
    pub code: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    pub border: Color,
    pub mode: Color,
    pub user: Color,
    pub user_bg: Color,
    pub logo_bg: Color,
    pub logo_fg: Color,
    pub subtle: Color,
    pub bg: Color,
    pub diff_added_fg: Color,
    pub diff_added_bg: Color,
    pub diff_added_word_bg: Color,
    pub diff_removed_fg: Color,
    pub diff_removed_bg: Color,
    pub diff_removed_word_bg: Color,
    pub diff_added_dimmed_bg: Option<Color>,
    pub diff_removed_dimmed_bg: Option<Color>,
    pub diff_plain: bool,
    pub mode_auto: Color,
    pub mode_accept: Color,
    pub mode_plan: Color,
    pub mode_dont_ask: Color,
    pub light: bool,
    pub strikethrough: bool,
}

impl Default for Theme {
    fn default() -> Self {
        Theme::for_name("dark")
    }
}

impl Theme {
    pub fn rainbow_letter(&self, index: usize, shimmer: bool) -> Color {
        self.rainbow[index % 7 + if shimmer { 7 } else { 0 }]
    }

    pub fn agent_color(&self, name: &str) -> Option<Color> {
        AGENT_COLORS.iter().position(|candidate| *candidate == name).map(|index| self.tokens.agents[index])
    }

    pub fn dim_style(&self) -> Style {
        Style::default().fg(self.dim).add_modifier(self.dim_mod)
    }

    /// One row of the cat logo: nine cells, from the glyphs `selection` treats as logo.
    pub fn mikmik_logo_plain(row: usize) -> &'static str {
        match row {
            0 => " \u{259f}\u{2599}\u{2584}\u{2584}\u{2584}\u{259f}\u{2599} ",
            1 => " \u{2588}\u{2584}\u{2588}\u{2588}\u{2588}\u{2584}\u{2588} ",
            2 => " \u{259d}\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}\u{2598} ",
            _ => "         ",
        }
    }

    /// The styles of the cat's body and of its eye cells, whose upper half is the eye.
    pub fn cat_styles(&self) -> (Style, Style) {
        let body = Style::default().fg(self.tokens.rgb((234, 179, 8)));
        (body, body.bg(self.tokens.rgb((20, 19, 18))))
    }

    pub fn mikmik_logo_row(&self, row: usize) -> Vec<Span<'static>> {
        let (body, eye) = self.cat_styles();
        match row {
            1 => vec![
                Span::styled(" \u{2588}", body),
                Span::styled("\u{2584}", eye),
                Span::styled("\u{2588}\u{2588}\u{2588}", body),
                Span::styled("\u{2584}", eye),
                Span::styled("\u{2588} ", body),
            ],
            _ => vec![Span::styled(Self::mikmik_logo_plain(row), body)],
        }
    }

    pub fn for_name(name: &str) -> Theme {
        Self::for_name_with_color_level(name, Self::color_level())
    }

    fn color_level() -> u8 {
        // Hosted sessions force truecolor independently of the attaching terminal.
        if crate::bg_rv::background_session() {
            2
        } else {
            crate::daemon_client::claude_color_level(std::io::stdout().is_terminal())
        }
    }

    pub fn custom(base: &str, overrides: &[(String, String)]) -> Theme {
        Self::custom_with_color_level(base, overrides, Self::color_level())
    }

    fn custom_with_color_level(base: &str, overrides: &[(String, String)], color_level: u8) -> Theme {
        let mut theme = Self::for_name_with_color_level(base, color_level);
        crate::theme_custom::apply(&mut theme, overrides, color_level >= 3);
        theme
    }

    pub fn color_value(value: &str) -> Option<Color> {
        crate::theme_custom::color_of(value, Self::color_level() >= 3)
    }

    pub(super) fn for_name_with_color_level(name: &str, color_level: u8) -> Theme {
        // `custom:<slug>` draws with the theme's base under its overrides; a
        // slug no theme has draws dark (`system_theme::resolve`).
        if let Some(custom) = crate::theme_custom::for_setting(name) {
            return Self::custom_with_color_level(custom.base, &custom.overrides, color_level);
        }
        let truecolor = color_level >= 3;
        let level1_dim = color_level == 1;
        let color = |r, g, b| {
            if truecolor { Color::Rgb(r, g, b) } else { self::color(r, g, b) }
        };
        let diff = |r, g, b| if truecolor { Color::Rgb(r, g, b) } else { Color::Indexed(diff_256(r, g, b)) };
        let strikethrough = color_level > 0 && strikethrough_terminal(&|key: &str| crate::runtime_env::var(key).ok());
        let base = crate::system_theme::resolve(name);
        let tokens = Tokens::of(base, truecolor);
        match base {
            "light" => Theme {
                context_palette: ContextPalette::Light,
                tokens,
                rainbow: rainbow_rgb(&color),
                accent: color(215, 119, 87),
                suggestion: color(87, 105, 247),
                shimmer: color(245, 149, 117),
                text: color(0, 0, 0),
                body: Color::Reset,
                dim: color(102, 102, 102),
                dim_mod: if level1_dim { Modifier::DIM } else { Modifier::empty() },
                code: color(87, 105, 247),
                success: color(44, 122, 57),
                error: color(171, 43, 63),
                warning: color(150, 108, 30),
                border: color(138, 138, 138),
                mode: color(255, 0, 135),
                user: color(0, 0, 0),
                user_bg: if color_level >= 3 { Color::Rgb(240, 240, 240) } else { color(240, 240, 240) },
                logo_bg: color(0, 0, 0),
                logo_fg: color(215, 119, 87),
                subtle: color(175, 175, 175),
                bg: Color::Reset,
                diff_added_fg: diff(36, 138, 61),
                diff_added_bg: diff(220, 255, 220),
                diff_added_word_bg: diff(178, 255, 178),
                diff_removed_fg: diff(207, 34, 46),
                diff_removed_bg: diff(255, 220, 220),
                diff_removed_word_bg: diff(255, 199, 199),
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: false,
                mode_auto: color(150, 108, 30),
                mode_accept: color(135, 0, 255),
                mode_plan: color(0, 102, 102),
                mode_dont_ask: color(171, 43, 63),
                light: true,
                strikethrough,
            },
            "light-ansi" => Theme {
                context_palette: ContextPalette::LightAnsi,
                tokens,
                rainbow: rainbow_ansi(),
                accent: ansi_color("redBright"),
                suggestion: ansi_color("blue"),
                shimmer: ansi_color("yellowBright"),
                text: ansi_color("black"),
                body: Color::Reset,
                dim: ansi_color("blackBright"),
                dim_mod: if level1_dim { Modifier::DIM } else { Modifier::empty() },
                code: ansi_color("blue"),
                success: ansi_color("green"),
                error: ansi_color("red"),
                warning: ansi_color("yellow"),
                border: ansi_color("white"),
                mode: ansi_color("magenta"),
                user: ansi_color("black"),
                user_bg: ansi_color("white"),
                logo_bg: ansi_color("black"),
                logo_fg: ansi_color("redBright"),
                subtle: ansi_color("blackBright"),
                bg: Color::Reset,
                diff_added_fg: ansi_color("greenBright"),
                diff_added_bg: Color::Reset,
                diff_added_word_bg: Color::Reset,
                diff_removed_fg: ansi_color("redBright"),
                diff_removed_bg: Color::Reset,
                diff_removed_word_bg: Color::Reset,
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: true,
                mode_auto: ansi_color("yellow"),
                mode_accept: ansi_color("magenta"),
                mode_plan: ansi_color("cyan"),
                mode_dont_ask: ansi_color("red"),
                light: true,
                strikethrough,
            },
            "dark-ansi" => Theme {
                context_palette: ContextPalette::DarkAnsi,
                tokens,
                rainbow: rainbow_ansi(),
                accent: ansi_color("redBright"),
                suggestion: ansi_color("blueBright"),
                shimmer: ansi_color("yellowBright"),
                text: ansi_color("whiteBright"),
                body: Color::Reset,
                dim: ansi_color("white"),
                dim_mod: Modifier::DIM,
                code: ansi_color("blueBright"),
                success: ansi_color("greenBright"),
                error: ansi_color("redBright"),
                warning: ansi_color("yellowBright"),
                border: ansi_color("white"),
                mode: ansi_color("magentaBright"),
                user: ansi_color("whiteBright"),
                user_bg: ansi_color("blackBright"),
                logo_bg: ansi_color("black"),
                logo_fg: ansi_color("redBright"),
                subtle: ansi_color("white"),
                bg: Color::Reset,
                diff_added_fg: ansi_color("greenBright"),
                diff_added_bg: Color::Reset,
                diff_added_word_bg: Color::Reset,
                diff_removed_fg: ansi_color("redBright"),
                diff_removed_bg: Color::Reset,
                diff_removed_word_bg: Color::Reset,
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: true,
                mode_auto: ansi_color("yellowBright"),
                mode_accept: ansi_color("magentaBright"),
                mode_plan: ansi_color("cyanBright"),
                mode_dont_ask: ansi_color("redBright"),
                light: false,
                strikethrough,
            },
            "light-daltonized" => Theme {
                context_palette: ContextPalette::LightDaltonized,
                tokens,
                rainbow: rainbow_rgb(&color),
                accent: color(255, 153, 51),
                suggestion: color(51, 102, 255),
                shimmer: color(255, 183, 101),
                text: color(0, 0, 0),
                body: Color::Reset,
                dim: color(102, 102, 102),
                dim_mod: if level1_dim { Modifier::DIM } else { Modifier::empty() },
                code: color(51, 102, 255),
                success: color(0, 102, 153),
                error: color(204, 0, 0),
                warning: color(255, 153, 0),
                border: color(138, 138, 138),
                mode: color(0, 102, 204),
                user: color(0, 0, 0),
                user_bg: if color_level >= 3 { Color::Rgb(220, 220, 220) } else { color(220, 220, 220) },
                logo_bg: color(0, 0, 0),
                logo_fg: color(215, 119, 87),
                subtle: color(175, 175, 175),
                bg: Color::Reset,
                diff_added_fg: diff(36, 87, 138),
                diff_added_bg: diff(219, 237, 255),
                diff_added_word_bg: diff(179, 217, 255),
                diff_removed_fg: diff(207, 34, 46),
                diff_removed_bg: diff(255, 220, 220),
                diff_removed_word_bg: diff(255, 199, 199),
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: false,
                mode_auto: color(255, 153, 0),
                mode_accept: color(135, 0, 255),
                mode_plan: color(51, 102, 102),
                mode_dont_ask: color(204, 0, 0),
                light: true,
                strikethrough,
            },
            "dark-daltonized" => Theme {
                context_palette: ContextPalette::DarkDaltonized,
                tokens,
                rainbow: rainbow_rgb(&color),
                accent: color(255, 153, 51),
                suggestion: color(153, 204, 255),
                shimmer: color(255, 183, 101),
                text: color(255, 255, 255),
                body: Color::Reset,
                dim: color(153, 153, 153),
                dim_mod: if level1_dim { Modifier::DIM } else { Modifier::empty() },
                code: color(153, 204, 255),
                success: color(51, 153, 255),
                error: color(255, 102, 102),
                warning: color(255, 204, 0),
                border: color(136, 136, 136),
                mode: color(51, 153, 255),
                user: color(255, 255, 255),
                user_bg: if color_level >= 3 { Color::Rgb(55, 55, 55) } else { color(55, 55, 55) },
                logo_bg: color(0, 0, 0),
                logo_fg: color(215, 119, 87),
                subtle: color(80, 80, 80),
                bg: Color::Reset,
                diff_added_fg: diff(81, 160, 200),
                diff_added_bg: if truecolor { Color::Rgb(0, 27, 41) } else { Color::Indexed(17) },
                diff_added_word_bg: if truecolor { Color::Rgb(0, 48, 71) } else { Color::Indexed(24) },
                diff_removed_fg: diff(220, 90, 90),
                diff_removed_bg: diff(61, 1, 0),
                diff_removed_word_bg: diff(92, 2, 0),
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: false,
                mode_auto: color(255, 204, 0),
                mode_accept: color(175, 135, 255),
                mode_plan: color(102, 153, 153),
                mode_dont_ask: color(255, 102, 102),
                light: false,
                strikethrough,
            },
            _ => Theme {
                context_palette: ContextPalette::Dark,
                tokens,
                rainbow: rainbow_rgb(&color),
                accent: color(215, 119, 87),
                suggestion: color(177, 185, 249),
                shimmer: color(235, 159, 127),
                text: color(255, 255, 255),
                body: Color::Reset,
                dim: color(153, 153, 153),
                dim_mod: if level1_dim { Modifier::DIM } else { Modifier::empty() },
                code: color(177, 185, 249),
                success: color(78, 186, 101),
                error: color(255, 107, 128),
                warning: color(255, 193, 7),
                border: color(136, 136, 136),
                mode: color(253, 93, 177),
                user: color(255, 255, 255),
                user_bg: if color_level >= 3 { Color::Rgb(55, 55, 55) } else { color(55, 55, 55) },
                logo_bg: if color_level >= 3 { Color::Rgb(0, 0, 0) } else { color(0, 0, 0) },
                logo_fg: if color_level >= 3 { Color::Rgb(215, 119, 87) } else { color(215, 119, 87) },
                subtle: color(80, 80, 80),
                bg: Color::Reset,
                diff_added_fg: diff(80, 200, 80),
                diff_added_bg: if truecolor { Color::Rgb(2, 40, 0) } else { Color::Indexed(22) },
                diff_added_word_bg: if truecolor { Color::Rgb(4, 71, 0) } else { Color::Indexed(28) },
                diff_removed_fg: diff(220, 90, 90),
                diff_removed_bg: diff(61, 1, 0),
                diff_removed_word_bg: diff(92, 2, 0),
                diff_added_dimmed_bg: None,
                diff_removed_dimmed_bg: None,
                diff_plain: false,
                mode_auto: color(255, 193, 7),
                mode_accept: color(175, 135, 255),
                mode_plan: color(72, 150, 140),
                mode_dont_ask: color(255, 107, 128),
                light: false,
                strikethrough,
            },
        }
    }
}

pub(super) struct Fence<'a> {
    pub info: &'a str,
    pub code: &'a [&'a str],
    pub closed: bool,
    pub lead: &'a [&'a str],
}

pub fn render(text: &str, theme: &Theme, syntax: bool) -> Vec<(Line<'static>, bool)> {
    render_with_fences(text, theme, syntax, &mut |_| None)
}

pub(super) fn render_with_fences(text: &str, theme: &Theme, syntax: bool, drawn: &mut dyn FnMut(&Fence<'_>) -> Option<Vec<Line<'static>>>) -> Vec<(Line<'static>, bool)> {
    let src: Vec<&str> = text.lines().collect();
    let mut lines: Vec<(Line<'static>, bool)> = Vec::new();
    walk(&src, theme, syntax, drawn, &mut Walk::start(), &mut lines, &mut |_, _, _| {});
    lines.into_iter().map(|(line, prose)| (expand_tabs(line), prose)).collect()
}

#[derive(Clone)]
struct Walk {
    prev_blank: bool,
    gap: bool,
    lists: Vec<ListLevel>,
    fences: fence::Fences,
    before: Option<bool>,
}

impl Walk {
    fn start() -> Walk {
        Walk { prev_blank: true, gap: false, lists: Vec::new(), fences: fence::Fences::for_terminal(), before: None }
    }

    fn holds(&self) -> bool {
        self.lists.iter().any(|level| level.ordered && level.depth == 3 && level.first >= 1)
    }

    fn leave_lists(&mut self, indent: usize, lazy: bool) {
        if lazy {
            return;
        }
        while self.lists.last().is_some_and(|level| indent < level.content) {
            self.lists.pop();
        }
    }

    fn open_item(&mut self, item: &Item<'_>, after: &[&str]) -> (usize, usize, String) {
        let mut place = None;
        while let Some(top) = self.lists.last() {
            if item.indent >= top.content {
                break;
            }
            let parent = self.lists.len().checked_sub(2).map(|index| self.lists[index].content);
            if parent.is_none_or(|content| item.indent >= content) {
                let top = self.lists.pop().expect("an open list item");
                if top.kind == item.kind {
                    let marker = top.marker(top.next);
                    let cell = bun_width::width(&marker) + 1;
                    let indent = top.indent;
                    self.lists.push(ListLevel { content: item.content, cell, next: top.next + 1, ..top });
                    return (indent, cell, marker);
                }
                place = Some((top.indent, top.depth));
                break;
            }
            self.lists.pop();
        }
        let (indent, depth) = place.unwrap_or_else(|| {
            self.lists.last().map_or((0, 1), |top| ((top.indent + top.cell).min(LIST_INDENT_CAP), top.depth + 1))
        });
        let ordered = item.number.is_some();
        let first = item.number.unwrap_or(1);
        let parent = self.lists.last().map_or(0, |level| level.content);
        let roman = ordered && depth == 3 && first >= 1 && first.saturating_add(list_len(item, after, parent) - 1) <= 3999;
        let mut level = ListLevel { kind: item.kind, ordered, content: item.content, indent, cell: 0, depth, first, next: first + 1, roman };
        let marker = level.marker(first);
        level.cell = bun_width::width(&marker) + 1;
        let cell = level.cell;
        self.lists.push(level);
        (indent, cell, marker)
    }
}

const LIST_INDENT_CAP: usize = 32;
const LIST_ROOM_MARGIN: i64 = 10;
const LIST_MIN_CELL: i64 = 2;

#[derive(Clone)]
struct ListLevel {
    kind: char,
    ordered: bool,
    content: usize,
    indent: usize,
    cell: usize,
    depth: usize,
    first: u64,
    next: u64,
    roman: bool,
}

impl ListLevel {
    fn marker(&self, number: u64) -> String {
        if !self.ordered {
            return "-".to_string();
        }
        let shown = match self.depth {
            2 if self.first >= 1 => letters(number),
            3 if self.roman => roman(number),
            _ => number.to_string(),
        };
        format!("{shown}.")
    }
}

fn letters(mut number: u64) -> String {
    let mut out = Vec::new();
    while number > 0 {
        number -= 1;
        out.push(b'a' + (number % 26) as u8);
        number /= 26;
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII letters")
}

fn roman(mut number: u64) -> String {
    const NUMERALS: [(u64, &str); 13] = [
        (1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"), (50, "l"),
        (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i"),
    ];
    let mut out = String::new();
    for (value, numeral) in NUMERALS {
        while number >= value {
            out.push_str(numeral);
            number -= value;
        }
    }
    out
}

fn list_len(item: &Item<'_>, after: &[&str], parent: usize) -> u64 {
    let (mut count, mut content, mut prev_blank) = (1, item.content, false);
    for line in after {
        if line.trim().is_empty() {
            prev_blank = true;
            continue;
        }
        match list_item(line) {
            Some(next) if next.indent >= content => {}
            Some(next) if next.indent >= parent && next.kind == item.kind => {
                count += 1;
                content = next.content;
            }
            Some(_) => break,
            None if leading_spaces(line) >= content || (!prev_blank && !interrupts(line)) => {}
            None => break,
        }
        prev_blank = false;
    }
    count
}

pub(super) struct Progress {
    consumed: usize,
    rows: Vec<(Line<'static>, bool)>,
    walk: Walk,
}

impl Progress {
    pub(super) fn new() -> Progress {
        Progress { consumed: 0, rows: Vec::new(), walk: Walk::start() }
    }

    pub(super) fn consumed(&self) -> usize {
        self.consumed
    }

    pub(super) fn rows(&self) -> &[(Line<'static>, bool)] {
        &self.rows
    }
}

pub(super) fn render_streaming(text: &str, theme: &Theme, syntax: bool, progress: &mut Progress) -> Vec<(Line<'static>, bool)> {
    let tail = &text[progress.consumed..];
    let src: Vec<&str> = tail.lines().collect();
    let mut walk_state = progress.walk.clone();
    walk_state.before = progress.rows.last().map(|(_, prose)| *prose);
    let mut rows: Vec<(Line<'static>, bool)> = Vec::new();
    let mut settled: Option<(usize, usize, Walk)> = None;
    walk(&src, theme, syntax, &mut |_| None, &mut walk_state, &mut rows, &mut |line, drawn, at| {
        if line > 0 {
            settled = Some((line, drawn, at.clone()));
        }
    });
    if let Some((line, drawn, at)) = settled {
        let rest = rows.split_off(drawn);
        progress.rows.extend(rows.into_iter().map(|(line, prose)| (expand_tabs(line), prose)));
        progress.consumed += tail.split_inclusive('\n').take(line).map(str::len).sum::<usize>();
        progress.walk = at;
        rows = rest;
    }
    rows.into_iter().map(|(line, prose)| (expand_tabs(line), prose)).collect()
}

fn walk(
    src: &[&str],
    theme: &Theme,
    syntax: bool,
    drawn: &mut dyn FnMut(&Fence<'_>) -> Option<Vec<Line<'static>>>,
    state: &mut Walk,
    lines: &mut Vec<(Line<'static>, bool)>,
    settled: &mut dyn FnMut(usize, usize, &Walk),
) {
    let mut i = 0;
    let mut columns = None;
    let mut room = None;
    while i < src.len() {
        if !state.holds() {
            settled(i, lines.len(), state);
        }
        let raw = src[i];
        if raw.trim().is_empty() {
            if !state.prev_blank {
                lines.push((Line::from(""), true));
                state.prev_blank = true;
            }
            i += 1;
            continue;
        }
        // A heading's `x+x` and a table's margin: whatever follows stands
        // one blank row below it.
        if std::mem::take(&mut state.gap) && !state.prev_blank {
            lines.push((Line::from(""), true));
            state.prev_blank = true;
        }
        let indent = leading_spaces(raw);
        let trimmed = raw.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            state.leave_lists(indent, false);
            let lang = lang.trim();
            i += 1;
            let start = i;
            while i < src.len() && !src[i].trim_start().starts_with("```") {
                i += 1;
            }
            let closed = i < src.len();
            let fence = Fence { info: lang, code: &src[start..i], closed, lead: &src[..start - 1] };
            if let Some(rows) = drawn(&fence) {
                lines.extend(rows.into_iter().map(|row| (row, false)));
            } else if lang.is_empty() {
                // No language reads as inline code (`ci("permission")` on
                // each run of non-space).
                let code = Style::default().fg(theme.code);
                lines.extend(src[start..i].iter().map(|line| (Line::from(styled_words(line, code)), false)));
            } else if closed {
                let rows = state.fences.rows(lang, &src[start..i], syntax, theme.light);
                lines.extend(rows.into_iter().map(|row| (row, false)));
            } else {
                let rows = state.fences.open_rows(lang, &src[start..i], syntax, theme.light);
                lines.extend(rows.into_iter().map(|row| (row, false)));
            }
            i += 1;
            state.prev_blank = false;
            continue;
        }
        if let Some((level, content)) = heading(raw) {
            state.leave_lists(indent, false);
            let mut emphasis = Modifier::BOLD;
            if level == 1 {
                emphasis |= Modifier::ITALIC | Modifier::UNDERLINED;
            }
            let spans: Vec<Span<'static>> = inline_spans(content, theme)
                .into_iter()
                .map(|span| {
                    let style = span.style.add_modifier(emphasis);
                    Span::styled(span.content, style)
                })
                .collect();
            lines.push((Line::from(spans), true));
            state.prev_blank = false;
            state.gap = true;
            i += 1;
            continue;
        }
        let item = list_item(raw);
        let parent = state.lists.iter().rev().find(|level| level.content <= indent);
        let table_indent = item.as_ref().map_or_else(|| parent.map_or(0, |level| level.content), |item| item.content);
        let header = item.as_ref().map_or(&raw[parent.map_or(0, |level| level.content)..], |item| item.text);
        if !is_quote(header) && src.get(i + 1).is_some_and(|rule| leading_spaces(rule) >= table_indent && table_start(header, &rule[table_indent..])) {
            let width = *columns.get_or_insert_with(self::columns);
            let (left, marker) = if let Some(item) = &item {
                let (left, cell, marker) = state.open_item(item, &src[i + 1..]);
                let (left, cell) = list_cells(left, cell, list_room(width));
                (left + cell, Some(format!("{}{marker} ", " ".repeat(left))))
            } else {
                state.leave_lists(indent, false);
                if !state.prev_blank && (!lines.is_empty() || state.before.is_some()) {
                    lines.push((Line::from(""), true));
                }
                (state.lists.last().map_or(0, |level| {
                    let (left, cell) = list_cells(level.indent, level.cell, list_room(width));
                    left + cell
                }), None)
            };
            let (table, used) = render_table(&src[i..], header, table_indent, theme, width.saturating_sub(left));
            let mut first = marker;
            lines.extend(table.into_iter().map(|mut row| {
                if left > 0 {
                    row.spans.insert(0, Span::styled(first.take().unwrap_or_else(|| " ".repeat(left)), Style::default().fg(theme.body)));
                }
                (row, false)
            }));
            state.prev_blank = false;
            state.gap = true;
            i += used;
            continue;
        }
        if let Some(item) = item {
            let (row_indent, cell, marker) = state.open_item(&item, &src[i + 1..]);
            let room = *room.get_or_insert_with(|| list_room(*columns.get_or_insert_with(self::columns)));
            let (row_indent, cell) = list_cells(row_indent, cell, room);
            let pad = cell.saturating_sub(bun_width::width(&marker));
            let mut spans = vec![Span::styled(format!("{}{marker}{}", " ".repeat(row_indent), " ".repeat(pad)), Style::default().fg(theme.body))];
            // A task item's box (`[x] `/`[ ] `) leads its text.
            let (task, text) = task_box(item.text);
            if let Some(checked) = task {
                let shown = if checked { "[x]" } else { "[ ]" };
                let shown = if text.is_empty() { shown.to_string() } else { format!("{shown} ") };
                spans.push(Span::styled(shown, Style::default().fg(theme.body)));
            }
            spans.extend(inline_spans(text, theme));
            lines.push((Line::from(spans), true));
            state.prev_blank = false;
            i += 1;
            continue;
        }
        if let Some(content) = trimmed.strip_prefix('>') {
            state.leave_lists(indent, false);
            let mut depth = 1usize;
            let mut content = content;
            loop {
                let trimmed = content.strip_prefix(' ').unwrap_or(content);
                match trimmed.strip_prefix('>') {
                    Some(next) => {
                        depth += 1;
                        content = next;
                    }
                    None => {
                        content = trimmed;
                        break;
                    }
                }
            }
            let mut spans = vec![
                Span::styled("▎", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(" "),
            ];
            for _ in 1..depth {
                spans.push(Span::styled(
                    "▎",
                    Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC),
                ));
                spans.push(Span::styled(" ", Style::default().add_modifier(Modifier::ITALIC)));
            }
            for span in inline_spans(content, theme) {
                let style = span.style.add_modifier(Modifier::ITALIC);
                spans.push(Span::styled(span.content.into_owned(), style));
            }
            if !state.prev_blank && lines.last().map(|(_, prose)| *prose).or(state.before).is_some_and(|prose| !prose) {
                lines.push((Line::from(""), true));
            }
            lines.push((Line::from(spans), true));
            state.prev_blank = false;
            i += 1;
            continue;
        }
        state.leave_lists(indent, !state.prev_blank);
        match state.lists.last() {
            Some(level) => {
                let room = *room.get_or_insert_with(|| list_room(*columns.get_or_insert_with(self::columns)));
                let (row_indent, cell) = list_cells(level.indent, level.cell, room);
                let mut spans = vec![Span::raw(" ".repeat(row_indent + cell))];
                spans.extend(inline_spans(trimmed, theme));
                lines.push((Line::from(spans), true));
            }
            None => lines.push((Line::from(inline_spans(raw, theme)), true)),
        }
        state.prev_blank = false;
        i += 1;
    }
}

pub(super) fn fence_rows(info: &str, code: &[&str], theme: &Theme, syntax: bool) -> Vec<Line<'static>> {
    let rows = if info.is_empty() {
        let style = Style::default().fg(theme.code);
        code.iter().map(|line| Line::from(styled_words(line, style))).collect()
    } else {
        fence::Fences::for_terminal().rows(info, code, syntax, theme.light)
    };
    rows.into_iter().map(expand_tabs).collect()
}

const TAB_WIDTH: usize = 8;

fn expand_tabs(line: Line<'static>) -> Line<'static> {
    if !line.spans.iter().any(|span| span.content.contains('\t')) {
        return line;
    }
    let mut column = 0;
    let spans = line
        .spans
        .into_iter()
        .map(|span| {
            if !span.content.contains('\t') {
                column += bun_width::width(&span.content);
                return span;
            }
            let mut text = String::with_capacity(span.content.len() + TAB_WIDTH);
            for part in span.content.split_inclusive('\t') {
                let head = part.strip_suffix('\t');
                text.push_str(head.unwrap_or(part));
                column += bun_width::width(head.unwrap_or(part));
                if head.is_some() {
                    let pad = TAB_WIDTH - column % TAB_WIDTH;
                    text.extend(std::iter::repeat_n(' ', pad));
                    column += pad;
                }
            }
            Span::styled(text, span.style)
        })
        .collect();
    Line { spans, ..line }
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let indent = leading_spaces(line);
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &rest[hashes..];
    if after.chars().next().is_some_and(|ch| !ch.is_whitespace()) {
        return None;
    }
    let text = after.trim();
    let open = text.trim_end_matches('#');
    let text = if open.len() < text.len() && (open.is_empty() || open.ends_with(' ')) { open.trim() } else { text };
    Some((hashes, text))
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|byte| *byte == b' ').count()
}

fn is_quote(line: &str) -> bool {
    let indent = leading_spaces(line);
    indent <= 3 && line.as_bytes().get(indent) == Some(&b'>')
}

fn interrupts(line: &str) -> bool {
    heading(line).is_some() || line.trim_start().starts_with("```") || is_quote(line)
}

struct Item<'a> {
    indent: usize,
    kind: char,
    number: Option<u64>,
    content: usize,
    text: &'a str,
}

fn list_item(line: &str) -> Option<Item<'_>> {
    let indent = leading_spaces(line);
    let rest = &line[indent..];
    let (kind, number, marker) = match *rest.as_bytes().first()? {
        bullet @ (b'-' | b'*' | b'+') => (bullet as char, None, 1),
        _ => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            let delimiter = *rest.as_bytes().get(digits).filter(|byte| matches!(byte, b'.' | b')'))?;
            if !(1..=9).contains(&digits) {
                return None;
            }
            (delimiter as char, Some(rest[..digits].parse().ok()?), digits + 1)
        }
    };
    let after = &rest[marker..];
    let spaces = leading_spaces(after);
    if spaces == 0 {
        return None;
    }
    // Past four spaces the content starts one column after the marker.
    let gap = if spaces > 4 { 1 } else { spaces };
    Some(Item { indent, kind, number, content: indent + marker + gap, text: &after[spaces..] })
}

fn list_room(columns: usize) -> i64 {
    let cap = crate::config::max_prose_width().map_or(i64::MAX, |width| width as i64);
    (columns as i64 - TABLE_GUTTER as i64).min(cap) - LIST_ROOM_MARGIN
}

fn list_cells(indent: usize, cell: usize, room: i64) -> (usize, usize) {
    let row = (indent as i64).min(room - LIST_MIN_CELL).max(0);
    let cell = (cell as i64).min(room - row).max(LIST_MIN_CELL);
    (row as usize, cell as usize)
}

fn task_box(text: &str) -> (Option<bool>, &str) {
    let bytes = text.as_bytes();
    if bytes.len() >= 4 && bytes[0] == b'[' && bytes[2] == b']' && bytes[3] == b' ' && matches!(bytes[1], b' ' | b'x' | b'X') {
        return (Some(bytes[1] != b' '), text[3..].trim_start_matches(' '));
    }
    (None, text)
}

fn table_start(header: &str, rule: &str) -> bool {
    is_table_rule(rule) && table_cells(header).len() == table_cells(rule).len()
}

fn is_table_rule(line: &str) -> bool {
    let bytes = line.as_bytes();
    let lead = bytes.iter().take_while(|byte| matches!(byte, b'-' | b' ')).count();
    if !matches!(bytes.get(lead), Some(b':' | b'|')) {
        return false;
    }
    let spaces = |mut at: usize| {
        while bytes.get(at) == Some(&b' ') {
            at += 1;
        }
        at
    };
    let cell = |mut at: usize| {
        if bytes.get(at) == Some(&b':') {
            at += 1;
        }
        let dashes = bytes[at.min(bytes.len())..].iter().take_while(|byte| **byte == b'-').count();
        if dashes == 0 {
            return None;
        }
        at += dashes;
        if bytes.get(at) == Some(&b':') {
            at += 1;
        }
        Some(spaces(at))
    };
    let mut at = leading_spaces(line).min(3);
    if bytes.get(at) == Some(&b'|') {
        at = spaces(at + 1);
    }
    if cell(at).is_none() {
        return false;
    }
    while let Some(end) = cell(at).filter(|end| bytes.get(*end) == Some(&b'|')) {
        at = spaces(end + 1);
    }
    at == bytes.len() || cell(at) == Some(bytes.len())
}

fn table_cells(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars();
    let push = |cells: &mut Vec<String>, cell: &mut String| cells.push(std::mem::take(cell).trim().replace("\\|", "|"));
    while let Some(ch) = chars.next() {
        match ch {
            '|' => push(&mut cells, &mut cell),
            '\\' => {
                cell.push(ch);
                if let Some(next) = chars.next() {
                    cell.push(next);
                }
            }
            _ => cell.push(ch),
        }
    }
    if !cell.trim().is_empty() {
        push(&mut cells, &mut cell);
    }
    if cells.first().is_some_and(String::is_empty) {
        cells.remove(0);
    }
    cells
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Right,
    Center,
}

fn table_aligns(rule: &str) -> Vec<Option<Align>> {
    table_cells(rule)
        .iter()
        .map(|cell| match (cell.starts_with(':'), cell.ends_with(':')) {
            (true, true) => Some(Align::Center),
            (false, true) => Some(Align::Right),
            (true, false) => Some(Align::Left),
            (false, false) => None,
        })
        .collect()
}

fn ends_table(line: &str) -> bool {
    if line.bytes().all(|byte| byte == b' ' || byte == b'\t') {
        return true;
    }
    let indent = leading_spaces(line);
    if indent >= 4 || line.as_bytes().get(indent) == Some(&b'\t') {
        return true;
    }
    let rest = &line[indent..];
    if rest.starts_with('>') || ["- ", "+ ", "* ", "1. ", "1) "].iter().any(|marker| rest.starts_with(marker)) {
        return true;
    }
    if heading(rest).is_some() {
        return true;
    }
    let ticks = rest.bytes().take_while(|byte| *byte == b'`').count();
    if (ticks >= 3 && !rest[ticks..].contains('`')) || rest.starts_with("~~~") {
        return true;
    }
    if let Some(first @ (b'-' | b'_' | b'*')) = rest.bytes().next() {
        let marks = rest.bytes().filter(|byte| *byte == first).count();
        if marks >= 3 && rest.bytes().all(|byte| byte == first || byte == b' ' || byte == b'\t') {
            return true;
        }
    }
    indent == 0 && html_block(line)
}

fn html_block(line: &str) -> bool {
    const RAW: [&str; 4] = ["script", "pre", "style", "textarea"];
    const BLOCKS: &str = " address article aside base basefont blockquote body caption center col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem meta nav noframes ol optgroup option p param search section summary table tbody td tfoot th thead title tr track ul ";
    let Some(tag) = line.strip_prefix('<') else { return false };
    if tag.starts_with("!--") || RAW.iter().any(|name| tag.starts_with(name)) {
        return true;
    }
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    BLOCKS.split(' ').filter(|name| !name.is_empty()).any(|name| {
        tag.strip_prefix(name).is_some_and(|after| after.is_empty() || after.starts_with([' ', '>']) || after.starts_with("/>"))
    })
}

thread_local! {
    static COLUMNS: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
    static HORIZONTAL_TABLES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn with_horizontal_tables<T>(enabled: bool, render: impl FnOnce() -> T) -> T {
    let previous = HORIZONTAL_TABLES.replace(enabled);
    let result = render();
    HORIZONTAL_TABLES.set(previous);
    result
}

pub(super) fn set_columns(columns: u16) {
    COLUMNS.set(columns);
}

fn columns() -> usize {
    match COLUMNS.get() {
        0 => crossterm::terminal::size().map_or(80, |(columns, _)| columns.max(1)) as usize,
        columns => columns as usize,
    }
}

const TABLE_GUTTER: usize = 4;
const TABLE_MIN_COLUMN: usize = 3;
const TABLE_CELL_ROWS: usize = 4;
const TABLE_MAX_ROWS: usize = 200;

type Styled = Vec<(char, Style)>;

fn styled_chars(spans: &[Span<'static>]) -> Styled {
    spans.iter().flat_map(|span| span.content.chars().map(move |ch| (ch, span.style))).collect()
}

fn styled_text(text: &[(char, Style)]) -> String {
    text.iter().map(|(ch, _)| *ch).collect()
}

fn styled_width(text: &[(char, Style)]) -> usize {
    bun_width::width(&styled_text(text))
}

fn styled_spans(text: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for &(ch, style) in text {
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(ch),
            _ => spans.push(Span::styled(ch.to_string(), style)),
        }
    }
    spans
}

fn styled_trim(text: &[(char, Style)]) -> &[(char, Style)] {
    let start = text.iter().position(|(ch, _)| !ch.is_whitespace()).unwrap_or(text.len());
    let end = text.iter().rposition(|(ch, _)| !ch.is_whitespace()).map_or(start, |at| at + 1);
    &text[start..end]
}

fn wrap_cell(text: &[(char, Style)], columns: i64, hard: bool, trim: bool) -> Vec<Styled> {
    if columns <= 0 {
        return vec![text.to_vec()];
    }
    let end = text.iter().rposition(|(ch, _)| !ch.is_whitespace()).map_or(0, |at| at + 1);
    let rows: Vec<Styled> = wrap_ansi(&text[..end], columns as usize, hard, trim).into_iter().filter(|row| !row.is_empty()).collect();
    if rows.is_empty() { vec![Vec::new()] } else { rows }
}

fn wrap_ansi(text: &[(char, Style)], columns: usize, hard: bool, trim: bool) -> Vec<Styled> {
    if trim && text.iter().all(|(ch, _)| ch.is_whitespace()) {
        return Vec::new();
    }
    let mut rows: Vec<Styled> = vec![Vec::new()];
    let mut at = 0usize;
    for (index, word) in text.split(|(ch, _)| *ch == ' ').enumerate() {
        let space = at.checked_sub(1).map(|before: usize| text[before]);
        at += word.len() + 1;
        let row = rows.last_mut().expect("a row");
        if trim {
            let lead = row.iter().take_while(|(ch, _)| ch.is_whitespace()).count();
            row.drain(..lead);
        }
        let mut row_width = styled_width(row);
        if index != 0 {
            if row_width >= columns && !trim {
                rows.push(Vec::new());
                row_width = 0;
            }
            if row_width > 0 || !trim {
                rows.last_mut().expect("a row").push(space.expect("the space before a word"));
                row_width += 1;
            }
        }
        let length = styled_width(word);
        if hard && length > columns {
            let (length, columns, row_width) = (length as i64, columns as i64, row_width as i64);
            let this_row = 1 + (length - (columns - row_width) - 1).div_euclid(columns);
            let next_row = (length - 1).div_euclid(columns);
            if next_row < this_row {
                rows.push(Vec::new());
            }
            wrap_word(&mut rows, word, columns as usize);
            continue;
        }
        if row_width + length > columns && row_width > 0 && length > 0 {
            rows.push(Vec::new());
        }
        rows.last_mut().expect("a row").extend_from_slice(word);
    }
    if trim {
        for row in &mut rows {
            while row.last().is_some_and(|(ch, _)| *ch == ' ') {
                row.pop();
            }
        }
    }
    rows
}

fn wrap_word(rows: &mut Vec<Styled>, word: &[(char, Style)], columns: usize) {
    let mut visible = styled_width(rows.last().expect("a row"));
    let mut remaining = word;
    for cluster in bun_width::graphemes::graphemes(&styled_text(word)) {
        let width = bun_width::width(cluster);
        if visible > 0 && visible + width > columns {
            rows.push(Vec::new());
            visible = 0;
        }
        let (cells, rest) = remaining.split_at(cluster.chars().count());
        rows.last_mut().expect("a row").extend_from_slice(cells);
        remaining = rest;
        visible += width;
    }
}

fn rows_not_shown(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("\u{2026} {grouped} more {} not shown", if count == 1 { "row" } else { "rows" })
}

fn render_table(src: &[&str], header: &str, indent: usize, theme: &Theme, columns: usize) -> (Vec<Line<'static>>, usize) {
    let aligns = table_aligns(&src[1][indent..]);
    let count = aligns.len();
    let cell = |text: &str| styled_chars(&expand_tabs(Line::from(inline_spans(text, theme))).spans);
    let mut header = table_cells(header);
    header.resize(count, String::new());
    let header: Vec<Styled> = header.iter().map(|text| cell(text)).collect();
    let mut used = 2;
    let mut body: Vec<Vec<Styled>> = Vec::new();
    while let Some(&line) = src.get(used) {
        if leading_spaces(line) < indent || ends_table(&line[indent..]) {
            break;
        }
        if body.len() < TABLE_MAX_ROWS {
            let mut cells = table_cells(&line[indent..]);
            cells.resize(count, String::new());
            body.push(cells.iter().map(|text| cell(text)).collect());
        }
        used += 1;
    }
    let truncated = (used - 2).saturating_sub(TABLE_MAX_ROWS);
    let lines = if crate::terminal_setup::screen_reader_on() {
        spoken_table(&header, &body, truncated)
    } else {
        boxed_table(&header, &body, &aligns, truncated, columns).unwrap_or_else(|| vertical_table(&header, &body, truncated, columns))
    };
    (lines, used)
}

fn boxed_table(header: &[Styled], body: &[Vec<Styled>], aligns: &[Option<Align>], truncated: usize, columns: usize) -> Option<Vec<Line<'static>>> {
    let count = header.len();
    let rows = || std::iter::once(header).chain(body.iter().map(Vec::as_slice));
    let column = |j: usize, measure: &dyn Fn(&[(char, Style)]) -> usize| rows().map(|row| measure(&row[j])).max().unwrap_or(0).max(TABLE_MIN_COLUMN);
    let ideal: Vec<usize> = (0..count).map(|j| column(j, &styled_width)).collect();
    // Keep the natural table width when its parent can pan. Bound the
    // padded table by the terminal's representable column range.
    let columns = if HORIZONTAL_TABLES.get() {
        (ideal.iter().sum::<usize>() + 1 + 3 * count + TABLE_GUTTER).min(u16::MAX as usize)
    } else {
        columns
    };
    let longest_word = |text: &[(char, Style)]| styled_text(text).split([' ', '\n']).map(bun_width::width).max().unwrap_or(0);
    let room = (columns as i64 - (1 + 3 * count) as i64 - TABLE_GUTTER as i64).max((count * TABLE_MIN_COLUMN) as i64);
    let mut hard = false;
    let widths: Vec<usize> = if ideal.iter().sum::<usize>() as i64 <= room {
        ideal
    } else {
        let least: Vec<usize> = (0..count).map(|j| column(j, &longest_word)).collect();
        let least_total = least.iter().sum::<usize>() as i64;
        if least_total <= room {
            let spare = (room - least_total) as f64;
            let slack: Vec<usize> = ideal.iter().zip(&least).map(|(ideal, least)| ideal - least).collect();
            let slack_total = slack.iter().sum::<usize>() as f64;
            least
                .iter()
                .zip(&slack)
                .map(|(least, slack)| if slack_total == 0.0 { *least } else { least + (*slack as f64 / slack_total * spare).floor() as usize })
                .collect()
        } else {
            hard = true;
            let mut cap = room - (count as i64 - 1) * TABLE_MIN_COLUMN as i64;
            while least.iter().map(|least| (*least as i64).min(cap)).sum::<i64>() > room {
                cap -= 1;
            }
            least.iter().map(|least| (*least as i64).min(cap) as usize).collect()
        }
    };
    let wrapped: Vec<Vec<Vec<Styled>>> = rows()
        .map(|row| row.iter().zip(&widths).map(|(text, width)| wrap_cell(text, *width as i64, hard, false)).collect())
        .collect();
    if wrapped.iter().flatten().any(|cell| cell.len() > TABLE_CELL_ROWS) {
        return None;
    }
    let border = |left: &str, mid: &str, right: &str| {
        let mut line = left.to_string();
        for (j, width) in widths.iter().enumerate() {
            line.push_str(&"─".repeat(width + 2));
            line.push_str(if j + 1 < count { mid } else { right });
        }
        line
    };
    let middle = border("├", "┼", "┤");
    let mut widest = bun_width::width(&middle);
    let mut out = vec![Line::from(border("┌", "┬", "┐"))];
    for (index, row) in wrapped.iter().enumerate() {
        let height = row.iter().map(Vec::len).max().unwrap_or(0).max(1);
        for y in 0..height {
            let mut spans = vec![Span::raw("│")];
            let mut row_width = 1;
            for (j, cell) in row.iter().enumerate() {
                let top = (height - cell.len()) / 2;
                let text = y.checked_sub(top).and_then(|k| cell.get(k)).map_or(&[][..], Vec::as_slice);
                let align = if index == 0 { Align::Center } else { aligns[j].unwrap_or(Align::Left) };
                let text_width = styled_width(text);
                let pad = widths[j].saturating_sub(text_width);
                let (left, right) = match align {
                    Align::Center => (pad / 2, pad - pad / 2),
                    Align::Right => (pad, 0),
                    Align::Left => (0, pad),
                };
                spans.push(Span::raw(format!(" {}", " ".repeat(left))));
                spans.extend(styled_spans(text));
                spans.push(Span::raw(format!("{} │", " ".repeat(right))));
                row_width += text_width + left + right + 3;
            }
            widest = widest.max(row_width);
            out.push(Line::from(spans));
        }
        if index == 0 || index < body.len() {
            out.push(Line::from(middle.clone()));
        }
    }
    out.push(Line::from(border("└", "┴", "┘")));
    if widest as i64 > columns as i64 - TABLE_GUTTER as i64 {
        return None;
    }
    if truncated > 0 {
        out.push(Line::from(rows_not_shown(truncated)));
    }
    Some(out)
}

fn vertical_table(header: &[Styled], body: &[Vec<Styled>], truncated: usize, columns: usize) -> Vec<Line<'static>> {
    let (names, rows): (Vec<String>, Vec<&[Styled]>) = if body.is_empty() {
        (Vec::new(), vec![header])
    } else {
        (header.iter().map(|name| styled_text(name).trim().to_string()).collect(), body.iter().map(Vec::as_slice).collect())
    };
    let room = columns as i64 - TABLE_GUTTER as i64;
    let rule = "─".repeat(room.clamp(0, 40) as usize);
    let mut out: Vec<Line<'static>> = Vec::new();
    for row in rows {
        let mut block: Vec<Line<'static>> = Vec::new();
        for (k, value) in row.iter().enumerate() {
            let name = names.get(k).map_or("", String::as_str);
            let value = squeeze(value);
            if name.is_empty() && value.is_empty() {
                continue;
            }
            let first_room = if name.is_empty() { room } else { room - bun_width::width(&format!("{name}: ")) as i64 };
            let mut wrapped = wrap_cell(&value, first_room.max(10), false, true);
            if wrapped.len() > 1 {
                let mut rest: Styled = Vec::new();
                for (index, more) in wrapped[1..].iter().enumerate() {
                    if index > 0 {
                        rest.push((' ', Style::default()));
                    }
                    rest.extend_from_slice(styled_trim(more));
                }
                wrapped.truncate(1);
                wrapped.extend(wrap_cell(&rest, room - 2, false, true));
            }
            let mut spans = Vec::new();
            if !name.is_empty() {
                spans.push(Span::styled(format!("{name}:"), Style::default().add_modifier(Modifier::BOLD)));
                spans.push(Span::raw(" "));
            }
            spans.extend(styled_spans(wrapped.first().map_or(&[][..], Vec::as_slice)));
            block.push(Line::from(spans));
            for more in &wrapped[1..] {
                if styled_text(more).trim().is_empty() {
                    continue;
                }
                let mut spans = vec![Span::raw("  ")];
                spans.extend(styled_spans(more));
                block.push(Line::from(spans));
            }
        }
        if block.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(Line::from(rule.clone()));
        }
        out.extend(block);
    }
    if truncated > 0 {
        if !out.is_empty() {
            out.push(Line::from(rule));
        }
        out.push(Line::from(rows_not_shown(truncated)));
    }
    out
}

fn squeeze(text: &[(char, Style)]) -> Styled {
    let mut out: Styled = Vec::with_capacity(text.len());
    for &(ch, style) in styled_trim(text) {
        if ch.is_whitespace() {
            if out.last().is_some_and(|(last, _)| *last != ' ') {
                out.push((' ', style));
            }
        } else {
            out.push((ch, style));
        }
    }
    out
}

fn spoken_table(header: &[Styled], body: &[Vec<Styled>], truncated: usize) -> Vec<Line<'static>> {
    let squeeze = |text: &[(char, Style)]| styled_text(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let stop = |text: String| {
        let core = text.trim_end_matches(['"', '\'', ')', ']']);
        if core.ends_with(['.', '!', '?', '\u{2026}']) { text } else { format!("{text}.") }
    };
    let names: Vec<String> = header.iter().map(|name| squeeze(name)).collect();
    let sentences: Vec<String> = if body.is_empty() {
        vec![names.iter().filter(|name| !name.is_empty()).map(|name| stop(name.clone())).collect::<Vec<_>>().join(" ")]
    } else {
        body.iter()
            .map(|row| {
                row.iter()
                    .enumerate()
                    .filter_map(|(k, value)| {
                        let name = names.get(k).map_or("", String::as_str);
                        let value = squeeze(value);
                        match (name.is_empty(), value.is_empty()) {
                            (true, true) => None,
                            (true, false) => Some(stop(value)),
                            (false, _) => Some(stop(format!("{name}: {value}"))),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    };
    let mut out: Vec<Line<'static>> = sentences.into_iter().filter(|sentence| !sentence.is_empty()).map(Line::from).collect();
    if truncated > 0 {
        if out.is_empty() {
            out.push(Line::default());
        }
        out.push(Line::from(rows_not_shown(truncated)));
    }
    out
}

fn styled_words(text: &str, style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, word) in text.split(' ').enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        if !word.is_empty() {
            spans.push(Span::styled(word.to_string(), style));
        }
    }
    spans
}

fn inline_spans(text: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let base = Style::default().fg(theme.body);
    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style| {
        if !buf.is_empty() {
            for (text, mark) in super::file_view::prose_marks(&std::mem::take(buf)) {
                match mark {
                    Some(mark) => spans.push(Span::styled(text, style.patch(mark))),
                    None => spans.extend(super::md_link::issue_refs(&text, style, theme)),
                }
            }
        }
    };
    // Text with no character that can open inline markup and no `http`
    // (any case) is one run of prose: the scan below would only copy it.
    if !text.bytes().any(|byte| is_markup_byte(byte)) && !text.as_bytes().windows(4).any(|word| word.eq_ignore_ascii_case(b"http")) {
        flush(&mut text.to_string(), &mut spans, base);
        return spans;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut buf = String::new();
    let mut base = base;
    // Each open emphasis or strikethrough: where it ends, its delimiter's
    // width, the style outside it, and whether its tildes stay as text.
    let mut emphasis: Vec<(usize, usize, Style, bool)> = Vec::new();
    let mut bracket_limit = chars.len();
    let mut brackets = BracketScan::default();
    while i < chars.len() {
        if let Some(&(end, width, outer, literal)) = emphasis.last() {
            if i == end {
                flush(&mut buf, &mut spans, base);
                emphasis.pop();
                base = outer;
                if literal {
                    buf.extend(std::iter::repeat_n('~', width));
                }
                i += width;
                continue;
            }
        }
        let limit = emphasis.last().map_or(chars.len(), |(end, ..)| *end);
        if limit != bracket_limit {
            bracket_limit = limit;
            brackets = BracketScan::default();
        }
        let c = chars[i];
        if c == '\\' && i + 1 < limit
            && (emphasis.is_empty() || chars[i + 1].is_ascii_punctuation())
        {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '`' {
            flush(&mut buf, &mut spans, base);
            let mut j = i + 1;
            let mut code = String::new();
            while j < limit && chars[j] != '`' {
                code.push(chars[j]);
                j += 1;
            }
            if j < limit {
                if code.len() >= 2 && code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty() {
                    code = code[1..code.len() - 1].to_string();
                }
                let style = base.fg(theme.code);
                let style = match super::file_view::code_mark(&code) {
                    Some(mark) => style.patch(mark),
                    None => super::md_link::code_link(&code).map_or(style, |link| style.patch(link)),
                };
                spans.extend(styled_words(&code, style));
                i = j + 1;
                continue;
            }
        }
        if c == '!' && i + 1 < limit && chars[i + 1] == '[' {
            if let Some((close, end)) = bracket_bounds(&chars[..limit], i + 1, &mut brackets) {
                flush(&mut buf, &mut spans, base);
                let alt: String = chars[i + 2..close].iter().collect();
                let url: String = chars[close + 2..end].iter().collect();
                spans.push(Span::styled(format!("{alt} ({url})"), base));
                i = end + 1;
                continue;
            }
        }
        if c == '*' || c == '_' {
            let delim = c;
            let run_end = i + chars[i..limit].iter().take_while(|ch| **ch == delim).count();
            if can_open(&chars[..limit], i, run_end) {
                let take = (run_end - i).min(3);
                let widths: &[usize] = if take >= 2 { &[take, 1] } else { &[1] };
                if let Some((width, end)) = widths
                    .iter()
                    .find_map(|&width| closing_run(&chars[..limit], i + width, delim, width).map(|end| (width, end)))
                {
                    flush(&mut buf, &mut spans, base);
                    let style = match width {
                        1 => base.add_modifier(Modifier::ITALIC),
                        2 => base.add_modifier(Modifier::BOLD),
                        _ => base.add_modifier(Modifier::BOLD | Modifier::ITALIC),
                    };
                    emphasis.push((end, width, base, false));
                    base = style;
                    i += width;
                    continue;
                }
            }
            // A run that cannot open emphasis, or finds no closer, is literal
            // text: `MOCK_REPLY_0` and `snake_case` keep their underscores.
            buf.extend(&chars[i..run_end]);
            i = run_end;
            continue;
        }
        if c == '~' {
            let run_end = i + chars[i..limit].iter().take_while(|ch| **ch == '~').count();
            let width = run_end - i;
            if width <= 2 && chars.get(run_end).is_some_and(|ch| !ch.is_whitespace()) {
                if let Some(end) = strike_close(&chars[..limit], run_end, width) {
                    flush(&mut buf, &mut spans, base);
                    let literal = !theme.strikethrough;
                    emphasis.push((end, width, base, literal));
                    if literal {
                        buf.extend(std::iter::repeat_n('~', width));
                    } else {
                        base = base.add_modifier(Modifier::CROSSED_OUT);
                    }
                    i = run_end;
                    continue;
                }
            }
            buf.extend(&chars[i..run_end]);
            i = run_end;
            continue;
        }
        if c == '[' {
            if let Some((close, end)) = bracket_bounds(&chars[..limit], i, &mut brackets) {
                flush(&mut buf, &mut spans, base);
                let label: String = chars[i + 1..close].iter().collect();
                let inner: String = chars[close + 2..end].iter().collect();
                let mut parts = inner.splitn(2, char::is_whitespace);
                let url = parts.next().unwrap_or("").to_string();
                let title = parts.next().map(str::trim).filter(|title| !title.is_empty()).map(|title| {
                    let quoted = title.len() >= 2
                        && matches!((title.chars().next(), title.chars().next_back()), (Some('"'), Some('"')) | (Some('\''), Some('\'')) | (Some('('), Some(')')));
                    if quoted { &title[1..title.len() - 1] } else { title }
                });
                spans.extend(super::md_link::spans(&label, &url, title, base, theme));
                i = end + 1;
                continue;
            }
        }
        if c == '<' {
            if let Some(offset) = chars[i + 1..limit].iter().position(|ch| *ch == '>') {
                let inner: String = chars[i + 1..i + 1 + offset].iter().collect();
                if (inner.starts_with("http://") || inner.starts_with("https://"))
                    && !inner.chars().any(char::is_whitespace)
                {
                    flush(&mut buf, &mut spans, base);
                    spans.extend(super::md_link::spans("", &inner, None, base, theme));
                    i = i + 1 + offset + 1;
                    continue;
                }
            }
        }
        let at_word_start = i == 0 || !chars[i - 1].is_alphanumeric();
        if at_word_start && (c == 'h' || c == 'H') && i + 7 <= limit {
            let head: String = chars[i..(i + 8).min(limit)].iter().collect::<String>().to_ascii_lowercase();
            if head.starts_with("http://") || head.starts_with("https://") {
                let mut j = i;
                while j < limit && !chars[j].is_whitespace() {
                    j += 1;
                }
                flush(&mut buf, &mut spans, base);
                let url: String = chars[i..j].iter().collect();
                spans.extend(super::md_link::spans("", &url, None, base, theme));
                i = j;
                continue;
            }
        }
        // This character and the plain ones after it, up to the next that
        // could start markup or a link, or the emphasis's end, are text.
        let plain = chars[i + 1..limit].iter().take_while(|ch| !(ch.is_ascii() && is_markup_byte(**ch as u8)) && !matches!(ch, 'h' | 'H')).count();
        buf.extend(&chars[i..=i + plain]);
        i += plain + 1;
    }
    flush(&mut buf, &mut spans, base);
    spans
}

fn is_markup_byte(byte: u8) -> bool {
    matches!(byte, b'\\' | b'`' | b'!' | b'*' | b'_' | b'~' | b'[' | b'<')
}

fn strike_close(chars: &[char], from: usize, width: usize) -> Option<usize> {
    let mut after_text = false;
    let mut k = from;
    while k < chars.len() {
        match chars[k] {
            '~' => {
                let end = k + chars[k..].iter().take_while(|ch| **ch == '~').count();
                if after_text && end - k == width {
                    return Some(k);
                }
                after_text = false;
                k = end;
                continue;
            }
            '\\' => {
                k += 1;
                if k == chars.len() {
                    break;
                }
                after_text = true;
            }
            ch => after_text = !ch.is_whitespace(),
        }
        k += 1;
    }
    None
}

fn strikethrough_terminal(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let set = |key: &str| env(key).is_some_and(|value| !value.is_empty());
    if set("CLAUDE_CODE_FORCE_STRIKETHROUGH") {
        return true;
    }
    let term = env("TERM").unwrap_or_default();
    let program = env("TERM_PROGRAM").unwrap_or_default();
    if program == "Apple_Terminal" || term == "linux" {
        return false;
    }
    let vte = env("VTE_VERSION").and_then(|value| {
        let value = value.trim_start();
        let digits = value.bytes().take_while(u8::is_ascii_digit).count();
        value[..digits].parse::<u64>().ok()
    });
    matches!(program.as_str(), "iTerm.app" | "vscode" | "WezTerm" | "WarpTerminal" | "Hyper" | "Tabby" | "rio" | "contour" | "alacritty")
        || term == "xterm-ghostty"
        || program == "ghostty"
        || program == "mintty"
        || (cfg!(windows) && set("MSYSTEM"))
        || env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm")
        || env("LC_TERMINAL").as_deref() == Some("iTerm2")
        || term.contains("kitty")
        || term.contains("alacritty")
        || term.starts_with("foot")
        || ["KITTY_WINDOW_ID", "ALACRITTY_LOG", "KONSOLE_VERSION", "WT_SESSION", "ZED_TERM"].iter().any(|key| set(key))
        || vte.is_some_and(|version| version >= 4400)
}

fn is_md_punct(c: char) -> bool {
    c.is_ascii_punctuation() || (!c.is_alphanumeric() && !c.is_whitespace())
}

fn flanking(chars: &[char], start: usize, end: usize) -> (bool, bool, Option<char>, Option<char>) {
    let before = start.checked_sub(1).map(|k| chars[k]);
    let after = chars.get(end).copied();
    let space_or_punct = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || is_md_punct(c));
    let left =
        after.is_some_and(|c| !c.is_whitespace()) && (!after.is_some_and(is_md_punct) || space_or_punct(before));
    let right =
        before.is_some_and(|c| !c.is_whitespace()) && (!before.is_some_and(is_md_punct) || space_or_punct(after));
    (left, right, before, after)
}

fn can_open(chars: &[char], start: usize, end: usize) -> bool {
    let (left, right, before, _) = flanking(chars, start, end);
    match chars[start] {
        '_' => left && (!right || before.is_some_and(is_md_punct)),
        _ => left,
    }
}

fn can_close(chars: &[char], start: usize, end: usize) -> bool {
    let (left, right, _, after) = flanking(chars, start, end);
    match chars[start] {
        '_' => right && (!left || after.is_some_and(is_md_punct)),
        _ => right,
    }
}

fn closing_run(chars: &[char], from: usize, delim: char, width: usize) -> Option<usize> {
    let mut k = from;
    let mut brackets = BracketScan::default();
    while k < chars.len() {
        if chars[k] == '\\' && k + 1 < chars.len() && chars[k + 1].is_ascii_punctuation() {
            k += 2;
            continue;
        }
        if chars[k] == '`' {
            if let Some(end) = find_char(chars, k + 1, '`') {
                k = end + 1;
                continue;
            }
        }
        if chars[k] == '[' {
            if let Some((_, end)) = bracket_bounds(chars, k, &mut brackets) {
                k = end + 1;
                continue;
            }
        }
        if chars[k] != delim || chars[k - 1] == delim {
            k += 1;
            continue;
        }
        let end = k + chars[k..].iter().take_while(|ch| **ch == delim).count();
        if k > from && end - k >= width && can_close(chars, k, end) {
            return Some(k);
        }
        k = end;
    }
    None
}

#[derive(Default)]
struct BracketScan {
    close: Option<usize>,
    no_close: bool,
    paren: Option<(usize, usize)>,
    no_paren: bool,
}

fn bracket_bounds(chars: &[char], open: usize, scan: &mut BracketScan) -> Option<(usize, usize)> {
    if scan.no_close || scan.no_paren || chars.get(open) != Some(&'[') {
        return None;
    }
    if scan.close.is_none_or(|close| close <= open) {
        scan.close = find_char(chars, open + 1, ']');
        if scan.close.is_none() {
            scan.no_close = true;
            return None;
        }
    }
    let close = scan.close?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    if let Some((cached_close, end)) = scan.paren {
        if cached_close == close {
            return Some((close, end));
        }
    }
    let Some(end) = find_char(chars, close + 2, ')') else {
        scan.no_paren = true;
        return None;
    };
    scan.paren = Some((close, end));
    Some((close, end))
}

fn find_char(chars: &[char], start: usize, needle: char) -> Option<usize> {
    (start..chars.len()).find(|&i| chars[i] == needle)
}

fn diff_256(r: u8, g: u8, b: u8) -> u8 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let level = |value: i32| match value {
        ..48 => 0,
        48..115 => 1,
        115..155 => 2,
        155..195 => 3,
        195..235 => 4,
        _ => 5,
    };
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let (lr, lg, lb) = (level(r), level(g), level(b));
    let cube = 16 + 36 * lr + 6 * lg + lb;
    let average = (f64::from(r + g + b) / 3.0).round() as i32;
    if average < 5 {
        return 16;
    }
    if average > 244 && lr == lg && lg == lb {
        return cube as u8;
    }
    let step = ((f64::from(average - 8) / 10.0).round() as i32).clamp(0, 23);
    let grey = 8 + step * 10;
    let square = |a: i32, b: i32| (a - b) * (a - b);
    let cube_distance = square(r, STEPS[lr as usize]) + square(g, STEPS[lg as usize]) + square(b, STEPS[lb as usize]);
    let grey_distance = square(r, grey) + square(g, grey) + square(b, grey);
    if grey_distance < cube_distance { (232 + step) as u8 } else { cube as u8 }
}

pub(super) struct FileHighlighter {
    lines: hljs::FileLines,
    scheme: hljs::Scheme,
    truecolor: bool,
}

impl FileHighlighter {
    pub(super) fn new(path: &str, first_line: Option<&str>, theme: &Theme) -> FileHighlighter {
        let scheme = if theme.diff_plain {
            hljs::Scheme::Ansi { light: theme.light }
        } else if theme.light {
            hljs::Scheme::Light
        } else {
            hljs::Scheme::Dark
        };
        FileHighlighter { lines: hljs::FileLines::new(path, first_line), scheme, truecolor: theme.tokens.truecolor }
    }

    fn style(&self, scope: Option<&str>) -> Style {
        match self.scheme.tone(scope) {
            hljs::Tone::Default => Style::default(),
            hljs::Tone::Ansi(index) => Style::default().fg(Color::Indexed(index)),
            hljs::Tone::Rgb(r, g, b) if self.truecolor => Style::default().fg(Color::Rgb(r, g, b)),
            hljs::Tone::Rgb(r, g, b) => Style::default().fg(Color::Indexed(diff_256(r, g, b))),
        }
    }

    pub(super) fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        let Some(pieces) = self.lines.line(line) else {
            return vec![Span::styled(line.to_string(), self.style(None))];
        };
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(pieces.len());
        for (scope, text) in pieces.iter() {
            let text = text.strip_suffix('\n').unwrap_or(text);
            if text.is_empty() {
                continue;
            }
            let style = self.style(scope.as_deref());
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(text),
                _ => spans.push(Span::styled(text.to_string(), style)),
            }
        }
        spans
    }
}

thread_local! {
    static SYNTAX: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(super) fn set_syntax(on: bool) {
    SYNTAX.set(on);
}

pub(super) fn syntax() -> bool {
    SYNTAX.get()
}

pub(super) struct DiffHighlighter {
    lines: hljs::FileLines,
    scheme: hljs::Scheme,
    added: hljs::Scheme,
    truecolor: bool,
    foreground: Color,
}

impl DiffHighlighter {
    pub(super) fn new(path: &str, first_line: Option<&str>, theme: &Theme) -> Option<DiffHighlighter> {
        if !SYNTAX.get()
            || crate::terminal_setup::screen_reader_on()
            || crate::env_registry::defined_falsy(crate::runtime_env::var("CLAUDE_CODE_SYNTAX_HIGHLIGHT").ok().as_deref())
        {
            return None;
        }
        let truecolor = theme.tokens.truecolor;
        let (scheme, added) = if theme.diff_plain {
            let ansi = hljs::Scheme::Ansi { light: theme.light };
            (ansi, ansi)
        } else if theme.light {
            (hljs::Scheme::Light, hljs::Scheme::Light)
        } else {
            (hljs::Scheme::Dark, if truecolor { hljs::Scheme::Dark } else { hljs::Scheme::DarkAdded256 })
        };
        let (r, g, b) = if theme.light { (51, 51, 51) } else { (248, 248, 242) };
        let foreground = if truecolor { Color::Rgb(r, g, b) } else { Color::Indexed(diff_256(r, g, b)) };
        Some(DiffHighlighter { lines: hljs::FileLines::new(path, first_line), scheme, added, truecolor, foreground })
    }

    fn colour(&self, tone: hljs::Tone, bare: bool) -> Option<Color> {
        match tone {
            hljs::Tone::Default if bare => None,
            hljs::Tone::Default => Some(self.foreground),
            hljs::Tone::Ansi(index) => Some(Color::Indexed(index)),
            hljs::Tone::Rgb(r, g, b) if self.truecolor => Some(Color::Rgb(r, g, b)),
            hljs::Tone::Rgb(r, g, b) => Some(Color::Indexed(diff_256(r, g, b))),
        }
    }

    pub(super) fn foreground(&self, sign: char) -> Option<Color> {
        self.colour(self.scheme.tone(None), sign == ' ')
    }

    pub(super) fn row(&mut self, sign: char, text: &str) -> Vec<Option<Color>> {
        let count = text.chars().count();
        if sign != '+' && sign != ' ' {
            return vec![self.colour(self.scheme.tone(None), false); count];
        }
        let (scheme, bare) = if sign == '+' { (self.added, false) } else { (self.scheme, true) };
        self.paint(scheme, bare, text)
    }

    pub(super) fn code_row(&mut self, text: &str) -> Vec<Option<Color>> {
        self.paint(self.scheme, false, text)
    }

    fn paint(&mut self, scheme: hljs::Scheme, bare: bool, text: &str) -> Vec<Option<Color>> {
        let count = text.chars().count();
        let Some(pieces) = self.lines.line(text) else {
            return vec![self.colour(scheme.tone(None), bare); count];
        };
        let mut colours = Vec::with_capacity(count + 1);
        for (scope, piece) in pieces.iter() {
            let colour = self.colour(scheme.tone(scope.as_deref()), bare);
            colours.extend(std::iter::repeat_n(colour, piece.chars().count()));
        }
        colours.truncate(count);
        colours.resize(count, self.colour(scheme.tone(None), bare));
        colours
    }
}

pub fn plain(text: &str) -> String {
    text.lines()
        .map(|line| {
            let t = line.trim_start();
            let t = t.trim_start_matches('#').trim_start();
            let t = t
                .strip_prefix("- ")
                .or_else(|| t.strip_prefix("* "))
                .unwrap_or(t);
            t.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_streaming_reply_draws_as_its_whole_text_does() {
        let reply = concat!(
            "# Plan ✓\n\nSome **bold** and `code` with a [link](https://example.com/a) and owner/repo#12.\n",
            "- first item\n  - nested 日本語 item\n1. numbered\n\n",
            "| a | b |\n|---|:-:|\n| 1 | two |\n| three | 4 |\nafter the table\n",
            "| lone pipe line\nnext\n\n",
            "```rust\nfn main() {\n\tprintln!(\"hi\");\n}\n```\n> quoted right after a fence\n",
            "```\n```\n> quote after an empty fence\n>> nested\n\n\n",
            "```python\nfor x in range(3):\n    print(x)\n",
            "```\ntext\twith\ttabs\n```unknownlang\nplain\n```\n```\nno language\n```\nend 🎉\n",
        );
        for syntax in [false, true] {
            for theme in [Theme::for_name("dark"), Theme::for_name("light")] {
                for step in [1, 3, 7, 40] {
                    let mut progress = Progress::new();
                    let mut sent = 0;
                    while sent < reply.len() {
                        sent = (sent + step).min(reply.len());
                        while !reply.is_char_boundary(sent) {
                            sent += 1;
                        }
                        let visible = reply[..sent].rfind('\n').map_or("", |end| &reply[..=end]);
                        assert!(visible.starts_with(&reply[..progress.consumed()]));
                        let tail = render_streaming(visible, &theme, syntax, &mut progress);
                        let mut rows = progress.rows().to_vec();
                        rows.extend(tail);
                        assert_eq!(rows, render(visible, &theme, syntax), "syntax {syntax} step {step} at {sent}");
                    }
                    assert!(progress.consumed() > reply.len() / 2);
                }
            }
        }
    }

    #[test]
    fn agent_colours_and_extra_tokens_come_from_the_theme_table() {
        let dark = Theme::for_name_with_color_level("dark", 3);
        assert_eq!(dark.agent_color("red"), Some(Color::Rgb(220, 38, 38)));
        assert_eq!(dark.agent_color("green"), Some(Color::Rgb(22, 163, 74)));
        assert_eq!(dark.agent_color("cyan"), Some(Color::Rgb(8, 145, 178)));
        assert_eq!(dark.agent_color("magenta"), None);
        assert_eq!(Theme::for_name_with_color_level("dark", 2).agent_color("red"), Some(Color::Indexed(167)));
        assert_eq!(Theme::for_name_with_color_level("dark-ansi", 3).agent_color("red"), Some(Color::LightRed));
        assert_eq!(Theme::for_name_with_color_level("light-ansi", 3).agent_color("purple"), Some(Color::Magenta));
        assert_eq!(Theme::for_name_with_color_level("dark-daltonized", 3).agent_color("red"), Some(Color::Rgb(255, 102, 102)));
        assert_eq!(dark.tokens.system_spinner, Color::Rgb(147, 165, 255));
        assert_eq!(dark.tokens.system_spinner_shimmer, Color::Rgb(177, 195, 255));
        assert_eq!(dark.tokens.inactive_shimmer, Color::Rgb(193, 193, 193));
        assert_eq!(dark.tokens.user_bg_hover, Color::Rgb(70, 70, 70));
        assert_eq!(dark.tokens.effort_ultra, Color::Rgb(175, 135, 255));
        assert_eq!(dark.tokens.brief_you, Color::Rgb(122, 180, 232));
        assert_eq!(dark.tokens.brief_claude, Color::Rgb(215, 119, 87));
        let light = Theme::for_name_with_color_level("light", 3);
        assert_eq!(light.tokens.effort_ultra, Color::Rgb(135, 0, 255));
        assert_eq!(light.tokens.user_bg_hover, Color::Rgb(252, 252, 252));
        assert_eq!(Theme::for_name_with_color_level("dark-ansi", 3).tokens.user_bg_hover, Color::Black);
    }

    #[test]
    fn custom_overrides_reach_the_extra_tokens() {
        let theme = Theme::custom_with_color_level(
            "dark",
            &[
                ("blue_FOR_SUBAGENTS_ONLY".into(), "#010203".into()),
                ("effortUltra".into(), "ansi:cyan".into()),
                ("briefLabelYou".into(), "rgb(9,9,9)".into()),
                ("inactiveShimmer".into(), "ansi256(42)".into()),
            ],
            3,
        );
        assert_eq!(theme.agent_color("blue"), Some(Color::Rgb(1, 2, 3)));
        assert_eq!(theme.agent_color("red"), Some(Color::Rgb(220, 38, 38)));
        assert_eq!(theme.tokens.effort_ultra, Color::Cyan);
        assert_eq!(theme.tokens.brief_you, Color::Rgb(9, 9, 9));
        assert_eq!(theme.tokens.inactive_shimmer, Color::Indexed(42));
    }

    #[test]
    fn code_fences_preserve_explicit_paragraph_spacing() {
        let theme = Theme::for_name("dark");
        for (source, expected) in [
            ("prose\n```python\nvalue = 7\n```\nafter", vec!["prose", "value = 7", "after"]),
            ("prose\n\n```python\nvalue = 7\n```\nafter", vec!["prose", "", "value = 7", "after"]),
        ] {
            let rows: Vec<String> = render(source, &theme, true)
                .iter()
                .map(|(line, _)| line.spans.iter().map(|span| span.content.as_ref()).collect())
                .collect();
            assert_eq!(rows, expected, "{source:?}");
        }
    }

    #[test]
    fn dark_logo_respects_color_level() {
        for name in ["dark", "unknown"] {
            let truecolor = Theme::for_name_with_color_level(name, 3);
            let indexed = Theme::for_name_with_color_level(name, 2);
            assert_eq!((truecolor.logo_fg, truecolor.logo_bg), (Color::Rgb(215, 119, 87), Color::Rgb(0, 0, 0)));
            assert_eq!((indexed.logo_fg, indexed.logo_bg), (Color::Indexed(174), Color::Indexed(16)));
            assert_eq!(truecolor.diff_added_fg, Color::Rgb(80, 200, 80));
            assert_eq!(indexed.diff_added_fg, Color::Indexed(77));
        }
    }

    #[test]
    fn the_logo_is_a_yellow_cat_in_nine_cells() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let drawn = |row: usize| theme.mikmik_logo_row(row).iter().map(|span| span.content.as_ref()).collect::<String>();
        assert_eq!([drawn(0), drawn(1), drawn(2)], [" ▟▙▄▄▄▟▙ ", " █▄███▄█ ", " ▝▀▀▀▀▀▘ "]);
        for row in 0..3 {
            assert_eq!(drawn(row), Theme::mikmik_logo_plain(row));
            assert_eq!(bun_width::width(Theme::mikmik_logo_plain(row)), 9);
            assert!(theme.mikmik_logo_row(row).iter().all(|span| span.style.fg == Some(Color::Rgb(234, 179, 8))));
        }
    }

    #[test]
    fn semantic_palette_preserves_truecolor_and_indexed_boundaries() {
        let indexed = Theme::for_name_with_color_level("dark", 2);
        let truecolor = Theme::for_name_with_color_level("dark", 3);
        assert_eq!((indexed.suggestion, indexed.dim, indexed.text),
                   (Color::Indexed(153), Color::Indexed(246), Color::Indexed(231)));
        assert_eq!((truecolor.suggestion, truecolor.dim, truecolor.text),
                   (Color::Rgb(177, 185, 249), Color::Rgb(153, 153, 153), Color::Rgb(255, 255, 255)));
    }

    #[test]
    fn explicit_quantizer_and_ansi_palettes_remain_stable() {
        for level in [2, 3] {
            for name in ["dark-ansi", "light-ansi"] {
                let theme = Theme::for_name_with_color_level(name, level);
                assert_eq!((theme.logo_fg, theme.logo_bg), (Color::LightRed, Color::Black));
            }
        }
        for name in ["light", "light-daltonized", "dark-daltonized"] {
            let theme = Theme::for_name_with_color_level(name, 2);
            assert_eq!((theme.logo_fg, theme.logo_bg), (Color::Indexed(174), Color::Indexed(16)));
        }
        assert_eq!(color(215, 119, 87), Color::Indexed(174));
        assert_eq!(color(0, 0, 0), Color::Indexed(16));
        assert_eq!(color(255, 255, 255), Color::Indexed(231));
    }

    fn rendered(text: &str) -> (String, String, String) {
        let lines: Vec<Line> = render(text, &Theme::for_name("dark"), false).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines.len(), 1, "{text:?} should render as one line");
        let (mut all, mut italic, mut bold) = (String::new(), String::new(), String::new());
        for span in &lines[0].spans {
            all.push_str(&span.content);
            if span.style.add_modifier.contains(Modifier::ITALIC) {
                italic.push_str(&span.content);
            }
            if span.style.add_modifier.contains(Modifier::BOLD) {
                bold.push_str(&span.content);
            }
        }
        (all, italic, bold)
    }

    #[test]
    fn intraword_underscores_stay_literal() {
        for text in ["MOCK_REPLY_0", "call snake_case_name now", "a_b_c and x__y__z", "foo_bar_"] {
            assert_eq!(rendered(text), (text.to_string(), String::new(), String::new()), "{text}");
        }
    }

    #[test]
    fn underscore_emphasis_needs_word_boundaries() {
        assert_eq!(rendered("an _emphasis_ here"), ("an emphasis here".into(), "emphasis".into(), String::new()));
        assert_eq!(rendered("(_quoted_)."), ("(quoted).".into(), "quoted".into(), String::new()));
        assert_eq!(rendered("__strong__ word"), ("strong word".into(), String::new(), "strong".into()));
        assert_eq!(rendered("_open snake_case"), ("_open snake_case".into(), String::new(), String::new()));
    }

    #[test]
    fn asterisk_emphasis_keeps_working() {
        assert_eq!(rendered("**bold** and *it*"), ("bold and it".into(), "it".into(), "bold".into()));
        assert_eq!(rendered("***both***"), ("both".into(), "both".into(), "both".into()));
        assert_eq!(rendered("foo*bar*baz"), ("foobarbaz".into(), "bar".into(), String::new()));
    }

    #[test]
    fn bold_inline_code_keeps_both_code_color_and_emphasis() {
        let theme = Theme::for_name("dark");
        let lines: Vec<Line> = render("- **Set up Tailwind v4 `@theme` tokens** in oklch.", &theme, false).into_iter().map(|(line, _)| line).collect();
        assert_eq!(lines.len(), 1);
        let text: String = lines[0].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "- Set up Tailwind v4 @theme tokens in oklch.");
        let code = lines[0].spans.iter().find(|span| span.content == "@theme").unwrap();
        assert_eq!(code.style.fg, Some(theme.code));
        assert!(code.style.add_modifier.contains(Modifier::BOLD));
        let tail = lines[0].spans.iter().find(|span| span.content == " in oklch.").unwrap();
        assert!(!tail.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn nested_links_and_mixed_emphasis_compose_styles() {
        let theme = Theme::for_name("dark");
        let spans = inline_spans("**bold _italic_ [guide](https://example.test/a*b)**", &theme);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "bold italic guide (https://example.test/a*b)");
        let italic = spans.iter().find(|span| span.content == "italic").unwrap();
        assert!(italic.style.add_modifier.contains(Modifier::BOLD | Modifier::ITALIC));
        let link = spans.iter().find(|span| span.content.starts_with("guide ")).unwrap();
        assert_eq!(link.style.fg, Some(theme.body));
        assert!(link.style.add_modifier.contains(Modifier::BOLD));
        assert!(!link.style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(rendered("_outer **bold** tail_"), ("outer bold tail".into(), "outer bold tail".into(), "bold".into()));
    }

    #[test]
    fn delimiters_inside_code_escapes_and_unmatched_markup_keep_boundaries() {
        assert_eq!(rendered("**a `x**y` b**"), ("a x**y b".into(), String::new(), "a x**y b".into()));
        assert_eq!(rendered(r"**a \* b**"), ("a * b".into(), String::new(), "a * b".into()));
        assert_eq!(rendered("**a _open**"), ("a _open".into(), String::new(), "a _open".into()));
        assert_eq!(rendered("**unclosed `code`"), ("**unclosed code".into(), String::new(), String::new()));
        assert_eq!(rendered(r"**C:\Users\name**"), (r"C:\Users\name".into(), String::new(), r"C:\Users\name".into()));
    }

    #[test]
    fn unmatched_nested_brackets_do_not_hide_later_valid_links() {
        let many = "[".repeat(4096);
        let text = format!("**{many}**");
        assert_eq!(rendered(&text), (many.clone(), String::new(), many));
        let spans = inline_spans("**[unmatched [other] then [valid](https://example.test)**", &Theme::for_name("dark"));
        let visible: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(visible, "[unmatched [other] then valid (https://example.test)");
        assert!(!spans.iter().any(|span| span.style.fg == Some(Color::LightBlue)));

    }

    #[test]
    fn tabs_stop_every_eight_cells_from_where_the_reply_starts() {
        let lines = render("a\tb\n```\n\tx\tyy\n```", &Theme::for_name("dark"), false);
        let text = |line: &Line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>();
        assert_eq!(text(&lines[0].0), "a       b");
        assert_eq!(text(&lines[1].0), "        x       yy");
    }

    #[test]
    fn code_with_syntax_highlighting_off_draws_uncoloured_under_its_language() {
        let theme = Theme::for_name("dark");
        let off = render("```rust\nfn main() {}\n```", &theme, false);
        assert_eq!(off[0].0.spans[0].content, "rust");
        assert!(off[0].0.spans[0].style.add_modifier.contains(Modifier::DIM));
        assert!(off[1].0.spans.iter().all(|span| span.style.fg.is_none()));
        let on = render("```rust\nfn main() {}\n```", &theme, true);
        assert!(on[0].0.spans.iter().any(|span| span.style.fg.is_some()));
    }

    #[test]
    fn delimiters_next_to_whitespace_stay_literal() {
        assert_eq!(rendered("2 * 3 * 4"), ("2 * 3 * 4".into(), String::new(), String::new()));
        assert_eq!(rendered("a _ b _ c"), ("a _ b _ c".into(), String::new(), String::new()));
        assert_eq!(rendered("**unclosed"), ("**unclosed".into(), String::new(), String::new()));
    }

    #[test]
    fn cedar_policies_are_highlighted_under_both_names() {
        let theme = Theme::for_name("dark");
        for lang in ["cedar", "cedarpolicy"] {
            let text = format!("```{lang}\n@id(\"p1\")\npermit(principal in App::Group::\"admins\", action, resource) when {{ context.ip == 'x' }}; // ok\n```");
            let lines = render(&text, &theme, true);
            assert_eq!(lines.len(), 2, "{lang}: no language label line");
            let style = |row: usize, content: &str| {
                lines[row].0.spans.iter().find(|span| span.content == content).map(|span| span.style).unwrap_or_else(|| panic!("{lang}: no span {content:?}"))
            };
            assert_eq!(style(0, "@id").fg, Some(Color::Indexed(8)));
            assert_eq!(style(0, "\"p1\"").fg, Some(Color::Indexed(1)));
            assert_eq!(style(1, "permit").fg, Some(Color::Indexed(12)));
            assert_eq!(style(1, "when").fg, Some(Color::Indexed(12)));
            assert_eq!(style(1, "principal").fg, Some(Color::Indexed(6)));
            let path = style(1, "App::Group");
            assert_eq!(path.fg, Some(Color::Indexed(6)));
            assert!(path.add_modifier.contains(Modifier::DIM));
            assert_eq!(style(1, "ip").fg, Some(Color::Indexed(6)), "a member is not a title in Cedar");
            let quoted = lines[1].0.spans.iter().find(|span| span.content.contains("'x'")).expect("'x'");
            assert_eq!(quoted.style.fg, None, "single quotes open no string");
            assert_eq!(style(1, "// ok").fg, Some(Color::Indexed(2)));
        }
    }

    #[test]
    fn the_file_viewer_colours_scopes_as_the_color_diff_module_does() {
        let fg = |spans: &[Span<'static>], content: &str| spans.iter().find(|span| span.content.contains(content)).unwrap_or_else(|| panic!("no span {content:?}")).style.fg;
        let line = "fn main() { let ok = true; return 1; }";
        let dark = FileHighlighter::new("src/a.rs", None, &Theme::for_name_with_color_level("dark", 3)).line(line);
        assert_eq!(fg(&dark, "fn"), Some(Color::Rgb(102, 217, 239)), "a declaring keyword is `_storage`");
        assert_eq!(fg(&dark, "let"), Some(Color::Rgb(102, 217, 239)));
        assert_eq!(fg(&dark, "return"), Some(Color::Rgb(249, 38, 114)));
        assert_eq!(fg(&dark, "main"), Some(Color::Rgb(166, 226, 46)));
        assert_eq!(fg(&dark, "true"), Some(Color::Rgb(190, 132, 255)), "a literal is not a keyword");
        assert_eq!(fg(&dark, "1"), Some(Color::Rgb(190, 132, 255)));
        assert_eq!(fg(&dark, "ok"), None, "the theme's foreground draws as the terminal's");
        let light = FileHighlighter::new("src/a.rs", None, &Theme::for_name_with_color_level("light", 3)).line(line);
        assert_eq!(fg(&light, "fn"), Some(Color::Rgb(167, 29, 93)));
        assert_eq!(fg(&light, "true"), Some(Color::Rgb(0, 134, 179)));
        let cube = FileHighlighter::new("src/a.rs", None, &Theme::for_name_with_color_level("dark", 2)).line(line);
        assert_eq!(fg(&cube, "return"), Some(Color::Indexed(197)), "`we` below truecolor");
        assert_eq!(diff_256(117, 113, 94), 242, "nearer the grey ramp than the cube");
        assert_eq!(diff_256(248, 248, 242), 231);
        let ansi = FileHighlighter::new("src/a.rs", None, &Theme::for_name_with_color_level("dark-ansi", 3)).line(line);
        assert_eq!(fg(&ansi, "return"), Some(Color::Indexed(13)));
        assert_eq!(fg(&ansi, "ok"), Some(Color::Indexed(7)), "an ANSI theme keeps its foreground");
        let script = FileHighlighter::new("bin/run", Some("#!/usr/bin/env python3"), &Theme::for_name_with_color_level("dark", 3)).line("def f(): pass");
        assert_eq!(fg(&script, "def"), Some(Color::Rgb(102, 217, 239)), "a shebang names the language");
        let named = FileHighlighter::new("Dockerfile.dev", None, &Theme::for_name_with_color_level("dark", 3)).line("FROM rust:1 AS build");
        assert_eq!(fg(&named, "FROM"), Some(Color::Rgb(249, 38, 114)), "a file named for its language reads as it");
        let unknown = FileHighlighter::new("notes.unknownext", None, &Theme::for_name_with_color_level("dark", 3)).line("fn x");
        assert_eq!(unknown.len(), 1, "a file of no language stays plain");
    }
}

#[cfg(test)]
mod diff_token_tests {
    use super::*;

    #[test]
    fn diff_tokens_colour_the_line_backgrounds() {
        let mut theme = Theme::for_name("dark");
        crate::theme_custom::apply(&mut theme, &[("diffAdded".into(), "#102030".into()), ("diffRemoved".into(), "rgb(40,50,60)".into())], true);
        assert_eq!(theme.diff_added_bg, Color::Rgb(16, 32, 48));
        assert_eq!(theme.diff_removed_bg, Color::Rgb(40, 50, 60));
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    fn rows_at(text: &str, columns: u16, theme: &Theme) -> Vec<String> {
        set_columns(columns);
        render(text, theme, false).iter().map(|(line, _)| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    fn rows(text: &str, columns: u16) -> Vec<String> {
        rows_at(text, columns, &Theme::for_name("dark"))
    }

    fn struck(on: bool) -> Theme {
        Theme { strikethrough: on, ..Theme::for_name("dark") }
    }

    #[test]
    fn a_table_wider_than_the_terminal_shrinks_its_columns_and_wraps_its_cells() {
        assert_eq!(
            rows("| Name | Description |\n|---|---|\n| alpha | a fairly long description that needs to wrap around |", 40),
            [
                "┌───────┬──────────────────────────┐",
                "│ Name  │       Description        │",
                "├───────┼──────────────────────────┤",
                "│       │ a fairly long            │",
                "│ alpha │ description that needs   │",
                "│       │ to wrap around           │",
                "└───────┴──────────────────────────┘",
            ]
        );
    }

    #[test]
    fn cells_follow_the_delimiter_row_and_centre_vertically() {
        assert_eq!(
            rows("| Key | Notes | N |\n|:--|:-:|--:|\n| x | one two three four five six | 7 |\n| yy | z | 88 |", 36),
            [
                "┌─────┬──────────────────┬─────┐",
                "│ Key │      Notes       │  N  │",
                "├─────┼──────────────────┼─────┤",
                "│ x   │  one two three   │   7 │",
                "│     │  four five six   │     │",
                "├─────┼──────────────────┼─────┤",
                "│ yy  │        z         │  88 │",
                "└─────┴──────────────────┴─────┘",
            ]
        );
    }

    #[test]
    fn words_longer_than_every_column_break_hard() {
        assert_eq!(
            rows("| id | value |\n|---|---|\n| 1 | supercalifragilisticexpialidocious |", 30),
            [
                "┌─────┬──────────────────┐",
                "│ id  │      value       │",
                "├─────┼──────────────────┤",
                "│     │ supercalifragili │",
                "│ 1   │ sticexpialidocio │",
                "│     │ us               │",
                "└─────┴──────────────────┘",
            ]
        );
        assert_eq!(
            rows("| a | b |\n|---|---|\n| hello world | x |", 19),
            ["┌───────┬─────┐", "│   a   │  b  │", "├───────┼─────┤", "│ hello │     │", "│       │ x   │", "│ world │     │", "└───────┴─────┘"]
        );
    }

    #[test]
    fn a_table_that_cannot_fit_draws_as_a_list_of_its_rows() {
        let theme = Theme::for_name("dark");
        set_columns(24);
        let lines = render("| Column one | Column two | Column three |\n|---|---|---|\n| alpha beta gamma | delta | epsilon zeta eta theta |", &theme, false);
        let text: Vec<String> = lines.iter().map(|(line, _)| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, ["Column one: alpha beta", "  gamma", "Column two: delta", "Column three: epsilon", "  zeta eta theta"]);
        assert!(lines[0].0.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(lines[0].0.spans[0].content, "Column one:");
        assert!(!lines[0].0.spans.last().unwrap().style.add_modifier.contains(Modifier::BOLD));
        let long = (1..=30).map(|n| format!("w{n}")).collect::<Vec<_>>().join(" ");
        assert_eq!(
            rows(&format!("| k | v |\n|---|---|\n| a | {long} |"), 30),
            ["k: a", "v: w1 w2 w3 w4 w5 w6 w7 w8", "  w9 w10 w11 w12 w13 w14", "  w15 w16 w17 w18 w19 w20", "  w21 w22 w23 w24 w25 w26", "  w27 w28 w29 w30"]
        );
        assert_eq!(rows("| a | b |\n|---|---|", 5), ["a", "b"]);
    }

    #[test]
    fn a_table_stops_at_two_hundred_rows() {
        let body: String = (0..203).map(|n| format!("| {n} |\n")).collect();
        let out = rows(&format!("| n |\n|---|\n{body}"), 80);
        assert_eq!(out.len(), 404);
        assert_eq!(out[out.len() - 3..], ["│ 199 │", "└─────┘", "… 3 more rows not shown"]);
        assert_eq!(rows_not_shown(1), "… 1 more row not shown");
        assert_eq!(rows_not_shown(1234567), "… 1,234,567 more rows not shown");
    }

    #[test]
    fn cells_draw_their_inline_markup() {
        let theme = struck(true);
        set_columns(80);
        let lines = render("| **Name** | `code` |\n|---|---|\n| ~~old~~ | z |", &theme, false);
        let text: Vec<String> = lines.iter().map(|(line, _)| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text, ["┌──────┬──────┐", "│ Name │ code │", "├──────┼──────┤", "│ old  │ z    │", "└──────┴──────┘"]);
        let span = |row: usize, content: &str| lines[row].0.spans.iter().find(|span| span.content == content).unwrap_or_else(|| panic!("no {content:?}")).style;
        assert!(span(1, "Name").add_modifier.contains(Modifier::BOLD));
        assert_eq!(span(1, "code").fg, Some(theme.code));
        assert!(span(3, "old").add_modifier.contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn table_lines_follow_the_lexer() {
        assert_eq!(rows("| a |\n|---|\n| 1 |\nnot ended", 80), ["┌───────────┐", "│     a     │", "├───────────┤", "│ 1         │", "├───────────┤", "│ not ended │", "└───────────┘"]);
        assert_eq!(rows("| a\\|b | c |\n|---|--:|\n| x | y |", 80), ["┌─────┬─────┐", "│ a|b │  c  │", "├─────┼─────┤", "│ x   │   y │", "└─────┴─────┘"]);
        assert_eq!(rows("a | b\n--|--\n1 | 2", 80)[1], "│  a  │  b  │");
        assert_eq!(rows("Title\n---", 80), ["Title", "---"]);
        assert_eq!(rows("| a | b |\n|---|", 80), ["| a | b |", "|---|"]);
        let out = rows("intro\n| a |\n|---|\n| 1 |\n\nend", 80);
        assert_eq!((out[0].as_str(), out[1].as_str(), out[2].as_str()), ("intro", "", "┌─────┐"));
        assert_eq!(out[out.len() - 2..], ["", "end"]);
        assert_eq!(rows("| a |\n|---|\n- item", 80)[3..], ["└─────┘", "", "- item"]);
    }

    #[test]
    fn table_rules_read_as_the_lexer_reads_them() {
        for rule in ["|---|", "|:--|--:|", "--|--", ":--", "| --- | :-: |", "   |---|"] {
            assert!(is_table_rule(rule), "{rule:?}");
        }
        for rule in ["---", "    |---|", "| - x |", "|---|a", "| |"] {
            assert!(!is_table_rule(rule), "{rule:?}");
        }
        assert_eq!(table_cells("| a | | b |"), ["a", "", "b"]);
        assert_eq!(table_cells("a|b"), ["a", "b"]);
        for line in ["", "    x", "> q", "- b", "1. one", "## h", "```", "***", "<div>"] {
            assert!(ends_table(line), "{line:?}");
        }
        for line in ["2. two", "plain", "#tag", "| x |", "<span>"] {
            assert!(!ends_table(line), "{line:?}");
        }
    }

    #[test]
    fn wrapping_matches_bun_wrap_ansi() {
        let wrap = |text: &str, columns: usize, hard: bool, trim: bool| -> Vec<String> {
            wrap_ansi(&styled_chars(&[Span::raw(text.to_string())]), columns, hard, trim).iter().map(|row| styled_text(row)).collect()
        };
        assert_eq!(wrap("hello world", 5, false, false), ["hello", " ", "world"]);
        assert_eq!(wrap("hello world", 7, false, false), ["hello ", "world"]);
        assert_eq!(wrap("a bb ccc dddd", 4, false, false), ["a bb", " ccc", " ", "dddd"]);
        assert_eq!(wrap("abcdefghij", 4, true, false), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("ab abcdefghij", 4, true, false), ["ab ", "abcd", "efgh", "ij"]);
        assert_eq!(wrap("hello  world", 5, false, false), ["hello", "  ", "world"]);
        assert_eq!(wrap("one two three four", 9, false, true), ["one two", "three", "four"]);
        assert_eq!(wrap("  lead  two", 4, false, true), ["lead", "two"]);
        assert_eq!(wrap("日本語 テキスト", 5, false, false), ["日本語", " ", "テキスト"]);
    }

    #[test]
    fn list_tables_keep_their_indent_and_stop_before_the_next_item() {
        let lines = rows("1. parent\n   - | a | b |\n     |---|---|\n     | c | d |\n   - end", 80);
        assert!(lines.iter().any(|line| line.starts_with("   - ┌")), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with("     │") && line.contains('c') && line.contains('d')));
        assert_eq!(lines.last().unwrap(), "   - end");
        let lines = rows("1. parent\n   - child\n\n     a | b\n     --|--\n     c | d\n2. next", 80);
        assert!(lines.iter().any(|line| line.starts_with("     ┌")), "{lines:?}");
        assert_eq!(lines.last().unwrap(), "2. next");
    }

    #[test]
    fn long_list_keeps_every_item_across_stream_boundaries() {
        let theme = Theme::default();
        let mut progress = Progress::new();
        let mut text = String::new();
        for n in 1..=10_001 {
            text.push_str(&format!("1. item {n}\n"));
            if n % 1000 == 0 {
                render_streaming(&text, &theme, false, &mut progress);
            }
        }
        let tail = render_streaming(&text, &theme, false, &mut progress);
        let lines = progress.rows().iter().chain(&tail);
        assert_eq!(lines.clone().count(), 10_001);
        for (n, (line, _)) in (1..).zip(lines) {
            assert_eq!(line.to_string(), format!("{n}. item {n}"));
        }
    }

    #[test]
    fn indic_clusters_stay_whole_at_table_cell_edges() {
        let word = styled_chars(&[Span::raw("abकिcd")]);
        let mut rows = vec![Vec::new()];
        wrap_word(&mut rows, &word, 3);
        assert_eq!(rows.iter().map(|row| styled_text(row)).collect::<String>(), "abकिcd");
        assert!(rows.iter().any(|row| styled_text(row).contains("कि")));
    }

    #[test]
    fn nested_ordered_lists_number_in_letters_then_roman() {
        assert_eq!(
            rows("1. one\n   1. sub a\n   2. sub b\n      1. deep\n      2. deeper\n2. two", 80),
            ["1. one", "   a. sub a", "   b. sub b", "      i. deep", "      ii. deeper", "2. two"]
        );
        assert_eq!(rows("- a\n  - b\n    - c\n      1. d", 80), ["- a", "  - b", "    - c", "      1. d"]);
        assert_eq!(rows("1. x\n   27. y", 80), ["1. x", "   aa. y"]);
        assert_eq!(rows("1. x\n   0. y\n   1. z", 80), ["1. x", "   0. y", "   1. z"]);
        assert_eq!(rows("- a\n  - b\n    3998. x\n    3999. y\n    4000. z", 80), ["- a", "  - b", "    3998. x", "    3999. y", "    4000. z"]);
        assert_eq!(rows("- a\n  - b\n    3997. x\n    3998. y", 80), ["- a", "  - b", "    mmmcmxcvii. x", "    mmmcmxcviii. y"]);
        assert_eq!((letters(1), letters(26), letters(27), letters(703)), ("a".into(), "z".into(), "aa".into(), "aaa".into()));
        assert_eq!((roman(4), roman(9), roman(14), roman(3999)), ("iv".into(), "ix".into(), "xiv".into(), "mmmcmxcix".into()));
    }

    #[test]
    fn list_items_number_from_the_first_and_nest_under_their_marker() {
        assert_eq!(rows("1. a\n1. b\n1. c", 80), ["1. a", "2. b", "3. c"]);
        assert_eq!(rows("3. a\n9. b", 80), ["3. a", "4. b"]);
        assert_eq!(rows("1. a\n1) b", 80), ["1. a", "1. b"]);
        assert_eq!(rows("1. a\n  - b", 80), ["1. a", "- b"]);
        assert_eq!(rows("10. a\n    - b", 80), ["10. a", "    - b"]);
        assert_eq!(rows("- item\ncontinued", 80), ["- item", "  continued"]);
        assert_eq!(rows("1. step\n\n      detail", 80), ["1. step", "", "   detail"]);
        assert_eq!(rows("- item\n\nafter", 80), ["- item", "", "after"]);
        assert_eq!(rows("- [x] done\n- [ ] todo\n- [X] upper", 80), ["- [x] done", "- [ ] todo", "- [x] upper"]);
    }

    #[test]
    fn a_streaming_reply_keeps_a_third_level_list_open_until_it_ends() {
        let theme = Theme::for_name("dark");
        set_columns(80);
        let reply = "- a\n  - b\n    3998. x\n    3999. y\n    4000. z\n\ndone\n";
        let mut progress = Progress::new();
        for end in reply.match_indices('\n').map(|(at, _)| at + 1) {
            let tail = render_streaming(&reply[..end], &theme, false, &mut progress);
            let mut all = progress.rows().to_vec();
            all.extend(tail);
            assert_eq!(all, render(&reply[..end], &theme, false), "at {end}");
        }
    }

    #[test]
    fn strikethrough_draws_where_the_terminal_supports_it() {
        let parts = |text: &str, on: bool| -> (String, String) {
            let spans = inline_spans(text, &struck(on));
            let all = spans.iter().map(|span| span.content.as_ref()).collect();
            let crossed = spans.iter().filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT)).map(|span| span.content.as_ref()).collect();
            (all, crossed)
        };
        assert_eq!(parts("a ~~gone~~ b", true), ("a gone b".into(), "gone".into()));
        assert_eq!(parts("a ~~gone~~ b", false), ("a ~~gone~~ b".into(), String::new()));
        assert_eq!(parts("~one~", true), ("one".into(), "one".into()));
        for literal in ["~~~x~~~", "~~ x~~", "~~a~", "~/path and ~user", "x ~~y ~~"] {
            assert_eq!(parts(literal, true), (literal.to_string(), String::new()), "{literal}");
        }
        let spans = inline_spans("~~**b** c~~", &struck(true));
        let bold = spans.iter().find(|span| span.content == "b").expect("b");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD | Modifier::CROSSED_OUT));
        let spans = inline_spans("~~**b**~~", &struck(false));
        assert_eq!(spans.iter().map(|span| span.content.as_ref()).collect::<String>(), "~~b~~");
    }

    #[test]
    fn strikethrough_terminals_are_the_reference_list() {
        let with = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect();
            strikethrough_terminal(&move |key: &str| pairs.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone()))
        };
        assert!(!with(&[]));
        assert!(with(&[("TERM_PROGRAM", "iTerm.app")]));
        assert!(with(&[("TERM", "xterm-kitty")]));
        assert!(with(&[("TERM", "xterm-ghostty")]));
        assert!(with(&[("VTE_VERSION", "6800")]));
        assert!(!with(&[("VTE_VERSION", "4399")]));
        assert!(with(&[("WT_SESSION", "x")]));
        assert!(!with(&[("TERM_PROGRAM", "Apple_Terminal"), ("KITTY_WINDOW_ID", "1")]));
        assert!(with(&[("CLAUDE_CODE_FORCE_STRIKETHROUGH", "1"), ("TERM", "linux")]));
        let none = Theme::for_name_with_color_level("dark", 0);
        assert!(!none.strikethrough);
    }

    #[test]
    fn headings_stand_a_blank_row_above_what_follows() {
        assert_eq!(rows("# Title\nbody", 80), ["Title", "", "body"]);
        assert_eq!(rows("## A\n\nb", 80), ["A", "", "b"]);
        assert_eq!(rows("# A\n- item", 80), ["A", "", "- item"]);
        assert_eq!(rows("# A\n| a |\n|---|", 80)[..3], ["A", "", "┌─────┐"]);
        assert_eq!(rows("para\n## Next ##\nmore", 80), ["para", "Next", "", "more"]);
        assert_eq!(rows("#tag\n    # code", 80), ["#tag", "    # code"]);
        let theme = Theme::for_name("dark");
        let lines = render("## **Bold** `code`", &theme, false);
        let code = lines[0].0.spans.iter().find(|span| span.content == "code").expect("code");
        assert_eq!(code.style.fg, Some(theme.code));
        assert!(code.style.add_modifier.contains(Modifier::BOLD));
        assert!(lines[0].0.spans.iter().all(|span| !span.content.contains('*')));
    }

    #[test]
    fn the_colour_diff_palette_is_rgb_at_truecolor() {
        let at = |name: &str, level: u8| {
            let theme = Theme::for_name_with_color_level(name, level);
            [theme.diff_added_fg, theme.diff_added_bg, theme.diff_added_word_bg, theme.diff_removed_fg, theme.diff_removed_bg, theme.diff_removed_word_bg]
        };
        let rgb = Color::Rgb;
        assert_eq!(at("dark", 3), [rgb(80, 200, 80), rgb(2, 40, 0), rgb(4, 71, 0), rgb(220, 90, 90), rgb(61, 1, 0), rgb(92, 2, 0)]);
        assert_eq!(at("dark", 2), [77, 22, 28, 167, 52, 52].map(Color::Indexed));
        assert_eq!(at("light", 3), [rgb(36, 138, 61), rgb(220, 255, 220), rgb(178, 255, 178), rgb(207, 34, 46), rgb(255, 220, 220), rgb(255, 199, 199)]);
        assert_eq!(at("light", 2), [29, 194, 157, 160, 224, 224].map(Color::Indexed));
        assert_eq!(at("light-daltonized", 3), [rgb(36, 87, 138), rgb(219, 237, 255), rgb(179, 217, 255), rgb(207, 34, 46), rgb(255, 220, 220), rgb(255, 199, 199)]);
        assert_eq!(at("light-daltonized", 2), [24, 195, 153, 160, 224, 224].map(Color::Indexed));
        assert_eq!(at("dark-daltonized", 3), [rgb(81, 160, 200), rgb(0, 27, 41), rgb(0, 48, 71), rgb(220, 90, 90), rgb(61, 1, 0), rgb(92, 2, 0)]);
        assert_eq!(at("dark-daltonized", 2), [74, 17, 24, 167, 52, 52].map(Color::Indexed));
        for name in ["light-ansi", "dark-ansi"] {
            let theme = Theme::for_name_with_color_level(name, 3);
            assert_eq!((theme.diff_added_fg, theme.diff_removed_fg), (Color::LightGreen, Color::LightRed), "{name}");
        }
    }

    #[test]
    fn every_theme_token_has_a_slot() {
        let dark = Theme::for_name_with_color_level("dark", 3);
        assert_eq!(dark.tokens.selection_bg, Color::Rgb(38, 79, 120));
        assert_eq!(Theme::for_name_with_color_level("dark", 2).tokens.selection_bg, Color::Indexed(66));
        assert_eq!(Theme::for_name_with_color_level("light", 3).tokens.selection_bg, Color::Rgb(180, 213, 255));
        assert_eq!(Theme::for_name_with_color_level("light", 2).tokens.selection_bg, Color::Indexed(189));
        assert_eq!(Theme::for_name_with_color_level("dark-ansi", 3).tokens.selection_bg, Color::Blue);
        assert_eq!(Theme::for_name_with_color_level("light-ansi", 3).tokens.selection_bg, Color::Cyan);
        assert_eq!(Theme::for_name_with_color_level("light", 3).tokens.inverse_text, Color::Rgb(255, 255, 255));
        let custom = Theme::custom_with_color_level("dark", &[("selectionBg".into(), "#010203".into()), ("rate_limit_fill".into(), "ansi:red".into()), ("fastModeShimmer".into(), "ansi256(42)".into())], 3);
        assert_eq!(custom.tokens.selection_bg, Color::Rgb(1, 2, 3));
        assert_eq!(custom.tokens.rate_limit_fill, Color::Red);
        assert_eq!(custom.tokens.fast_mode_shimmer, Color::Indexed(42));
        for key in crate::theme_custom::KEYS {
            let mut tokens = dark.tokens;
            let slot = tokens.set(key, Color::Indexed(1));
            let theme_field = matches!(
                key,
                "claude" | "suggestion" | "claudeShimmer" | "text" | "inactive" | "permission" | "success" | "error" | "warning"
                    | "promptBorder" | "bashBorder" | "userMessageBackground" | "clawd_background" | "clawd_body" | "subtle"
                    | "diffAdded" | "diffRemoved" | "diffAddedWord" | "diffRemovedWord" | "diffAddedDimmed" | "diffRemovedDimmed"
                    | "autoAccept" | "planMode"
            ) || key.starts_with("rainbow_");
            assert!(slot || theme_field, "{key} has no slot");
        }
    }
}
