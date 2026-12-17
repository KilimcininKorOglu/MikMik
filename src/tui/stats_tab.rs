use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bun_width::StringWidth;
use chrono::{Datelike, Local, NaiveDate};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;
use super::stats_data::{self, Day, Range, Stats, Usage};
use crate::keybindings as kb;

const POLICY: &str = "allow_stats_transcript_scan";
const HIPAA_REASON: &str =
    "Not shown under your organization's policy: these stats are built by scanning the session transcripts saved on this machine.";
const HEAT: Color = Color::Rgb(0xda, 0x77, 0x56);
const COPY_NOTE: Duration = Duration::from_secs(2);

fn allowed() -> Result<(), String> {
    if crate::policy_limits::allowed(POLICY) {
        return Ok(());
    }
    if crate::policy_limits::deny_kind(POLICY) == Some(crate::policy_limits::DenyKind::OrgDenied)
        && crate::policy_limits::tainted("hipaa")
    {
        return Err(HIPAA_REASON.into());
    }
    let (label, verb) = crate::policy_limits::label(POLICY);
    Err(crate::policy_limits::denied_reason(POLICY, label, verb, None).unwrap_or_else(|| format!("{label} {verb} unavailable right now.")))
}

fn plain_console() -> bool {
    crate::runtime_env::var("TERM").as_deref() == Ok("linux")
}

fn star() -> &'static str {
    if plain_console() { "\u{2736}" } else { "\u{2605}" }
}

fn circle() -> &'static str {
    if plain_console() { "( )" } else { "\u{25ef}" }
}

fn cross() -> &'static str {
    if plain_console() { "\u{d7}" } else { "\u{2718}" }
}

const BULLET: &str = "\u{25cf}";

fn count(value: f64) -> String {
    if value.fract() == 0.0 && value >= 0.0 && value < 1000.0 {
        return format!("{}", value as i64);
    }
    if value.fract() == 0.0 && (1000.0..100_000_000_000_000.0).contains(&value) {
        let mut unit = 1000.0;
        for suffix in ['k', 'm', 'b', 't'] {
            let tenths = ((value * 10.0 + unit / 2.0) / unit).floor();
            if tenths < 10_000.0 {
                return format!("{}.{}{suffix}", (tenths / 10.0).floor(), tenths % 10.0);
            }
            unit *= 1000.0;
        }
    }
    let rounded = (value * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 { format!("{}", rounded as i64) } else { format!("{rounded}") }
}

fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e21 { format!("{}", value as i64) } else { format!("{value}") }
}

fn percent(share: f64) -> String {
    let value = share * 100.0;
    if value > 0.0 && value < 0.05 {
        return "<0.1%".into();
    }
    if value < 0.95 {
        let tenth = (value * 10.0).round() / 10.0;
        return if tenth.fract() == 0.0 { format!("{}%", tenth as i64) } else { format!("{tenth}%") };
    }
    format!("{}%", value.round() as i64)
}

fn duration(ms: f64) -> String {
    super::bash_footer::duration_text(ms.max(0.0) as u64, false)
}

fn model_name(model: &str) -> String {
    let shown = crate::model::display(model).unwrap_or_else(|| model.to_string());
    if shown.is_empty() { "unknown model".into() } else { shown }
}

fn days_word(days: f64) -> &'static str {
    if days == 1.0 { "day" } else { "days" }
}

fn short_date(day: &str) -> String {
    NaiveDate::parse_from_str(day, "%Y-%m-%d").map_or_else(|_| "Invalid Date".into(), |date| date.format("%b %-d").to_string())
}

fn ranked(usage: &indexmap::IndexMap<String, Usage>) -> (Vec<(&String, &Usage)>, f64) {
    let mut models: Vec<(&String, &Usage)> = usage.iter().collect();
    models.sort_by(|a, b| b.1.total().partial_cmp(&a.1.total()).unwrap_or(std::cmp::Ordering::Equal));
    let total = models.iter().map(|(_, usage)| usage.total()).sum();
    (models, total)
}

fn breakdown(usage: &indexmap::IndexMap<String, Usage>) -> String {
    let (mut input, mut output, mut read, mut write) = (0.0, 0.0, 0.0, 0.0);
    for usage in usage.values() {
        input += usage.input;
        output += usage.output;
        read += usage.cache_read;
        write += usage.cache_creation;
    }
    format!("Input {} \u{b7} Output {} \u{b7} Cache read {} \u{b7} Cache write {}", count(input), count(output), count(read), count(write))
}

fn cache_line(usage: &Usage) -> String {
    format!("Cache: {} read \u{b7} {} write", count(usage.cache_read), count(usage.cache_creation))
}

const BOOKS: [(&str, f64); 24] = [
    ("The Little Prince", 22000.0),
    ("The Old Man and the Sea", 35000.0),
    ("A Christmas Carol", 37000.0),
    ("Animal Farm", 39000.0),
    ("Fahrenheit 451", 60000.0),
    ("The Great Gatsby", 62000.0),
    ("Slaughterhouse-Five", 64000.0),
    ("Brave New World", 83000.0),
    ("The Catcher in the Rye", 95000.0),
    ("Harry Potter and the Philosopher's Stone", 103000.0),
    ("The Hobbit", 123000.0),
    ("1984", 123000.0),
    ("To Kill a Mockingbird", 130000.0),
    ("Pride and Prejudice", 156000.0),
    ("Dune", 244000.0),
    ("Moby-Dick", 268000.0),
    ("Crime and Punishment", 274000.0),
    ("A Game of Thrones", 381000.0),
    ("Anna Karenina", 468000.0),
    ("Don Quixote", 520000.0),
    ("The Lord of the Rings", 576000.0),
    ("The Count of Monte Cristo", 603000.0),
    ("Les Mis\u{e9}rables", 689000.0),
    ("War and Peace", 730000.0),
];

