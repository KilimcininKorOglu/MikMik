use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{Datelike, TimeZone};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;

const LOAD_FAILED: &str = "Couldn't load usage data";
const RATE_LIMITED: &str = "Claude is temporarily limiting requests to the usage page (not your usage limit). Try again in a moment.";
const CREDITS_TITLE: &str = "Usage credits";
const SPEND_CAP_HIT: &str = "You've hit your monthly spend limit \u{b7} /usage-credits to raise it";
const MARK: &str = "\u{2503}";
const STEPS: [&str; 9] = [" ", "\u{258f}", "\u{258e}", "\u{258d}", "\u{258c}", "\u{258b}", "\u{258a}", "\u{2589}", "\u{2588}"];

use crate::usage_limits::contributing::{self, Live, Period, Recommendation, Scan};
use crate::usage_limits::last_known::{self, Read, Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Fresh,
    Headers,
    Persisted,
}

#[derive(Default)]
struct State {
    utilization: Option<Value>,
    source: Option<Shown>,
    fetched_at_ms: Option<f64>,
    enrich_error: Option<String>,
    limited_by_sign_in: bool,
    error: Option<String>,
    loading: bool,
    started: bool,
}

fn as_of(fetched_at_ms: Option<f64>, now_ms: f64) -> String {
    match fetched_at_ms {
        None => String::new(),
        Some(at) => format!(" as of {}", relative_ago(now_ms, at)),
    }
}

fn relative_ago(now_ms: f64, at_ms: f64) -> String {
    let secs = ((now_ms - at_ms).max(0.0) / 1000.0).floor() as u64;
    if secs == 0 {
        return "0 seconds ago".into();
    }
    super::resume_picker::ago(secs)
}

fn held(held_until_ms: Option<f64>) -> String {
    match held_until_ms.and_then(|ms| crate::quota_state::reset_time((ms / 60_000.0).ceil() * 60.0, false, true, false)) {
        Some(until) => format!("rate limited until {until}"),
        None => "requests temporarily limited \u{2014} try again in a moment".into(),
    }
}

impl State {
    fn seeded(seed: Option<last_known::Seed>) -> State {
        let mut state = State { loading: true, started: true, ..State::default() };
        if let Some(seed) = seed {
            state.utilization = Some(seed.utilization);
            state.source = Some(if seed.source == Source::Headers { Shown::Headers } else { Shown::Persisted });
            state.fetched_at_ms = seed.fetched_at_ms;
        }
        state
    }

    fn apply(&mut self, read: Read, now_ms: f64) {
        self.loading = false;
        match read {
            Read::Ok(body) => {
                self.utilization = Some(body);
                self.source = Some(Shown::Fresh);
                self.fetched_at_ms = None;
                self.enrich_error = None;
                self.limited_by_sign_in = false;
            }
            Read::NoProfileScope(body) => {
                self.utilization = Some(body);
                self.source = Some(Shown::Headers);
                self.fetched_at_ms = None;
                self.enrich_error = None;
                self.limited_by_sign_in = true;
            }
            Read::Empty => self.error = Some(LOAD_FAILED.to_string()),
            Read::Seeded { utilization, via, source, fetched_at_ms, held_until_ms } => {
                let unseen = self.utilization.is_none();
                let shown = match source {
                    Source::Headers => Shown::Headers,
                    Source::Persisted if unseen => Shown::Persisted,
                    Source::Persisted => self.source.unwrap_or(Shown::Persisted),
                };
                let at = match source {
                    Source::Headers => None,
                    Source::Persisted if unseen => fetched_at_ms,
                    Source::Persisted => self.fetched_at_ms,
                };
                let scoped = last_known::has_model_scoped(utilization.get("limits"));
                self.enrich_error = Some(match (source, via) {
                    (Source::Persisted, _) => format!(
                        "Showing last-known usage{}{}",
                        if shown == Shown::Persisted { as_of(at, now_ms) } else { String::new() },
                        if via.is_some() { format!(" ({})", held(held_until_ms)) } else { " (couldn't refresh)".into() }
                    ),
                    (Source::Headers, Some(_)) => format!(
                        "{} ({})",
                        if scoped { "Partial usage data" } else { "Per-model breakdown unavailable" },
                        held(held_until_ms)
                    ),
                    (Source::Headers, None) => "Couldn't refresh usage data".into(),
                });
                self.utilization = match source {
                    Source::Headers => Some(utilization),
                    Source::Persisted => self.utilization.take().or(Some(utilization)),
                };
                self.source = Some(shown);
                self.fetched_at_ms = at;
                self.limited_by_sign_in = false;
            }
            Read::Unavailable { via: Some(_), held_until_ms, .. } => {
                self.error = Some(match held_until_ms {
                    None => RATE_LIMITED.to_string(),
                    Some(_) => format!("The usage page is {}.", held(held_until_ms)),
                });
            }
            Read::Unavailable { body, .. } => {
                self.error = Some(match body.filter(|body| body != "{}" && !body.is_empty()) {
                    Some(body) => format!("{LOAD_FAILED}\n{body}"),
                    None => LOAD_FAILED.to_string(),
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Window {
    #[default]
    Day,
    Week,
}

#[derive(Default)]
struct Contributing {
    started: bool,
    allowed: bool,
    scan: Option<Arc<Scan>>,
    window: Window,
    fixed: bool,
}

pub(crate) struct PlanLimits {
    state: Arc<Mutex<State>>,
    contributing: Arc<Mutex<Contributing>>,
    live: Mutex<Option<Live>>,
    since: Instant,
    gateway: Arc<Mutex<GatewayRead>>,
}

#[derive(Default)]
struct GatewayRead {
    started: bool,
    done: Option<Option<crate::gateway_signin::usage::Spend>>,
}

impl Default for PlanLimits {
    fn default() -> PlanLimits {
        PlanLimits { state: Arc::default(), contributing: Arc::default(), live: Mutex::new(None), since: Instant::now(), gateway: Arc::default() }
    }
}

impl PlanLimits {
    fn gateway_spend(&self) -> Option<crate::gateway_signin::usage::Spend> {
        let mut read = self.gateway.lock().unwrap_or_else(|error| error.into_inner());
        if !read.started {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                read.started = true;
                let shared = self.gateway.clone();
                handle.spawn(async move {
                    let spend = crate::gateway_signin::usage::read().await;
                    shared.lock().unwrap_or_else(|error| error.into_inner()).done = Some(spend);
                });
            }
        }
        match &read.done {
            Some(spend) => spend.clone(),
            None => crate::gateway_signin::usage::last(),
        }
    }

    fn ensure_loading(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.started {
            return;
        }
        *state = State::seeded(last_known::seed());
        drop(state);
        self.load();
    }

    fn load(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.loading = true;
            state.error = None;
            state.enrich_error = None;
        }
        let shared = self.state.clone();
        handle.spawn(async move {
            let read = last_known::read().await;
            shared.lock().unwrap_or_else(|error| error.into_inner()).apply(read, crate::usage_limits::now_ms());
        });
    }

    pub(crate) fn retry(&self) -> bool {
        let retryable = self.retry_offered();
        if retryable {
            self.load();
        }
        retryable
    }

    pub(crate) fn retry_offered(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        (state.error.is_some() || state.enrich_error.is_some()) && !state.loading
    }

    fn ensure_scan(&self) {
        let mut contributing = self.contributing.lock().unwrap_or_else(|error| error.into_inner());
        if contributing.started {
            return;
        }
        contributing.started = true;
        contributing.allowed = contributing::allowed();
        if !contributing.allowed {
            return;
        }
        drop(contributing);
        let shared = self.contributing.clone();
        let run = move || {
            let scan = std::panic::catch_unwind(contributing::scan).unwrap_or_default();
            shared.lock().unwrap_or_else(|error| error.into_inner()).scan = Some(Arc::new(scan));
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(run);
            }
            Err(_) => {
                std::thread::spawn(run);
            }
        }
    }

    pub(crate) fn set_live(&self, live: Option<Live>) {
        *self.live.lock().unwrap_or_else(|error| error.into_inner()) = live;
    }

    fn live(&self) -> Option<Live> {
        self.live.lock().unwrap_or_else(|error| error.into_inner()).clone()
    }

    fn shown_scan(&self) -> Option<(Arc<Scan>, Window, bool)> {
        let contributing = self.contributing.lock().unwrap_or_else(|error| error.into_inner());
        let scan = contributing.scan.clone()?;
        let shows = |period: &Period| !period.shown_behaviors().is_empty() || period.attributed();
        (shows(&scan.day) || shows(&scan.week)).then_some((scan, contributing.window, contributing.fixed))
    }

    fn advice(&self) -> Option<(Vec<Recommendation>, Option<contributing::Fix>)> {
        let (scan, window, fixed) = self.shown_scan()?;
        let live = self.live();
        let (period, evidence) = match window {
            Window::Day => (&scan.day, &scan.day_evidence),
            Window::Week => (&scan.week, &scan.week_evidence),
        };
        let recommendations = contributing::recommendations(period, evidence, live.as_ref());
        let fix = live.as_ref().and_then(|_| contributing::fix(&recommendations)).filter(|_| !fixed);
        Some((recommendations, fix))
    }

    pub(crate) fn show_window(&self, window: Window) -> bool {
        if self.shown_scan().is_none() {
            return false;
        }
        self.contributing.lock().unwrap_or_else(|error| error.into_inner()).window = window;
        true
    }

    pub(crate) fn take_fix(&self) -> Option<contributing::Fix> {
        let (_, fix) = self.advice()?;
        let fix = fix?;
        self.contributing.lock().unwrap_or_else(|error| error.into_inner()).fixed = true;
        Some(fix)
    }

    pub(crate) fn hints(&self) -> Vec<super::hints::Hint> {
        use super::hints::Hint;
        let mut hints = Vec::new();
        if self.retry_offered() {
            hints.push(Hint::action("settings:retry", "Settings", Some("retry")));
        }
        if let Some((recommendations, fix)) = self.advice() {
            let fix_hint = fix.map(|fix| contributing::fix_hint(fix.keys.len(), recommendations.len())).unwrap_or_default();
            hints.push(Hint::action("settings:fixUsage", "Settings", Some(&fix_hint)));
            hints.push(Hint::action("settings:periodDay", "Settings", Some("show day")));
            hints.push(Hint::action("settings:periodWeek", "Settings", Some("show week")));
        }
        hints
    }
}

pub(super) struct View<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub theme_name: &'a str,
    pub fullscreen: bool,
    pub opened_for_cost: bool,
    pub model: &'a str,
    pub cwd: &'a str,
    pub screen_reader: bool,
}

fn titled(out: &mut Vec<Line<'static>>, title: &str, subtitle: Option<&str>, theme: &Theme) {
    out.push(indented(vec![Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))]));
    if let Some(subtitle) = subtitle {
        out.push(indented(vec![Span::styled(subtitle.to_string(), theme.dim_style())]));
    }
}

