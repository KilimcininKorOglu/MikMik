//! The theme of the screen: its colors, its tokens and the logo.

use std::io::IsTerminal;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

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
pub enum ContextPalette {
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

    pub fn set_raw(&mut self, key: &str, value: &str) {
        if let Some(index) = FADE_KEYS.iter().position(|candidate| *candidate == key) {
            self.fade[index] = rgb_of(value);
        }
    }

    pub fn rgb(&self, (r, g, b): (u8, u8, u8)) -> Color {
        if self.truecolor { Color::Rgb(r, g, b) } else { color(r, g, b) }
    }

    pub fn set(&mut self, key: &str, color: Color) -> bool {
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
    pub context_palette: ContextPalette,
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

    pub fn custom_with_color_level(base: &str, overrides: &[(String, String)], color_level: u8) -> Theme {
        let mut theme = Self::for_name_with_color_level(base, color_level);
        crate::theme_custom::apply(&mut theme, overrides, color_level >= 3);
        theme
    }

    pub fn color_value(value: &str) -> Option<Color> {
        crate::theme_custom::color_of(value, Self::color_level() >= 3)
    }

    pub fn for_name_with_color_level(name: &str, color_level: u8) -> Theme {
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

pub fn strikethrough_terminal(env: &dyn Fn(&str) -> Option<String>) -> bool {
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

pub fn diff_256(r: u8, g: u8, b: u8) -> u8 {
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