const PASTIMES: [(&str, f64); 10] = [
    ("a TED talk", 18.0),
    ("an episode of The Office", 22.0),
    ("listening to Abbey Road", 47.0),
    ("a yoga class", 60.0),
    ("a World Cup soccer match", 90.0),
    ("a half marathon (average time)", 120.0),
    ("the movie Inception", 148.0),
    ("watching Titanic", 195.0),
    ("a transatlantic flight", 420.0),
    ("a full night of sleep", 480.0),
];

fn random_index(len: usize) -> usize {
    let bytes = uuid::Uuid::new_v4();
    let value = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap_or_default());
    (value % len as u64) as usize
}

fn fun_fact(stats: &Stats) -> String {
    let mut facts = Vec::new();
    let tokens: f64 = stats.model_usage.values().map(|usage| usage.input + usage.output).sum();
    if tokens > 0.0 {
        for (name, book) in BOOKS.iter().filter(|(_, book)| tokens >= *book) {
            let times = tokens / book;
            if times >= 2.0 {
                facts.push(format!("Your input and output are ~{}x the tokens in {name}", times.floor()));
            } else {
                facts.push(format!("Your input and output are about as many tokens as {name}"));
            }
        }
    }
    if let Some(longest) = stats.longest_session {
        let minutes = longest / 60000.0;
        for (name, length) in PASTIMES {
            let times = minutes / length;
            if times >= 2.0 {
                facts.push(format!("Your longest session is ~{}x longer than {name}", times.floor()));
            }
        }
    }
    if facts.is_empty() {
        return String::new();
    }
    facts.swap_remove(random_index(facts.len()))
}

fn width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

fn truncate(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if width(&spans) <= max {
        return spans;
    }
    let mut out = Vec::new();
    let mut room = max.saturating_sub(1);
    let mut last = Style::default();
    for span in spans {
        last = span.style;
        let mut kept = String::new();
        for ch in span.content.chars() {
            let cell = ch.to_string().width();
            if cell > room {
                room = 0;
                break;
            }
            room -= cell;
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push(Span::styled(kept, span.style));
        }
        if room == 0 {
            break;
        }
    }
    if max > 0 {
        out.push(Span::styled("\u{2026}", last));
    }
    out
}

fn pad(mut spans: Vec<Span<'static>>, to: usize) -> Vec<Span<'static>> {
    let used = width(&spans);
    if used < to {
        spans.push(Span::raw(" ".repeat(to - used)));
    }
    spans
}

fn sgr(style: Style) -> (String, String) {
    let mut open = String::new();
    let mut close = String::new();
    if let Some(color) = style.fg {
        let code = match color {
            Color::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
            Color::Indexed(index) => format!("38;5;{index}"),
            Color::Black => "30".into(),
            Color::Red => "31".into(),
            Color::Green => "32".into(),
            Color::Yellow => "33".into(),
            Color::Blue => "34".into(),
            Color::Magenta => "35".into(),
            Color::Cyan => "36".into(),
            Color::Gray => "37".into(),
            Color::DarkGray => "90".into(),
            Color::LightRed => "91".into(),
            Color::LightGreen => "92".into(),
            Color::LightYellow => "93".into(),
            Color::LightBlue => "94".into(),
            Color::LightMagenta => "95".into(),
            Color::LightCyan => "96".into(),
            Color::White => "97".into(),
            Color::Reset => "39".into(),
        };
        open.push_str(&format!("\x1b[{code}m"));
        close.insert_str(0, "\x1b[39m");
    }
    if style.add_modifier.contains(Modifier::BOLD) {
        open.push_str("\x1b[1m");
        close.insert_str(0, "\x1b[22m");
    }
    if style.add_modifier.contains(Modifier::DIM) {
        open.push_str("\x1b[2m");
        close.insert_str(0, "\x1b[22m");
    }
    (open, close)
}

fn ansi(spans: &[Span<'_>]) -> String {
    spans
        .iter()
        .map(|span| {
            let (open, close) = sgr(span.style);
            format!("{open}{}{close}", span.content)
        })
        .collect()
}

fn quartiles(days: &[Day]) -> Option<(f64, f64, f64)> {
    let mut counts: Vec<f64> = days.iter().map(|day| day.messages).filter(|count| *count > 0.0).collect();
    if counts.is_empty() {
        return None;
    }
    counts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let at = |share: f64| counts[(counts.len() as f64 * share).floor() as usize];
    Some((at(0.25), at(0.5), at(0.75)))
}

fn heat_cell(messages: f64, quartiles: Option<(f64, f64, f64)>) -> Span<'static> {
    let level = match quartiles {
        _ if messages == 0.0 => 0,
        None => 0,
        Some((_, _, high)) if messages >= high => 4,
        Some((_, mid, _)) if messages >= mid => 3,
        Some((low, _, _)) if messages >= low => 2,
        Some(_) => 1,
    };
    match level {
        1 => Span::styled("\u{2591}", Style::default().fg(HEAT)),
        2 => Span::styled("\u{2592}", Style::default().fg(HEAT)),
        3 => Span::styled("\u{2593}", Style::default().fg(HEAT)),
        4 => Span::styled("\u{2588}", Style::default().fg(HEAT)),
        _ => Span::styled("\u{b7}", Style::default().fg(Color::DarkGray)),
    }
}

fn heatmap(days: &[Day], terminal_width: usize, today: NaiveDate) -> Vec<Line<'static>> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let weeks = (terminal_width as i64 - 4).clamp(10, 52) as usize;
    let by_date: HashMap<&str, &Day> = days.iter().map(|day| (day.date.as_str(), day)).collect();
    let quartiles = quartiles(days);
    let sunday = today - chrono::Duration::days(i64::from(today.weekday().num_days_from_sunday()));
    let start = sunday - chrono::Duration::days((weeks as i64 - 1) * 7);
    let mut grid: Vec<Vec<Span<'static>>> = vec![Vec::with_capacity(weeks); 7];
    let mut months: Vec<u32> = Vec::new();
    let mut last_month = None;
    let mut date = start;
    for _ in 0..weeks {
        for (weekday, row) in grid.iter_mut().enumerate() {
            if date > today {
                row.push(Span::raw(" "));
                date += chrono::Duration::days(1);
                continue;
            }
            if weekday == 0 && last_month != Some(date.month0()) {
                months.push(date.month0());
                last_month = Some(date.month0());
            }
            let key = date.format("%Y-%m-%d").to_string();
            let messages = by_date.get(key.as_str()).map_or(0.0, |day| day.messages);
            row.push(heat_cell(messages, quartiles));
            date += chrono::Duration::days(1);
        }
    }
    let mut out = Vec::new();
    let slot = weeks / months.len().max(1);
    let labels: String = months.iter().map(|month| format!("{:<slot$}", MONTHS[*month as usize])).collect();
    out.push(Line::from(format!("    {labels}")));
    for (weekday, row) in grid.into_iter().enumerate() {
        let label = if [1, 3, 5].contains(&weekday) { format!("{:<3}", WEEKDAYS[weekday]) } else { "   ".into() };
        let mut spans = vec![Span::raw(format!("{label} "))];
        spans.extend(row);
        out.push(Line::from(spans));
    }
    out.push(Line::default());
    let block = |glyph: &'static str| Span::styled(glyph, Style::default().fg(HEAT));
    out.push(Line::from(vec![
        Span::raw("    Less "),
        block("\u{2591}"),
        Span::raw(" "),
        block("\u{2592}"),
        Span::raw(" "),
        block("\u{2593}"),
        Span::raw(" "),
        block("\u{2588}"),
        Span::raw(" More"),
    ]))
    ;
    out
}