fn indented(mut spans: Vec<Span<'static>>) -> Line<'static> {
    spans.insert(0, Span::raw("  "));
    Line::from(spans)
}

fn gapped(blocks: Vec<Vec<Line<'static>>>) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for block in blocks.into_iter().filter(|block| !block.is_empty()) {
        if !out.is_empty() {
            out.push(Line::default());
        }
        out.extend(block);
    }
    out
}

pub(super) fn lines(limits: &PlanLimits, view: &View, session: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let session = gapped(vec![session, footprint(view)]);
    if crate::gateway_signin::provider_is_gateway() {
        let width = view.width.saturating_sub(4).clamp(1, 80);
        return gapped(vec![session, gateway_spend_lines(limits.gateway_spend().as_ref(), view, width)]);
    }
    let subscriber = crate::usage_limits::subscriber();
    if !subscriber {
        return session;
    }
    let nested = view.fullscreen && !crate::usage_limits::usage_based() && !view.opened_for_cost;
    limits.ensure_loading();
    let state = limits.state.lock().unwrap_or_else(|error| error.into_inner());
    let width = view.width.saturating_sub(4).clamp(1, 80);
    let plan = plan_lines(&state, limits, view, width, limits.since);
    drop(state);
    if nested {
        gapped(vec![plan, session])
    } else {
        gapped(vec![session, plan])
    }
}

fn gateway_spend_lines(spend: Option<&crate::gateway_signin::usage::Spend>, view: &View, width: usize) -> Vec<Line<'static>> {
    use crate::gateway_signin::usage::{self, Spend};
    let mut out = Vec::new();
    if let Some(Spend::Unlimited { currency, daily, weekly, monthly }) = spend {
        titled(&mut out, "Spend (UTC)", Some(&usage::unlimited_text(currency, *daily, *weekly, *monthly)), view.theme);
        return out;
    }
    let (utilization, resets_at, extra) = match spend {
        Some(Spend::Limited { used, limit, currency, utilization, resets_at, period }) => {
            (utilization.round(), resets_at.clone().map_or(Value::Null, Value::String), Some(usage::limit_text(*used, *limit, currency, *period)))
        }
        _ => match crate::quota_state::raw_windows().into_iter().find(|(window, ..)| *window == "overage") {
            Some((_, utilization, resets_at)) => {
                let at = chrono::Utc.timestamp_millis_opt((resets_at * 1000.0) as i64).single();
                ((utilization * 100.0).round(), at.map_or(Value::Null, |at| Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))), None)
            }
            None => {
                if !crate::quota_state::observed() {
                    out.push(indented(vec![Span::styled("Spend limit \u{b7} Shown once your gateway reports one".to_string(), view.theme.dim_style())]));
                }
                return out;
            }
        },
    };
    limit_bar(&LimitBar {
        title: "Spend limit",
        utilization: Some(utilization),
        precise: None,
        resets_at: Some(resets_at),
        width,
        show_time: true,
        always_date: true,
        extra,
        subtext_override: None,
        trailing: &[],
        mark: None,
        mark_label: None,
    }, view)
}