const CHART: [&str; 10] = ["\u{253c}", "\u{2524}", "\u{2576}", "\u{2574}", "\u{2500}", "\u{2570}", "\u{256d}", "\u{256e}", "\u{256f}", "\u{2502}"];

fn axis_label(value: f64) -> String {
    let text = if value >= 999_950_000.0 {
        format!("{:.1}B", value / 1e9)
    } else if value >= 1e6 {
        format!("{:.1}M", value / 1e6)
    } else if value >= 1000.0 {
        format!("{:.0}k", value / 1000.0)
    } else {
        format!("{value:.0}")
    };
    format!("{text:>6}")
}

#[derive(Clone)]
enum Cell {
    Text(String),
    Mark(&'static str, Color),
}

fn line_chart(series: &[Vec<f64>], height: f64, colors: &[Color]) -> Vec<Line<'static>> {
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut longest = 0;
    for values in series {
        longest = longest.max(values.len());
        for value in values.iter().filter(|value| value.is_finite()) {
            min = min.min(*value);
            max = max.max(*value);
        }
    }
    if !(min <= max) {
        return Vec::new();
    }
    let range = max - min;
    let scale = if range == 0.0 { 1.0 } else { height / range };
    let top = (max * scale).round() as i64;
    let rows = (top - (min * scale).round() as i64) as usize;
    let row_width = 4 + longest;
    let mut grid = vec![Cell::Text(" ".into()); (rows + 1) * row_width];
    for row in 0..=rows {
        let value = if rows > 0 { max - row as f64 * range / rows as f64 } else { top as f64 };
        let label = axis_label(value);
        let slot = row * row_width + 1 + 3usize.saturating_sub(label.len());
        grid[slot] = Cell::Text(label);
        grid[row * row_width + 3] = Cell::Text(CHART[if row as i64 + top == rows as i64 { 0 } else { 1 }].into());
    }
    for (index, values) in series.iter().enumerate() {
        let color = colors[index % colors.len()];
        let mut previous: i64 = -1;
        for (column, value) in values.iter().enumerate() {
            let at = if value.is_finite() { (top - (value * scale).round() as i64) * row_width as i64 + 3 } else { -1 };
            let put = |grid: &mut Vec<Cell>, offset: i64, glyph: &'static str| {
                if let Some(cell) = usize::try_from(offset + column as i64).ok().and_then(|slot| grid.get_mut(slot)) {
                    *cell = Cell::Mark(glyph, color);
                }
            };
            if at == -1 || previous == -1 {
                if at != previous {
                    let glyph = CHART[if column == 0 { 0 } else if at == -1 { 3 } else { 2 }];
                    put(&mut grid, at.max(previous), glyph);
                }
            } else if at == previous {
                put(&mut grid, at, CHART[4]);
            } else {
                let step = if at > previous { row_width as i64 } else { -(row_width as i64) };
                put(&mut grid, previous, if step > 0 { CHART[7] } else { CHART[8] });
                let mut cursor = previous + step;
                while cursor != at {
                    put(&mut grid, cursor, CHART[9]);
                    cursor += step;
                }
                put(&mut grid, at, if step > 0 { CHART[5] } else { CHART[6] });
            }
            previous = at;
        }
    }
    grid.chunks(row_width)
        .map(|row| {
            Line::from(
                row.iter()
                    .skip(1)
                    .map(|cell| match cell {
                        Cell::Text(text) => Span::raw(text.clone()),
                        Cell::Mark(glyph, color) => Span::styled(*glyph, Style::default().fg(*color)),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

fn axis_dates(points: &[&(String, indexmap::IndexMap<String, f64>)], indent: usize) -> String {
    if points.is_empty() {
        return String::new();
    }
    let labels = (points.len() / 8).clamp(2, 4);
    let step = (points.len() as i64 - 6).div_euclid((labels - 1) as i64);
    let step = if step == 0 { 1 } else { step };
    let mut out = " ".repeat(indent);
    let mut cursor: i64 = 0;
    for index in 0..labels {
        let at = (index as i64 * step).min(points.len() as i64 - 1).max(0);
        let label = short_date(&points[at as usize].0);
        let gap = (at - cursor).max(1);
        out.push_str(&" ".repeat(gap as usize));
        out.push_str(&label);
        cursor = at + label.len() as i64;
    }
    out
}

struct Chart {
    lines: Vec<Line<'static>>,
    legend: Vec<(String, Color)>,
    dates: String,
}

fn token_chart(days: &[(String, indexmap::IndexMap<String, f64>)], models: &[&String], columns: usize, theme: &Theme) -> Option<Chart> {
    if days.len() < 2 || models.is_empty() {
        return None;
    }
    const INDENT: usize = 7;
    let span = (columns as i64 - INDENT as i64).clamp(20, 52) as usize;
    let points: Vec<&(String, indexmap::IndexMap<String, f64>)> = if days.len() >= span {
        days[days.len() - span..].iter().collect()
    } else {
        let repeat = span / days.len();
        days.iter().flat_map(|day| std::iter::repeat_n(day, repeat)).collect()
    };
    let palette = [theme.suggestion, theme.success, theme.warning];
    let mut series = Vec::new();
    let mut legend = Vec::new();
    for model in models.iter().take(3) {
        let values: Vec<f64> = points.iter().map(|(_, by_model)| by_model.get(*model).copied().unwrap_or(0.0)).collect();
        if values.iter().any(|value| *value > 0.0) {
            series.push(values);
            legend.push((model_name(model), palette[(series.len() - 1) % palette.len()]));
        }
    }
    if series.is_empty() {
        return None;
    }
    Some(Chart { lines: line_chart(&series, 8.0, &palette[..series.len()]), legend, dates: axis_dates(&points, INDENT) })
}

#[derive(Clone)]
enum Load {
    Pending,
    Ready(Arc<Stats>, String),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Models,
}

#[derive(Default)]
struct CopyNote {
    text: Option<String>,
    until: Option<Instant>,
}

struct Inner {
    allowed: Result<(), String>,
    all: Arc<Mutex<Load>>,
    ranges: HashMap<Range, Arc<Mutex<Load>>>,
    range: Range,
    pending: Option<Range>,
    page: Page,
    header_focused: bool,
    model_offset: usize,
    copy: Arc<Mutex<CopyNote>>,
}

pub(crate) enum Key {
    Handled,
    ToSettingsTabs,
    Ignored,
}

pub(crate) struct StatsView(Mutex<Inner>);

fn spawn_load(range: Range) -> Arc<Mutex<Load>> {
    let slot = Arc::new(Mutex::new(Load::Pending));
    let target = slot.clone();
    std::thread::spawn(move || {
        let loaded = match stats_data::load_stats(range) {
            Ok(stats) => {
                let fact = fun_fact(&stats);
                Load::Ready(Arc::new(stats), fact)
            }
            Err(error) => Load::Failed(error),
        };
        *target.lock().unwrap_or_else(|error| error.into_inner()) = loaded;
    });
    slot
}

fn read(slot: &Arc<Mutex<Load>>) -> Load {
    slot.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

impl Default for StatsView {
    fn default() -> Self {
        StatsView::open()
    }
}

impl StatsView {
    pub(crate) fn open() -> StatsView {
        let allowed = allowed();
        let all = if allowed.is_ok() { spawn_load(Range::All) } else { Arc::new(Mutex::new(Load::Pending)) };
        StatsView(Mutex::new(Inner {
            allowed,
            all,
            ranges: HashMap::new(),
            range: Range::All,
            pending: None,
            page: Page::Overview,
            header_focused: false,
            model_offset: 0,
            copy: Arc::new(Mutex::new(CopyNote::default())),
        }))
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn enter(&self) {
        self.inner().header_focused = true;
    }

    pub(crate) fn ups_to_settings_tabs(&self) -> usize {
        let mut inner = self.inner();
        inner.settle();
        inner.ups_to_header() + 1
    }

    pub(crate) fn key(&self, key: KeyEvent, theme: &Theme) -> Key {
        let mut inner = self.inner();
        inner.settle();
        let shown = inner.shown();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('s') {
            if let Some((stats, _)) = &shown {
                copy(stats, inner.page, theme, inner.copy.clone());
            }
            return Key::Handled;
        }
        if key.code == KeyCode::Char('r') && !ctrl {
            inner.cycle();
            return Key::Handled;
        }
        if inner.header_focused {
            return match key.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                    inner.page = if inner.page == Page::Overview { Page::Models } else { Page::Overview };
                    Key::Handled
                }
                KeyCode::Down => {
                    if shown.is_some() {
                        inner.header_focused = false;
                    }
                    Key::Handled
                }
                KeyCode::Up => {
                    inner.header_focused = false;
                    Key::ToSettingsTabs
                }
                _ => Key::Ignored,
            };
        }
        let models = shown.map_or(0, |(stats, _)| stats.model_usage.len());
        match key.code {
            KeyCode::Up => {
                if inner.page == Page::Models && models > 0 && inner.offset(models) > 0 {
                    inner.model_offset = inner.offset(models).saturating_sub(2);
                } else {
                    inner.header_focused = true;
                }
                Key::Handled
            }
            KeyCode::Down => {
                if inner.page == Page::Models && models > 4 && inner.offset(models) < models - 4 {
                    inner.model_offset = inner.offset(models) + 2;
                }
                Key::Handled
            }
            _ => Key::Ignored,
        }
    }

    pub(crate) fn lines(&self, width: usize, rows: usize, settings_focused: bool, theme: &Theme) -> Vec<Line<'static>> {
        let mut inner = self.inner();
        inner.settle();
        let columns = crossterm::terminal::size().map_or(width, |(columns, _)| columns as usize);
        let content = width.saturating_sub(4);
        let mut body: Vec<Vec<Span<'static>>> = Vec::new();
        let mut hints: Vec<String> = Vec::new();
        match &inner.allowed {
            Err(reason) => {
                for row in super::misc_panels::wrap(reason, content.max(1)) {
                    body.push(vec![Span::styled(row, theme.dim_style())]);
                }
            }
            Ok(()) => match read(&inner.all) {
                Load::Pending => body.push(vec![
                    Span::raw(format!("{} ", super::spinner_glyph())),
                    Span::raw("Loading your Claude Code stats\u{2026}"),
                ]),
                Load::Failed(message) => {
                    hints = inner.hints(false, settings_focused);
                    body.push(vec![
                        Span::styled(format!("{} ", cross()), Style::default().fg(theme.error)),
                        Span::styled("Couldn't load stats", Style::default().fg(theme.error)),
                    ]);
                    body.push(vec![Span::raw("  "), Span::styled(message, theme.dim_style())]);
                }
                Load::Ready(all, _) if all.total_sessions == 0.0 => {
                    hints = inner.hints(false, settings_focused);
                    body.push(vec![Span::styled("No stats yet", theme.dim_style())]);
                    body.push(vec![Span::styled("Stats appear after your first conversation", theme.dim_style())]);
                }
                Load::Ready(all, all_fact) => {
                    let (stats, fact) = inner.shown().unwrap_or((all.clone(), all_fact));
                    hints = inner.hints(true, settings_focused);
                    body.push(inner.page_tabs(theme, settings_focused));
                    body.push(Vec::new());
                    let selector = inner.selector(theme);
                    let page = match inner.page {
                        Page::Overview => overview(&stats, &all, &fact, inner.range, selector, content, columns, theme),
                        Page::Models => models_page(&stats, selector, inner.offset(stats.model_usage.len()), columns, theme),
                    };
                    body.extend(page);
                }
            },
        }
        let mut out: Vec<Line<'static>> = body
            .into_iter()
            .map(|spans| if spans.is_empty() { Line::default() } else { Line::from([vec![Span::raw("  ")], spans].concat()) })
            .collect();
        out.push(Line::default());
        let note = inner.copy_note();
        let footer = match note {
            Some(note) => note,
            None => {
                hints.push(kb::hint("confirm:no", "Settings", "Esc", "close"));
                kb::byline(&hints)
            }
        };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(footer, theme.dim_style())]));
        let floor = rows.saturating_sub(4).clamp(8, 31).max(8);
        while out.len() < floor {
            out.push(Line::default());
        }
        out
    }
}

impl Inner {
    fn settle(&mut self) {
        let Some(pending) = self.pending else { return };
        let done = match pending {
            Range::All => true,
            range => self.ranges.get(&range).is_none_or(|slot| !matches!(read(slot), Load::Pending)),
        };
        if done {
            if let Some(slot) = self.ranges.get(&pending) {
                if matches!(read(slot), Load::Failed(_)) {
                    self.ranges.remove(&pending);
                }
            }
            self.range = pending;
            self.pending = None;
        }
    }

    fn shown(&self) -> Option<(Arc<Stats>, String)> {
        let all = match read(&self.all) {
            Load::Ready(all, fact) => Some((all, fact)),
            _ => None,
        };
        if self.range == Range::All {
            return all;
        }
        match self.ranges.get(&self.range).map(read) {
            Some(Load::Ready(stats, fact)) => Some((stats, fact)),
            _ => all,
        }
    }

    fn cycle(&mut self) {
        let from = self.pending.unwrap_or(self.range);
        let next = from.next();
        if next != Range::All && !self.ranges.contains_key(&next) {
            if self.allowed.is_err() {
                return;
            }
            self.ranges.insert(next, spawn_load(next));
        }
        self.pending = Some(next);
        self.settle();
    }

    fn offset(&self, models: usize) -> usize {
        self.model_offset.min(models.saturating_sub(4))
    }

    fn copy_note(&self) -> Option<String> {
        let mut note = self.copy.lock().unwrap_or_else(|error| error.into_inner());
        if note.until.is_some_and(|until| Instant::now() >= until) {
            *note = CopyNote::default();
        }
        note.text.clone()
    }

    fn hints(&self, data: bool, settings_focused: bool) -> Vec<String> {
        if self.header_focused || settings_focused {
            let mut hints = Vec::new();
            if data {
                hints.push(kb::key_hint("down", "navigate"));
            }
            let previous = kb::hint_chord("tabs:previous", "Tabs").unwrap_or_else(|| "left".to_string());
            let next = kb::hint_chord("tabs:next", "Tabs").unwrap_or_else(|| "right".to_string());
            let tabs = kb::chord_hint(&[&previous, &next], "switch", false);
            if !tabs.is_empty() {
                hints.push(tabs);
            }
            return hints;
        }
        let mut hints = vec![kb::key_hint("up", "navigate")];
        if data {
            hints.push(kb::key_hint("r", "cycle dates"));
            hints.push(kb::key_hint("ctrl+s", "copy"));
        }
        hints
    }

    fn ups_to_header(&self) -> usize {
        if self.header_focused {
            return 0;
        }
        let models = self.shown().map_or(0, |(stats, _)| stats.model_usage.len());
        let scrolls = if self.page == Page::Models && models > 0 { self.offset(models).div_ceil(2) } else { 0 };
        scrolls + 1
    }

    fn page_tabs(&self, theme: &Theme, settings_focused: bool) -> Vec<Span<'static>> {
        let lead = if settings_focused { super::hit::presses(KeyCode::Down, 1) } else { super::hit::presses(KeyCode::Up, self.ups_to_header()) };
        let mut spans = Vec::new();
        for (index, (page, title)) in [(Page::Overview, "Overview"), (Page::Models, "Models")].into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
            }
            let mut keys = lead.clone();
            if page != self.page {
                keys.push(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
            }
            spans.push(super::hit::tab(title, page == self.page, self.header_focused, theme.accent, theme, Some(keys)));
        }
        spans
    }

    fn selector(&self, theme: &Theme) -> Vec<Span<'static>> {
        let chosen = self.pending.unwrap_or(self.range);
        let mut spans = Vec::new();
        for (index, range) in Range::ORDER.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(" \u{b7} ", theme.dim_style()));
            }
            let style = if range == chosen { Style::default().fg(theme.accent).add_modifier(Modifier::BOLD) } else { theme.dim_style() };
            spans.push(Span::styled(range.label(), style));
        }
        if self.pending.is_some() {
            spans.push(Span::raw(" "));
            spans.push(Span::raw(super::spinner_glyph()));
        }
        spans
    }
}

fn stat(label: &str, value: Option<String>, bold: bool, tail: Vec<Span<'static>>, theme: &Theme) -> Vec<Span<'static>> {
    let Some(value) = value.filter(|value| !value.is_empty()) else { return Vec::new() };
    let mut style = Style::default().fg(theme.accent);
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    let mut spans = vec![Span::raw(format!("{label}: ")), Span::styled(value, style)];
    spans.extend(tail);
    truncate(spans, 28)
}

fn pair(left: Vec<Span<'static>>, right: Vec<Span<'static>>) -> Vec<Span<'static>> {
    if right.is_empty() {
        return left;
    }
    let mut row = pad(left, 28);
    row.push(Span::raw("    "));
    row.extend(right);
    row
}

fn streak(label: &str, days: u64, theme: &Theme) -> Vec<Span<'static>> {
    stat(label, Some(days.to_string()), true, vec![Span::raw(format!(" {}", days_word(days as f64)))], theme)
}

#[allow(clippy::too_many_arguments)]
fn overview(
    stats: &Stats,
    all: &Stats,
    fact: &str,
    range: Range,
    selector: Vec<Span<'static>>,
    content: usize,
    columns: usize,
    theme: &Theme,
) -> Vec<Vec<Span<'static>>> {
    let mut parts: Vec<Vec<Vec<Span<'static>>>> = Vec::new();
    if !all.daily_activity.is_empty() {
        let today = Local::now().date_naive();
        parts.push(heatmap(&all.daily_activity, columns, today).into_iter().map(|line| line.spans).collect());
    }
    parts.push(vec![selector]);
    let (models, total) = ranked(&stats.model_usage);
    parts.push(vec![pair(
        stat("Favorite model", models.first().map(|(model, _)| model_name(model)), true, Vec::new(), theme),
        stat("Total tokens", Some(count(total)), false, Vec::new(), theme),
    )]);
    let shown_days = match range {
        Range::Week => 7.0,
        Range::Month => 30.0,
        Range::All => stats.total_days,
    };
    let mut list = vec![
        pair(
            stat("Sessions", Some(count(stats.total_sessions)), false, Vec::new(), theme),
            stat("Longest session", stats.longest_session.map(duration), false, Vec::new(), theme),
        ),
        pair(
            stat("Active days", Some(stats.active_days.to_string()), false, vec![Span::styled(format!("/{}", js_number(shown_days)), theme.dim_style())], theme),
            streak("Longest streak", stats.longest_streak, theme),
        ),
        pair(
            stat("Most active day", stats.peak_day.as_deref().map(short_date), false, Vec::new(), theme),
            streak("Current streak", all.current_streak, theme),
        ),
    ];
    if total > 0.0 {
        list.push(truncate(vec![Span::styled(breakdown(&stats.model_usage), theme.dim_style())], content));
    }
    parts.push(list);
    if !fact.is_empty() {
        parts.push(vec![vec![Span::styled(fact.to_string(), Style::default().fg(theme.suggestion))]]);
    }
    let mut out = vec![Vec::new()];
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            out.push(Vec::new());
        }
        out.extend(part);
    }
    out
}