fn plan_lines(state: &State, limits: &PlanLimits, view: &View, width: usize, since: Instant) -> Vec<Line<'static>> {
    let theme = view.theme;
    if let Some(error) = &state.error {
        let (first, detail) = error.split_once('\n').unwrap_or((error.as_str(), ""));
        let mut out = vec![indented(vec![
            Span::styled("\u{2718} ", Style::default().fg(theme.error)),
            Span::styled(first.to_string(), Style::default().fg(theme.error)),
        ])];
        for line in detail.lines().filter(|line| !line.is_empty()) {
            out.push(indented(vec![Span::raw("  "), Span::styled(line.to_string(), theme.dim_style())]));
        }
        return out;
    }
    let Some(usage) = state.utilization.as_ref() else {
        return vec![indented(vec![Span::raw(format!("{} ", spinner(since))), Span::raw("Loading usage data\u{2026}")])];
    };
    let mut blocks = Vec::new();
    let plan = crate::usage_limits::plan();
    let sonnet = matches!(plan.as_deref(), None | Some("max" | "team"));
    let notices = promo_notices();
    let mut bars: Vec<(String, String, Option<Value>, bool)> = vec![
        ("five_hour".into(), "Current session".into(), usage.get("five_hour").cloned(), false),
        ("seven_day".into(), "Current week (all models)".into(), usage.get("seven_day").cloned(), true),
    ];
    if sonnet {
        bars.push(("seven_day_sonnet".into(), "Current week (Sonnet only)".into(), usage.get("seven_day_sonnet").cloned(), true));
    }
    for (title, display, limit) in model_weeks(usage.get("limits"), &overage_included_models()) {
        bars.push((display, title, Some(limit), true));
    }
    let any_limit = bars.iter().any(|(_, _, limit, _)| limit.as_ref().is_some_and(|limit| !limit.is_null()));
    for (bar, title, limit, always_date) in &bars {
        let Some(limit) = limit.as_ref().filter(|limit| limit.is_object()) else { continue };
        let trailing: Vec<(String, Option<Color>)> = notices
            .iter()
            .filter(|(notice_bar, ..)| notice_bar.eq_ignore_ascii_case(bar))
            .map(|(_, text, variant)| (text.clone(), variant.as_deref().map(|name| named_color(name, theme))))
            .collect();
        let window = if bar == "five_hour" { "session" } else { "week" };
        let mark = elapsed_mark_at(window, limit.get("resets_at").and_then(Value::as_str), state.fetched_at_ms.map(|at| at as i64));
        let label = if bar == "five_hour" || bar == "seven_day" { mark.as_ref().map(|(_, label)| label.clone()) } else { None };
        blocks.push(limit_bar(&LimitBar {
            title,
            utilization: limit.get("utilization").and_then(Value::as_f64),
            precise: limit.get("utilization_precise").and_then(Value::as_f64),
            resets_at: limit.get("resets_at").cloned(),
            width,
            show_time: true,
            always_date: *always_date,
            extra: None,
            subtext_override: None,
            trailing: &trailing,
            mark: mark.map(|(ratio, _)| ratio),
            mark_label: label,
        }, view));
    }
    if let Some(cove) = usage.get("cinder_cove").filter(|cove| cove.is_object()) {
        let resets = cove.get("resets_at").and_then(Value::as_str);
        blocks.push(limit_bar(&LimitBar {
            title: "Claude Code and Cowork credit",
            utilization: cove.get("utilization").and_then(Value::as_f64),
            precise: cove.get("utilization_precise").and_then(Value::as_f64),
            resets_at: cove.get("resets_at").cloned(),
            width,
            show_time: true,
            always_date: false,
            extra: None,
            subtext_override: Some(one_time_credit(resets)),
            trailing: &[],
            mark: None,
            mark_label: None,
        }, view));
    }
    if let Some(ember) = usage.get("wattle_ember").filter(|ember| ember.is_object()) {
        let label = ember.get("label").and_then(Value::as_str).filter(|label| !label.is_empty()).unwrap_or("Credit");
        let trailing: Vec<(String, Option<Color>)> = two_periods(ember).into_iter().map(|text| (text, None)).collect();
        blocks.push(limit_bar(&LimitBar {
            title: label,
            utilization: ember.get("utilization").and_then(Value::as_f64),
            precise: ember.get("utilization_precise").and_then(Value::as_f64),
            resets_at: ember.get("resets_at").cloned(),
            width,
            show_time: true,
            always_date: false,
            extra: None,
            subtext_override: Some(credit_subtext(ember)),
            trailing: &trailing,
            mark: None,
            mark_label: None,
        }, view));
    }
    for promo in promo_credits(usage.get("promo_credits")) {
        let trailing: Vec<(String, Option<Color>)> = promo
            .get("terms_line")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(|line| vec![(line.to_string(), None)])
            .unwrap_or_default();
        blocks.push(limit_bar(&LimitBar {
            title: promo.get("label").and_then(Value::as_str).map(str::trim).unwrap_or_default(),
            utilization: promo.get("utilization").and_then(Value::as_f64),
            precise: None,
            resets_at: promo.get("resets_at").cloned(),
            width,
            show_time: true,
            always_date: false,
            extra: None,
            subtext_override: Some(credit_subtext(promo)),
            trailing: &trailing,
            mark: None,
            mark_label: None,
        }, view));
    }
    if state.limited_by_sign_in {
        let text = if any_limit {
            "Other limits and usage credits aren't shown for this sign-in."
        } else {
            "No usage limits to show for this sign-in."
        };
        let hint = format!("To see your usage, open {}/settings/usage", crate::mcp_login::connectors::claude_ai_origin());
        blocks.push(vec![
            indented(vec![Span::styled(text.to_string(), theme.dim_style())]),
            indented(vec![Span::styled(hint, theme.dim_style())]),
        ]);
    }
    blocks.push(contributing_lines(limits, view, width));
    if let Some(extra) = usage.get("extra_usage").filter(|extra| extra.is_object()) {
        blocks.push(credits_lines(extra, plan.as_deref(), width, view));
    }
    if let Some(note) = &state.enrich_error {
        blocks.push(
            super::misc_panels::wrap(note, width).into_iter().map(|row| indented(vec![Span::styled(row, theme.dim_style())])).collect(),
        );
    } else if state.loading {
        blocks.push(vec![indented(vec![Span::styled("Refreshing usage\u{2026}".to_string(), theme.dim_style())])]);
    }
    gapped(blocks)
}

fn contributing_heading(out: &mut Vec<Line<'static>>, subtitle: bool, theme: &Theme) {
    let subtitle = subtitle.then_some("Approximate \u{b7} sessions on this computer only");
    titled(out, "What's contributing to your usage?", subtitle, theme);
}