fn model_card(model: &str, usage: &Usage, total: f64, theme: &Theme) -> Vec<Vec<Span<'static>>> {
    let share = percent(if total > 0.0 { usage.total() / total } else { 0.0 });
    vec![
        truncate(
            vec![
                Span::raw(format!("{BULLET} ")),
                Span::styled(model_name(model), Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(format!(" ({share})"), theme.dim_style()),
            ],
            36,
        ),
        truncate(vec![Span::styled(format!("  In: {} \u{b7} Out: {}", count(usage.input), count(usage.output)), theme.dim_style())], 36),
        truncate(vec![Span::styled(format!("  {}", cache_line(usage)), theme.dim_style())], 36),
    ]
}

fn models_page(stats: &Stats, selector: Vec<Span<'static>>, offset: usize, columns: usize, theme: &Theme) -> Vec<Vec<Span<'static>>> {
    let (models, total) = ranked(&stats.model_usage);
    if models.is_empty() {
        return vec![vec![Span::styled("No model usage in this period", theme.dim_style())]];
    }
    let names: Vec<&String> = models.iter().map(|(model, _)| *model).collect();
    let mut parts: Vec<Vec<Vec<Span<'static>>>> = Vec::new();
    if let Some(chart) = token_chart(&stats.daily_model_tokens, &names, columns, theme) {
        let mut section = vec![vec![Span::styled("Tokens per day", Style::default().add_modifier(Modifier::BOLD))]];
        section.extend(chart.lines.into_iter().map(|line| line.spans));
        section.push(vec![Span::styled(chart.dates, theme.dim_style())]);
        section.push(legend(&chart.legend, theme));
        parts.push(section);
    }
    parts.push(vec![selector]);
    let visible = &models[offset..(offset + 4).min(models.len())];
    let split = visible.len().div_ceil(2);
    let column = |cards: &[(&String, &Usage)]| -> Vec<Vec<Span<'static>>> {
        cards.iter().flat_map(|(model, usage)| model_card(model, usage, total, theme)).collect()
    };
    let (left, right) = (column(&visible[..split]), column(&visible[split..]));
    let rows = left.len().max(right.len());
    parts.push(
        (0..rows)
            .map(|row| {
                let first = left.get(row).cloned().unwrap_or_default();
                match right.get(row) {
                    Some(second) => {
                        let mut line = pad(first, 36);
                        line.push(Span::raw("    "));
                        line.extend(second.clone());
                        line
                    }
                    None => first,
                }
            })
            .collect(),
    );
    if models.len() > 4 {
        let up = if offset > 0 { "\u{2191}" } else { " " };
        let down = if offset < models.len() - 4 { "\u{2193}" } else { " " };
        let scroll = kb::key_hint("up", "scroll");
        let keys = scroll.split(" to ").next().unwrap_or_default().to_string();
        let both = format!("{keys}/{}", kb::key_hint("down", "scroll").split(" to ").next().unwrap_or_default());
        parts.push(vec![vec![Span::styled(
            format!("{up} {down} {}-{} of {} models ({both} to scroll)", offset + 1, (offset + 4).min(models.len()), models.len()),
            theme.dim_style(),
        )]]);
    }
    let mut out = vec![Vec::new()];
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            out.push(Vec::new());
        }
        out.extend(part);
    }
    out
}

fn legend(entries: &[(String, Color)], theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (model, color)) in entries.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" \u{b7} ", theme.dim_style()));
        }
        spans.push(Span::styled(BULLET, Style::default().fg(*color)));
        spans.push(Span::raw(format!(" {model}")));
    }
    spans
}

fn overview_text(stats: &Stats, theme: &Theme) -> Vec<String> {
    let claude = |text: &str| ansi(&[Span::styled(text.to_string(), Style::default().fg(theme.accent))]);
    let gray = |text: &str| ansi(&[Span::styled(text.to_string(), Style::default().fg(Color::DarkGray))]);
    let row = |left: &str, left_value: &str, right: &str, right_value: &str| {
        let label = format!("{:<18}", format!("{left}:"));
        let gap = 40usize.saturating_sub(label.chars().count() + left_value.encode_utf16().count()).max(2);
        format!("{label}{}{}{:<18}{}", claude(left_value), " ".repeat(gap), format!("{right}:"), claude(right_value))
    };
    let mut out = Vec::new();
    if !stats.daily_activity.is_empty() {
        let today = Local::now().date_naive();
        out.extend(heatmap(&stats.daily_activity, 56, today).iter().map(|line| ansi(&line.spans)));
        out.push(String::new());
    }
    let (models, total) = ranked(&stats.model_usage);
    if let Some((model, _)) = models.first() {
        out.push(row("Favorite model", &model_name(model), "Total tokens", &count(total)));
    }
    out.push(String::new());
    out.push(row("Sessions", &count(stats.total_sessions), "Longest session", &stats.longest_session.map_or_else(|| "N/A".into(), duration)));
    let streak_text = |days: u64| format!("{days} {}", days_word(days as f64));
    out.push(row("Current streak", &streak_text(stats.current_streak), "Longest streak", &streak_text(stats.longest_streak)));
    let peak = stats.peak_hour.map_or_else(|| "N/A".into(), |hour| format!("{hour}:00-{}:00", hour + 1));
    out.push(row("Active days", &format!("{}/{}", stats.active_days, js_number(stats.total_days)), "Peak hour", &peak));
    if total > 0.0 {
        out.push(gray(&breakdown(&stats.model_usage)));
    }
    out.push(String::new());
    out.push(claude(&fun_fact(stats)));
    out.push(gray(&format!("Stats from the last {} {}", js_number(stats.total_days), days_word(stats.total_days))));
    out
}