fn contributing_lines(limits: &PlanLimits, view: &View, width: usize) -> Vec<Line<'static>> {
    let theme = view.theme;
    limits.ensure_scan();
    let (allowed, scanned) = {
        let contributing = limits.contributing.lock().unwrap_or_else(|error| error.into_inner());
        (contributing.allowed, contributing.scan.is_some())
    };
    if !allowed {
        let Some(reason) = scan_denial() else { return Vec::new() };
        let mut heading = Vec::new();
        contributing_heading(&mut heading, false, theme);
        return [heading, dim_rows(&reason, width, theme)].concat();
    }
    if !scanned {
        let mut heading = Vec::new();
        contributing_heading(&mut heading, true, theme);
        let spinner = vec![indented(vec![Span::raw(format!("{} ", spinner(limits.since))), Span::raw("Scanning local sessions\u{2026}")])];
        return gapped(vec![heading, spinner]);
    }
    let Some((scan, window, _)) = limits.shown_scan() else { return Vec::new() };
    let (recommendations, _) = limits.advice().unwrap_or_default();
    let period = match window {
        Window::Day => &scan.day,
        Window::Week => &scan.week,
    };
    let dim = theme.dim_style();
    let mut heading = Vec::new();
    contributing_heading(&mut heading, true, theme);
    let span = if window == Window::Day { "24h" } else { "7d" };
    let mut blocks = vec![heading, dim_rows(&format!("Last {span} \u{b7} shares overlap"), width, theme)];
    if period.shown_behaviors().is_empty() && !period.attributed() {
        blocks.push(dim_rows(&format!("Nothing over {}% in this period \u{2014} try the other window.", contributing::SHOWN_PCT), width, theme));
        return gapped(blocks);
    }
    blocks.push(recommendation_rows(&recommendations, width, theme));
    if !period.attributed() {
        let mut empty = Vec::new();
        titled(&mut empty, "Skills, subagents, plugins, and MCP servers", None, theme);
        empty.push(indented(vec![Span::styled("No attribution data yet", dim)]));
        empty.push(indented(vec![Span::styled("Attribution builds up as you use MikMik", dim)]));
        blocks.push(empty);
    } else {
        blocks.push(share_rows("Skills", &period.skills, |name| format!("/{name}"), theme));
        blocks.push(share_rows("Subagents", &period.agents, str::to_string, theme));
        blocks.push(share_rows("Plugins", &period.plugins, str::to_string, theme));
        blocks.push(share_rows("MCP servers", &period.mcp_servers, str::to_string, theme));
        blocks.push(loop_rows(&period.loops, width, theme));
    }
    gapped(blocks)
}

fn dim_rows(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    super::misc_panels::wrap(text, width).into_iter().map(|row| indented(vec![Span::styled(row, theme.dim_style())])).collect()
}

fn recommendation_rows(recommendations: &[Recommendation], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let shares: Vec<String> = recommendations.iter().map(|r| format!("{}%", r.pct)).collect();
    let column = shares.iter().map(|share| share.chars().count()).max().unwrap_or(0).max(3);
    let room = width.saturating_sub(column + 2).max(1);
    let mut out = Vec::new();
    for (recommendation, share) in recommendations.iter().zip(shares) {
        let mut runs = vec![(recommendation.title.clone(), Style::default())];
        if let Some(detail) = &recommendation.detail {
            runs.push((format!(" \u{b7} {detail}"), theme.dim_style()));
        }
        for (index, mut row) in super::permission_dialog::wrap_runs(&runs, room).into_iter().enumerate() {
            let lead = if index == 0 { format!("{share:<column$}  ") } else { " ".repeat(column + 2) };
            row.insert(0, Span::raw(lead));
            out.push(indented(row));
        }
    }
    out
}

const TABLE_ROWS: usize = 8;
const NAME_COLUMN: usize = 28;
const SHARE_COLUMN: usize = 6;

fn more_rows(count: usize, theme: &Theme) -> Option<Line<'static>> {
    (count > 0).then(|| indented(vec![Span::styled(format!("\u{2026} +{count} {}", if count == 1 { "row" } else { "rows" }), theme.dim_style())]))
}

fn right(text: &str, width: usize) -> String {
    let text = super::option_list::truncate(text, width);
    format!("{}{text}", " ".repeat(width.saturating_sub(Span::raw(text.as_str()).width())))
}

fn share_rows(title: &str, shares: &[contributing::Share], label: impl Fn(&str) -> String, theme: &Theme) -> Vec<Line<'static>> {
    if shares.is_empty() {
        return Vec::new();
    }
    let dim = theme.dim_style();
    let header = "% of usage";
    let pad = (NAME_COLUMN + SHARE_COLUMN).saturating_sub(Span::raw(title).width() + header.len());
    let mut out = vec![indented(vec![Span::raw(title.to_string()), Span::raw(" ".repeat(pad)), Span::styled(header, dim)])];
    for share in shares.iter().take(TABLE_ROWS) {
        let name = super::option_list::truncate(&label(&share.name), NAME_COLUMN);
        let pad = NAME_COLUMN.saturating_sub(Span::raw(name.as_str()).width());
        out.push(indented(vec![
            Span::styled(name, dim),
            Span::raw(" ".repeat(pad)),
            Span::styled(right(&format!("{}%", share.pct), SHARE_COLUMN), dim),
        ]));
    }
    out.extend(more_rows(shares.len().saturating_sub(TABLE_ROWS), theme));
    out
}

const LOOP_EVERY: usize = 10;
const LOOP_RUNS: usize = 6;
const LOOP_TOKENS: usize = 8;
const LOOP_PER_RUN: usize = 9;
const LOOP_LAST: usize = 9;

fn loop_every(row: &contributing::LoopRow) -> String {
    static SHAPES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:\*/(\d+)|(\*)) \* \* \* \*|0 (?:\*/(\d+)|(\*)) \* \* \*|0 0 (?:\*/(\d+)|(\*)) \* \*|(\d{1,2}) (\d{1,2}) \* \* \*)$")
            .expect("cron shapes")
    });
    if row.is_dynamic {
        return "dynamic".into();
    }
    let Some(cron) = row.cron.as_deref().filter(|cron| !cron.is_empty()) else { return "?".into() };
    let Some(captures) = SHAPES.captures(cron) else { return crate::tools::cron::describe(cron).to_lowercase() };
    let group = |index: usize| captures.get(index).map(|m| m.as_str());
    if group(1).is_some() || group(2).is_some() {
        return format!("{}m", group(1).unwrap_or("1"));
    }
    if group(3).is_some() || group(4).is_some() {
        return format!("{}h", group(3).unwrap_or("1"));
    }
    if group(5).is_some() || group(6).is_some() {
        return format!("{}d", group(5).unwrap_or("1"));
    }
    format!("at {:0>2}:{:0>2}", group(8).unwrap_or(""), group(7).unwrap_or(""))
}

fn loop_rows(loops: &[contributing::LoopRow], width: usize, theme: &Theme) -> Vec<Line<'static>> {
    if loops.is_empty() {
        return Vec::new();
    }
    let dim = theme.dim_style();
    let fixed = LOOP_EVERY + LOOP_RUNS + LOOP_TOKENS + LOOP_PER_RUN + LOOP_LAST;
    let wide = width >= fixed + 24;
    let prompt_width = width.saturating_sub(if wide { fixed } else { fixed - LOOP_PER_RUN }).max(12);
    let pad = |text: &str, width: usize| {
        let text = super::option_list::truncate(text, width);
        let fill = width.saturating_sub(Span::raw(text.as_str()).width());
        format!("{text}{}", " ".repeat(fill))
    };
    let mut header = vec![
        Span::raw(pad("Loops", prompt_width)),
        Span::styled(right("every", LOOP_EVERY), dim),
        Span::styled(right("runs", LOOP_RUNS), dim),
        Span::styled(right("tokens", LOOP_TOKENS), dim),
    ];
    if wide {
        header.push(Span::styled(right("per run", LOOP_PER_RUN), dim));
    }
    header.push(Span::styled(right("last run", LOOP_LAST), dim));
    let mut out = vec![indented(header)];
    let now = crate::usage_limits::now_ms();
    let tokens = |count: f64| crate::model::unknown::window_label(count.max(0.0) as u64);
    for row in loops.iter().take(TABLE_ROWS) {
        let mut spans = vec![
            Span::styled(pad(&row.prompt, prompt_width), dim),
            Span::styled(right(&loop_every(row), LOOP_EVERY), dim),
            Span::styled(right(&row.runs.to_string(), LOOP_RUNS), dim),
            Span::styled(right(&tokens(row.tokens), LOOP_TOKENS), dim),
        ];
        if wide {
            let per_run = if row.runs > 0 && row.tokens > 0.0 { tokens((row.tokens / row.runs as f64 + 0.5).floor()) } else { "\u{2013}".into() };
            spans.push(Span::styled(right(&per_run, LOOP_PER_RUN), dim));
        }
        let last = if row.last_run_ms > 0.0 { relative_ago(now, row.last_run_ms) } else { "\u{2013}".into() };
        spans.push(Span::styled(right(&last, LOOP_LAST), dim));
        out.push(indented(spans));
    }
    out.extend(more_rows(loops.len().saturating_sub(TABLE_ROWS), theme));
    out
}

fn footprint(view: &View) -> Vec<Line<'static>> {
    let enabled = flag("tengu_lantern_prism") || crate::runtime_env::var("CLAUDE_CODE_LANTERN_PRISM").is_ok_and(|value| !value.is_empty());
    if !enabled {
        return Vec::new();
    }
    let cwd = std::path::Path::new(view.cwd);
    let (max_desc, per_token, budget) = crate::skills::listing_limits(view.model, cwd);
    let skills = crate::skills::discover(cwd);
    let mut plugins: indexmap::IndexMap<String, Vec<usize>> = indexmap::IndexMap::new();
    for skill in skills.iter().filter(|skill| skill.source == crate::skills::SkillSource::Plugin && !skill.disable_model_invocation) {
        let Some((plugin, _)) = skill.name.split_once(':') else { continue };
        let description = match &skill.when_to_use {
            Some(when) => format!("{} - {when}", skill.description),
            None => skill.description.clone(),
        };
        let chars = 2 + skill.name.encode_utf16().count() + 2 + description.encode_utf16().count().min(max_desc) + 1;
        plugins.entry(plugin.to_string()).or_default().push(chars);
    }
    if plugins.is_empty() {
        return Vec::new();
    }
    let mut rows: Vec<(String, usize, usize)> = plugins.into_iter().map(|(name, skills)| (name, skills.len(), skills.iter().sum())).collect();
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    let total: usize = rows.iter().map(|row| row.2).sum();
    let over = total > budget;
    let shown = if over { budget } else { total };
    let tokens = |chars: usize| (chars as f64 / per_token + 0.5).floor() as u64;
    let theme = view.theme;
    let dim = theme.dim_style();
    // `marginTop: 1` on top of the session block's gap.
    let mut out = vec![Line::default()];
    titled(
        &mut out,
        "Plugin skill-listing footprint",
        Some("What each plugin's skill descriptions add to the system prompt (cached input after the first turn). Agents and MCP tools not yet counted."),
        theme,
    );
    out.push(Line::default());
    let column = |text: &str| {
        let text = super::option_list::truncate(text, NAME_COLUMN);
        let fill = NAME_COLUMN.saturating_sub(Span::raw(text.as_str()).width());
        format!("{text}{}", " ".repeat(fill))
    };
    for (name, count, chars) in &rows {
        let skill = if *count == 1 { "skill" } else { "skills" };
        out.push(indented(vec![
            Span::styled(column(name), dim),
            Span::styled(format!("{count} {skill} \u{b7} ~{} tok/turn", tokens(*chars)), dim),
        ]));
    }
    out.push(Line::default());
    let capped = if over { " (capped at the listing limit; per-plugin figures above are before the cap)" } else { "" };
    out.push(indented(vec![Span::raw(column("Total")), Span::raw(format!("~{} tok/turn{capped}", tokens(shown)))]));
    out
}

pub(crate) fn scan_denial() -> Option<String> {
    use crate::policy_limits as policy;
    let kind = policy::deny_kind(SCAN_POLICY)?;
    if kind == policy::DenyKind::OrgDenied && policy::tainted("hipaa") {
        return Some(HIPAA_SCAN_REASON.to_string());
    }
    let (label, verb) = policy::label(SCAN_POLICY);
    Some(policy::denied(SCAN_POLICY).unwrap_or_else(|| format!("{label} {verb} unavailable right now.")))
}

const SCAN_POLICY: &str = "allow_usage_transcript_scan";
const HIPAA_SCAN_REASON: &str =
    "Not shown under your organization's policy: this breakdown is built by scanning the session transcripts saved on this machine.";

struct LimitBar<'a> {
    title: &'a str,
    utilization: Option<f64>,
    precise: Option<f64>,
    resets_at: Option<Value>,
    width: usize,
    show_time: bool,
    always_date: bool,
    extra: Option<String>,
    subtext_override: Option<String>,
    trailing: &'a [(String, Option<Color>)],
    mark: Option<f64>,
    mark_label: Option<String>,
}

pub(crate) fn used_text(utilization: f64, precise: Option<f64>) -> String {
    let whole = utilization.floor();
    if let Some(precise) = precise {
        if precise.ceil() == whole && whole < 100.0 && flag("tengu_rustling_swing") {
            return format!("{precise:.1}% used");
        }
    }
    format!("{}% used", whole as i64)
}

fn reset_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| (at.timestamp_millis() / 1000) as f64),
        Value::Number(number) => number.as_f64().map(|ms| (ms / 1000.0).floor()),
        _ => None,
    }
}

fn limit_bar(bar: &LimitBar, view: &View) -> Vec<Line<'static>> {
    let theme = view.theme;
    let Some(utilization) = bar.utilization else { return Vec::new() };
    let used = used_text(utilization, bar.precise);
    let mut subtext = bar
        .resets_at
        .as_ref()
        .filter(|at| !at.is_null() && at.as_str() != Some(""))
        .and_then(reset_seconds)
        .and_then(|seconds| crate::quota_state::reset_time(seconds, true, bar.show_time, bar.always_date))
        .map(|when| format!("Resets {when}"));
    if let Some(extra) = &bar.extra {
        subtext = Some(match subtext {
            Some(resets) => format!("{extra} \u{b7} {resets}"),
            None => extra.clone(),
        });
    }
    if let Some(over) = &bar.subtext_override {
        subtext = Some(over.clone());
    }
    let subtext = subtext.filter(|text| !text.is_empty());
    let (fill, empty) = super::misc_panels::purchase::bar_colors(view.theme_name);
    let ratio = utilization / 100.0;
    let dim = theme.dim_style();
    let mut out = Vec::new();
    let trailing = |out: &mut Vec<Line<'static>>| {
        for (text, color) in bar.trailing {
            let style = match color {
                Some(color) => Style::default().fg(*color),
                None => dim,
            };
            out.push(indented(vec![Span::styled(text.clone(), style)]));
        }
    };
    let joined = |parts: Vec<String>| parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>();
    if bar.width >= 62 {
        titled(&mut out, bar.title, None, theme);
        let mut spans = Vec::new();
        if !view.screen_reader {
            spans = block_bar(ratio, 50, bar.mark, fill, empty, theme);
            spans.push(Span::raw(" "));
        }
        spans.push(Span::raw(used));
        out.push(indented(spans));
        if let Some(subtext) = &subtext {
            let parts = joined(vec![subtext.clone(), bar.mark_label.clone().unwrap_or_default()]);
            out.push(indented(vec![Span::styled(parts.join(" \u{b7} "), dim)]));
        }
        trailing(&mut out);
    } else {
        let mut spans = vec![Span::styled(bar.title.to_string(), Style::default().add_modifier(Modifier::BOLD))];
        if let Some(subtext) = &subtext {
            spans.push(Span::styled(format!(" \u{b7} {subtext}"), dim));
        }
        out.push(indented(spans));
        trailing(&mut out);
        if !view.screen_reader {
            out.push(indented(block_bar(ratio, bar.width, bar.mark, fill, empty, theme)));
        }
        let mut spans = vec![Span::raw(used)];
        if let Some(label) = bar.mark_label.as_ref().filter(|label| !label.is_empty()) {
            spans.push(Span::styled(" \u{b7} ".to_string(), dim));
            spans.push(Span::styled(label.clone(), dim));
        }
        out.push(indented(spans));
    }
    out
}