fn models_text(stats: &Stats, theme: &Theme) -> Vec<String> {
    let gray = Style::default().fg(Color::DarkGray);
    let (models, total) = ranked(&stats.model_usage);
    if models.is_empty() {
        return vec![ansi(&[Span::styled("No model usage data available", gray)])];
    }
    let mut out = Vec::new();
    let names: Vec<&String> = models.iter().map(|(model, _)| *model).collect();
    if let Some(chart) = token_chart(&stats.daily_model_tokens, &names, 80, theme) {
        out.push(ansi(&[Span::styled("Tokens per day", Style::default().add_modifier(Modifier::BOLD))]));
        out.push(chart.lines.iter().map(|line| ansi(&line.spans)).collect::<Vec<_>>().join("\n"));
        out.push(ansi(&[Span::styled(chart.dates, gray)]));
        let legend: Vec<String> =
            chart.legend.iter().map(|(model, color)| format!("{} {model}", ansi(&[Span::styled(BULLET, Style::default().fg(*color))]))).collect();
        out.push(legend.join(" \u{b7} "));
        out.push(String::new());
    }
    let magenta = Style::default().fg(Color::Magenta);
    let favorite = models.first().map(|(model, _)| model_name(model)).unwrap_or_default();
    out.push(format!(
        "{} Favorite: {} \u{b7} {} Total: {} tokens",
        star(),
        ansi(&[Span::styled(favorite, magenta.add_modifier(Modifier::BOLD))]),
        circle(),
        ansi(&[Span::styled(count(total), magenta)]),
    ));
    out.push(String::new());
    for (model, usage) in models.iter().take(3) {
        let share = percent(if total > 0.0 { usage.total() / total } else { 0.0 });
        out.push(format!(
            "{BULLET} {} {}",
            ansi(&[Span::styled(model_name(model), Style::default().add_modifier(Modifier::BOLD))]),
            ansi(&[Span::styled(format!("({share})"), gray)]),
        ));
        let dim = Style::default().add_modifier(Modifier::DIM);
        out.push(ansi(&[Span::styled(format!("  In: {} \u{b7} Out: {}", count(usage.input), count(usage.output)), dim)]));
        out.push(ansi(&[Span::styled(format!("  {}", cache_line(usage)), dim)]));
    }
    out
}