fn block_bar(ratio: f64, width: usize, mark: Option<f64>, fill: Color, empty: Color, theme: &Theme) -> Vec<Span<'static>> {
    let ratio = ratio.clamp(0.0, 1.0);
    let full = (ratio * width as f64).floor() as usize;
    let mut cells: Vec<&str> = vec![STEPS[8]; full.min(width)];
    if full < width {
        let part = ratio * width as f64 - full as f64;
        cells.push(STEPS[(part * 8.0).floor() as usize]);
        cells.extend(std::iter::repeat_n(STEPS[0], width - full - 1));
    }
    let style = Style::default().fg(fill).bg(empty);
    let Some(mark) = mark.filter(|_| width >= 1) else { return vec![Span::styled(cells.concat(), style)] };
    let at = (width - 1).min((mark.clamp(0.0, 1.0) * width as f64).floor() as usize);
    let passed = ratio > mark.clamp(0.0, 1.0) || ratio == 1.0;
    let mark_style = if passed { Style::default().fg(theme.bg).bg(fill) } else { Style::default().fg(theme.text).bg(empty) };
    vec![
        Span::styled(cells[..at].concat(), style),
        Span::styled(MARK.to_string(), mark_style),
        Span::styled(cells[at + 1..].concat(), style),
    ]
}

pub(crate) fn elapsed_mark(window: &str, resets_at: Option<&str>) -> Option<(f64, String)> {
    elapsed_mark_at(window, resets_at, None)
}

fn elapsed_mark_at(window: &str, resets_at: Option<&str>, at_ms: Option<i64>) -> Option<(f64, String)> {
    const MINUTE: i64 = 60_000;
    let span = if window == "session" { 300 * MINUTE } else { 7 * 24 * 60 * MINUTE };
    let resets = chrono::DateTime::parse_from_rfc3339(resets_at?).ok()?.timestamp_millis();
    let now = chrono::Utc::now().timestamp_millis();
    let elapsed = span - (resets - at_ms.unwrap_or(now));
    let ratio = elapsed as f64 / span as f64;
    if !(ratio >= 0.01 && ratio < 1.0 && resets > now) || !flag("tengu_witty_meteor") {
        return None;
    }
    if window == "week" {
        return Some((ratio, format!("day {} of 7", (ratio * 7.0).floor() as i64 + 1)));
    }
    let shown = elapsed - elapsed % MINUTE;
    Some((ratio, format!("{} of {}", trimmed_duration(shown), trimmed_duration(span))))
}