fn visible(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn screenshot_text(stats: &Stats, page: Page, theme: &Theme) -> String {
    let mut rows = match page {
        Page::Overview => overview_text(stats, theme),
        Page::Models => models_text(stats, theme),
    };
    while rows.last().is_some_and(|row| visible(row).trim().is_empty()) {
        rows.pop();
    }
    if let Some(last) = rows.last_mut() {
        let used = visible(last).width();
        let target = if page == Page::Overview { 70 } else { 80 };
        let gap = (target as i64 - used as i64 - 6).max(2) as usize;
        last.push_str(&" ".repeat(gap));
        last.push_str(&ansi(&[Span::styled("/stats", Style::default().fg(Color::DarkGray))]));
    }
    rows.join("\n")
}

fn copy(stats: &Stats, page: Page, theme: &Theme, note: Arc<Mutex<CopyNote>>) {
    let text = screenshot_text(stats, page, theme);
    *note.lock().unwrap_or_else(|error| error.into_inner()) = CopyNote { text: Some("Copying\u{2026}".into()), until: None };
    std::thread::spawn(move || {
        let (copied, _) = super::stats_png::copy_screenshot(&super::stats_png::System, &text);
        *note.lock().unwrap_or_else(|error| error.into_inner()) =
            CopyNote { text: Some(if copied { "Copied" } else { "Couldn't copy" }.into()), until: Some(Instant::now() + COPY_NOTE) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn counts_and_shares_read_as_the_reference_writes_them() {
        assert_eq!(count(999.0), "999");
        assert_eq!(count(1000.0), "1.0k");
        assert_eq!(count(1250.0), "1.3k");
        assert_eq!(count(9_999_999.0), "10.0m");
        assert_eq!(percent(0.0004), "<0.1%");
        assert_eq!(percent(0.005), "0.5%");
        assert_eq!(percent(0.4567), "46%");
        assert_eq!(percent(0.0), "0%");
    }

    #[test]
    fn the_heatmap_marks_days_by_quartile_and_leaves_the_future_blank() {
        let today = NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();
        let days: Vec<Day> = [("2026-03-01", 1.0), ("2026-03-02", 4.0), ("2026-03-03", 9.0), ("2026-03-04", 20.0)]
            .iter()
            .map(|(date, messages)| Day { date: (*date).into(), messages: *messages, ..Day::default() })
            .collect();
        let lines = heatmap(&days, 14, today);
        assert_eq!(lines.len(), 10);
        assert_eq!(text(&lines[0]), "    DecJanFebMar");
        let last: String = lines[1..8].iter().map(|line| text(line).chars().last().unwrap()).collect();
        assert_eq!(last, "\u{2591}\u{2592}\u{2593}\u{2588}   ");
        assert_eq!(text(&lines[2]).get(..4), Some("Mon "));
        assert_eq!(text(&lines[9]), "    Less \u{2591} \u{2592} \u{2593} \u{2588} More");
    }

    #[test]
    fn the_chart_draws_the_line_with_its_axis_labels() {
        let lines = line_chart(&[vec![0.0, 1000.0, 1000.0, 0.0]], 2.0, &[Color::Red]);
        let rows: Vec<String> = lines.iter().map(text).collect();
        assert_eq!(rows, vec!["    1k \u{253c}\u{256d}\u{2500}\u{256e} ", "   500 \u{2524}\u{2502} \u{2502} ", "     0 \u{253c}\u{256f} \u{2570} "]);
    }

    #[test]
    fn the_screenshot_signs_its_last_row() {
        let stats = Stats { total_days: 1.0, ..Stats::default() };
        let theme = Theme::for_name("dark");
        let shot = screenshot_text(&stats, Page::Overview, &theme);
        let last = visible(shot.lines().last().unwrap());
        assert!(last.starts_with("Stats from the last 1 day"));
        assert!(last.ends_with("/stats"));
        assert_eq!(last.width(), 70);
    }
}