fn trimmed_duration(ms: i64) -> String {
    let (hours, minutes) = (ms / 3_600_000, ms % 3_600_000 / 60_000);
    match (hours, minutes) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

pub(crate) fn overage_included_models() -> Vec<String> {
    match crate::config::growthbook_feature("tengu_usage_overage_included_models") {
        None | Some(Value::Null) => {
            if !crate::config::growthbook_enabled() {
                ["Fable", "Fable 5", "Fable 5.1"].iter().map(|name| name.to_string()).collect()
            } else {
                Vec::new()
            }
        }
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        Some(_) => Vec::new(),
    }
}

pub(crate) fn model_weeks(limits: Option<&Value>, models: &[String]) -> Vec<(String, String, Value)> {
    let models: Vec<String> = models.iter().map(|name| name.to_lowercase()).collect();
    let Some(limits) = limits.and_then(Value::as_array).filter(|_| !models.is_empty()) else { return Vec::new() };
    limits
        .iter()
        .filter(|limit| limit.get("kind").and_then(Value::as_str) == Some("weekly_scoped"))
        .filter_map(|limit| {
            let name = limit.pointer("/scope/model/display_name")?.as_str()?;
            models.contains(&name.to_lowercase()).then(|| {
                (
                    format!("Current week ({name})"),
                    name.to_string(),
                    serde_json::json!({
                        "utilization": limit.get("percent").cloned().unwrap_or(Value::Null),
                        "utilization_precise": limit.get("percent_precise").cloned().unwrap_or(Value::Null),
                        "resets_at": limit.get("resets_at").cloned().unwrap_or(Value::Null),
                    }),
                )
            })
        })
        .collect()
}

fn promo_notices() -> Vec<(String, String, Option<String>)> {
    let Some(Value::Array(notices)) = crate::config::growthbook_feature("tengu_rate_limit_promo_notices") else { return Vec::new() };
    let mut out = Vec::new();
    for notice in &notices {
        let (Some(bar), Some(text)) = (notice.get("bar").and_then(Value::as_str), notice.get("text").and_then(Value::as_str)) else {
            return Vec::new();
        };
        if text.is_empty() {
            continue;
        }
        let variant = notice.get("variant").and_then(Value::as_str).filter(|name| THEME_KEYS.contains(name)).map(str::to_string);
        out.push((bar.to_string(), text.to_string(), variant));
    }
    out
}

const THEME_KEYS: [&str; 7] = ["suggestion", "success", "error", "warning", "claude", "text", "inactive"];

fn named_color(name: &str, theme: &Theme) -> Color {
    match name {
        "suggestion" => theme.suggestion,
        "success" => theme.success,
        "error" => theme.error,
        "warning" => theme.warning,
        "claude" => theme.accent,
        "inactive" => theme.dim,
        _ => theme.text,
    }
}

fn promo_credits(credits: Option<&Value>) -> Vec<&Value> {
    let Some(credits) = credits.and_then(Value::as_array) else { return Vec::new() };
    credits
        .iter()
        .filter(|credit| {
            let label_ok = credit.get("label").and_then(Value::as_str).is_some_and(|label| !label.trim().is_empty());
            let resets_ok = match credit.get("resets_at") {
                Some(Value::Null) => true,
                Some(Value::String(at)) => chrono::DateTime::parse_from_rfc3339(at).is_ok(),
                _ => false,
            };
            credit.get("program_id").and_then(Value::as_str).is_some_and(|id| id != "model_promo_fable")
                && label_ok
                && credit.get("utilization").is_some_and(Value::is_number)
                && resets_ok
        })
        .collect()
}

fn month_day(at: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?.with_timezone(&chrono::Local);
    Some(at.format("%B %-d").to_string())
}

fn one_time_credit(resets_at: Option<&str>) -> String {
    match resets_at.and_then(month_day) {
        Some(date) => format!("One-time credit \u{b7} Expires {date}"),
        None => "One-time credit".to_string(),
    }
}

fn credit_subtext(credit: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(limit) = credit.get("limit_dollars").and_then(Value::as_f64) {
        let used = (credit.get("used_dollars").and_then(Value::as_f64).unwrap_or(0.0) * 100.0).round();
        let limit = (limit * 100.0).round();
        let style = money_style(&[used, limit]);
        parts.push(format!(
            "{} of {} used",
            crate::account_commands::money_as(used, "USD", style),
            crate::account_commands::money_as(limit, "USD", style)
        ));
    }
    if let Some(resets) = credit.get("resets_at").and_then(Value::as_str).filter(|at| !at.is_empty()) {
        let when = chrono::DateTime::parse_from_rfc3339(resets)
            .ok()
            .and_then(|at| crate::quota_state::reset_time((at.timestamp_millis() / 1000) as f64, true, true, true))
            .unwrap_or_default();
        let last_end = credit
            .get("periods")
            .and_then(Value::as_array)
            .filter(|periods| periods.len() >= 2)
            .and_then(|periods| periods.last())
            .and_then(|period| period.get("ends_at"))
            .and_then(Value::as_str)
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
        let renews = last_end.zip(chrono::DateTime::parse_from_rfc3339(resets).ok()).is_some_and(|(end, at)| at < end);
        parts.push(if renews { format!("Resets {when}") } else { format!("Expires {when}") });
    }
    parts.join(" \u{b7} ")
}

fn two_periods(credit: &Value) -> Option<String> {
    let periods = credit.get("periods").and_then(Value::as_array).filter(|periods| periods.len() == 2)?;
    let limit = credit.get("limit_dollars").and_then(Value::as_f64)?;
    let date = |period: &Value, key: &str| period.get(key).and_then(Value::as_str).and_then(month_day);
    let (first_start, first_end, second_end) = (date(&periods[0], "starts_at")?, date(&periods[0], "ends_at")?, date(&periods[1], "ends_at")?);
    let models = credit
        .get("covered_models_label")
        .and_then(Value::as_str)
        .filter(|label| !label.trim().is_empty())
        .unwrap_or("Fable");
    let amount = crate::account_commands::money_as((limit * 100.0).round(), "USD", crate::account_commands::MoneyStyle::Fit);
    Some(format!(
        "You have {amount} USD of {models} usage for each of two periods: {first_start} to {first_end}, and {first_end} to {second_end}. Unused credit doesn't carry over."
    ))
}

fn money_style(amounts: &[f64]) -> crate::account_commands::MoneyStyle {
    if amounts.iter().all(|amount| amount % 100.0 == 0.0) {
        crate::account_commands::MoneyStyle::Fit
    } else {
        crate::account_commands::MoneyStyle::Precise
    }
}

fn credits_lines(extra: &Value, plan: Option<&str>, width: usize, view: &View) -> Vec<Line<'static>> {
    let theme = view.theme;
    let own = matches!(plan, Some("pro" | "max"));
    if !own && !matches!(plan, Some("team" | "enterprise")) {
        return Vec::new();
    }
    let command = own && crate::usage_credits::enabled();
    let text = |key: &str| extra.get(key).and_then(Value::as_str);
    let capped = command && (extra.get("spend_limit_reached") == Some(&Value::Bool(true)) || text("disabled_reason") == Some("org_spend_cap_reached"));
    let monthly = extra.get("monthly_limit").and_then(Value::as_f64);
    let mut out = Vec::new();
    let enabled = extra.get("is_enabled") == Some(&Value::Bool(true));
    if !enabled && !(capped && monthly.is_some_and(|limit| limit != 0.0)) {
        if command {
            let subtitle = if capped {
                SPEND_CAP_HIT
            } else if text("disabled_reason") == Some("out_of_credits") {
                "You're out of usage credits \u{b7} /usage-credits to buy more"
            } else {
                "Usage credits are off \u{b7} /usage-credits to turn them on"
            };
            titled(&mut out, CREDITS_TITLE, Some(subtitle), theme);
        }
        return out;
    }
    let currency = text("currency").unwrap_or("USD");
    let used = extra.get("used_credits").and_then(Value::as_f64);
    let Some(limit) = monthly else {
        if own {
            titled(&mut out, CREDITS_TITLE, Some("Unlimited"), theme);
        } else if let Some(used) = used {
            let spent = format!("{} spent", crate::account_commands::money_as(used, currency, crate::account_commands::MoneyStyle::Fit));
            titled(&mut out, CREDITS_TITLE, Some(&spent), theme);
        }
        return out;
    };
    let Some(used) = used else { return out };
    let utilization = extra
        .get("utilization")
        .and_then(Value::as_f64)
        .unwrap_or(if limit > 0.0 { (used / limit * 100.0).clamp(0.0, 100.0) } else { 100.0 });
    let style = money_style(&[used, limit]);
    let spent = format!(
        "{} / {} spent",
        crate::account_commands::money_as(used, currency, style),
        crate::account_commands::money_as(limit, currency, style)
    );
    let trailing: Vec<(String, Option<Color>)> = if capped { vec![(SPEND_CAP_HIT.to_string(), None)] } else { Vec::new() };
    limit_bar(&LimitBar {
        title: CREDITS_TITLE,
        utilization: Some(utilization),
        precise: None,
        resets_at: next_month_start().map(|ms| Value::from(ms as f64)),
        width,
        show_time: false,
        always_date: true,
        extra: Some(spent),
        subtext_override: None,
        trailing: &trailing,
        mark: None,
        mark_label: None,
    }, view)
}

fn next_month_start() -> Option<i64> {
    let now = chrono::Local::now();
    let (year, month) = if now.month() == 12 { (now.year() + 1, 1) } else { (now.year(), now.month() + 1) };
    chrono::Local.with_ymd_and_hms(year, month, 1, 0, 0, 0).earliest().map(|at| at.timestamp_millis())
}

fn flag(name: &str) -> bool {
    crate::usage_credits::truthy(crate::config::growthbook_feature(name).as_ref())
}

fn spinner(since: Instant) -> &'static str {
    const FRAMES: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273d}"];
    let step = (since.elapsed().as_millis() / 120) as usize % 12;
    FRAMES[if step < 6 { step } else { 11 - step }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_limits::last_known::Via;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    fn view(theme: &Theme) -> View<'_> {
        View { width: 100, theme, theme_name: "dark", fullscreen: false, opened_for_cost: false, model: "claude-haiku-5-5", cwd: "/", screen_reader: false }
    }

    #[test]
    fn failed_reads_show_errors_or_keep_the_last_known_usage() {
        let mut state = State::default();
        state.apply(Read::Unavailable { via: None, held_until_ms: None, body: Some("{\"detail\":\"x\"}".into()) }, 0.0);
        assert_eq!(state.error.as_deref(), Some("Couldn't load usage data\n{\"detail\":\"x\"}"));
        state.apply(Read::Unavailable { via: None, held_until_ms: None, body: Some("{}".into()) }, 0.0);
        assert_eq!(state.error.as_deref(), Some(LOAD_FAILED));
        state.apply(Read::Unavailable { via: Some(Via::Http429), held_until_ms: None, body: None }, 0.0);
        assert_eq!(state.error.as_deref(), Some(RATE_LIMITED));

        let persisted = serde_json::json!({"five_hour": {"utilization": 30.0, "resets_at": null}});
        let mut state = State::seeded(None);
        state.apply(
            Read::Seeded { utilization: persisted.clone(), via: None, source: Source::Persisted, fetched_at_ms: Some(0.0), held_until_ms: None },
            300_000.0,
        );
        assert_eq!(state.utilization, Some(persisted.clone()));
        assert_eq!(state.enrich_error.as_deref(), Some("Showing last-known usage as of 5 minutes ago (couldn't refresh)"));
        assert!(!state.loading);

        let headers = serde_json::json!({"five_hour": {"utilization": 41.0, "resets_at": null}});
        state.apply(Read::Seeded { utilization: headers.clone(), via: Some(Via::Envelope), source: Source::Headers, fetched_at_ms: None, held_until_ms: None }, 0.0);
        assert_eq!(state.utilization, Some(headers));
        assert_eq!(state.enrich_error.as_deref(), Some("Per-model breakdown unavailable (requests temporarily limited \u{2014} try again in a moment)"));
        state.apply(Read::Ok(persisted.clone()), 0.0);
        assert_eq!(state.enrich_error, None);
        assert_eq!(state.source, Some(Shown::Fresh));
    }

    #[test]
    fn a_gateway_spend_shows_its_periods_or_its_limit() {
        use crate::gateway_signin::usage::{self, Spend};
        let theme = Theme::for_name("dark");
        let view = View { screen_reader: true, ..view(&theme) };
        let unlimited = Spend::Unlimited { currency: "USD".into(), daily: 120.0, weekly: 800.0, monthly: 3175.0 };
        assert_eq!(
            text(&gateway_spend_lines(Some(&unlimited), &view, 80)),
            vec!["  Spend (UTC)".to_string(), format!("  {}", usage::unlimited_text("USD", 120.0, 800.0, 3175.0))]
        );
        let limited = Spend::Limited { used: 27140.0, limit: 50000.0, currency: "USD".into(), utilization: 54.28, resets_at: None, period: Some("monthly") };
        assert_eq!(
            text(&gateway_spend_lines(Some(&limited), &view, 80)),
            vec!["  Spend limit".to_string(), "  54% used".to_string(), format!("  {}", usage::limit_text(27140.0, 50000.0, "USD", Some("monthly")))]
        );
    }

    #[test]
    fn limit_bars_put_the_share_beside_a_fifty_cell_bar_when_wide() {
        let theme = Theme::default();
        let view = view(&theme);
        let bar = LimitBar {
            title: "Current session",
            utilization: Some(25.0),
            precise: None,
            resets_at: None,
            width: 80,
            show_time: true,
            always_date: false,
            extra: Some("$1 / $4 spent".into()),
            subtext_override: None,
            trailing: &[],
            mark: None,
            mark_label: None,
        };
        let lines = text(&limit_bar(&bar, &view));
        assert_eq!(lines[0], "  Current session");
        assert_eq!(lines[1], format!("  {}{} 25% used", "\u{2588}".repeat(12), format!("\u{258c}{}", " ".repeat(37))));
        assert_eq!(lines[2], "  $1 / $4 spent");
        let narrow = LimitBar { width: 20, ..bar };
        let lines = text(&limit_bar(&narrow, &view));
        assert_eq!(lines, vec![
            "  Current session \u{b7} $1 / $4 spent".to_string(),
            format!("  {}{}", "\u{2588}".repeat(5), " ".repeat(15)),
            "  25% used".to_string(),
        ]);
        let gone = LimitBar { utilization: None, ..narrow };
        assert!(limit_bar(&gone, &view).is_empty());
        let reader = View { screen_reader: true, ..view };
        let wide = LimitBar { width: 80, utilization: Some(25.0), ..gone };
        assert_eq!(text(&limit_bar(&wide, &reader)), vec!["  Current session", "  25% used", "  $1 / $4 spent"]);
        let narrow = LimitBar { width: 20, ..wide };
        assert_eq!(text(&limit_bar(&narrow, &reader)), vec!["  Current session \u{b7} $1 / $4 spent", "  25% used"]);
    }

    #[test]
    fn model_scoped_weeks_follow_the_allowlist_and_credits_word_their_terms() {
        let limits = serde_json::json!([
            {"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable"}}, "percent": 40, "resets_at": "2026-12-10T00:00:00Z"},
            {"kind": "weekly_scoped", "scope": {"model": {"display_name": "Other"}}, "percent": 5},
            {"kind": "daily", "scope": {"model": {"display_name": "Fable"}}, "percent": 1},
        ]);
        let weeks = model_weeks(Some(&limits), &["fable".to_string()]);
        assert_eq!(weeks.len(), 1);
        assert_eq!(weeks[0].0, "Current week (Fable)");
        assert_eq!(weeks[0].2["utilization"], 40);
        assert!(model_weeks(Some(&limits), &[]).is_empty());
        let credit = serde_json::json!({"limit_dollars": 50, "used_dollars": 12.5});
        assert_eq!(credit_subtext(&credit), "$12.50 of $50.00 used");
        assert_eq!(one_time_credit(None), "One-time credit");
        assert_eq!(trimmed_duration(90 * 60_000), "1h 30m");
        assert_eq!(trimmed_duration(300 * 60_000), "5h");
    }

    #[test]
    fn fullscreen_usage_puts_plan_limits_before_the_session_cost() {
        const CHILD: &str = "CLAUDE_TEST_USAGE_ORDER";
        if crate::runtime_env::var_os(CHILD).is_some() {
            let theme = Theme::default();
            let limits = PlanLimits::default();
            let plan_first = |fullscreen: bool, opened_for_cost: bool| {
                let view = View { fullscreen, opened_for_cost, ..view(&theme) };
                let rows = text(&lines(&limits, &view, vec![Line::from("Estimated cost: $0.00")]));
                let cost = rows.iter().position(|row| row == "Estimated cost: $0.00").expect("the session block shows");
                let plan = rows.iter().position(|row| row.contains("Loading usage data")).expect("the plan block shows");
                plan < cost
            };
            assert!(plan_first(true, false), "fullscreen leads with the plan limits");
            assert!(!plan_first(false, false), "inline leads with the cost");
            assert!(!plan_first(true, true), "/cost leads with the cost");
            return;
        }
        let root = std::env::temp_dir().join(format!("usage-order-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("config")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tui::usage_tab::tests::fullscreen_usage_puts_plan_limits_before_the_session_cost"])
            .env_clear()
            .env("PATH", crate::runtime_env::var_os("PATH").unwrap_or_default())
            .env("HOME", &root)
            .env("CLAUDE_CONFIG_DIR", root.join("config"))
            .env("CLAUDE_CODE_OAUTH_TOKEN", "test-token")
            .env(CHILD, "1")
            .current_dir(&root)
            .status()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success());
    }
}
