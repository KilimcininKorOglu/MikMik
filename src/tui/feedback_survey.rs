use crate::util::string_enum;
use std::time::{Duration, Instant};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::markdown::Theme;

const PENDING: Duration = Duration::from_millis(3000);
const IDLE_AFTER: Duration = Duration::from_millis(2000);
const TYPING_HOLD: Duration = Duration::from_millis(1500);
const EMPTY_TYPING_HOLD: Duration = Duration::from_millis(600);
const DEBOUNCE: Duration = Duration::from_millis(400);
const MOUNT_GRACE: Duration = Duration::from_millis(600);

pub(super) const QUESTION: &str = "How is Claude doing this session? (optional)";
const THANKS: &str = "Thanks for the feedback!";
const CHOICES: [(&str, &str); 4] = [("1", "Bad"), ("2", "Fine"), ("3", "Good"), ("0", "Dismiss")];
const CHOICE_WIDTH: usize = 10;

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Response {
        Dismissed = "dismissed",
        Bad = "bad",
        Fine = "fine",
        Good = "good",
    }
}

impl Response {
    fn from_digit(digit: &str) -> Option<Response> {
        match digit {
            "0" => Some(Response::Dismissed),
            "1" => Some(Response::Bad),
            "2" => Some(Response::Fine),
            "3" => Some(Response::Good),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Response::Dismissed => "",
            Response::Bad => "Bad",
            Response::Fine => "Fine",
            Response::Good => "Good",
        }
    }

    fn follow_up(self) -> &'static str {
        match self {
            Response::Good => "tell us what went well",
            Response::Bad => "tell us what went wrong",
            Response::Fine | Response::Dismissed => "tell us more",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Closed,
    Open,
    Pending,
    Thanks,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Config {
    min_time_before_ms: Option<f64>,
    min_time_between_ms: Option<f64>,
    min_time_between_global_ms: Option<f64>,
    min_turns_before: Option<f64>,
    min_turns_between: Option<f64>,
    hide_thanks_after_ms: Option<f64>,
    on_for_models: Option<Vec<String>>,
    probability: Option<f64>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            min_time_before_ms: Some(600_000.0),
            min_time_between_ms: Some(3_600_000.0),
            min_time_between_global_ms: Some(1e8),
            min_turns_before: Some(5.0),
            min_turns_between: Some(10.0),
            hide_thanks_after_ms: Some(5000.0),
            on_for_models: Some(vec!["*".into()]),
            probability: Some(0.005),
        }
    }
}

impl Config {
    fn from_value(value: Option<Value>) -> Config {
        let Some(value) = value else { return Config::default() };
        let number = |key: &str| value.get(key).and_then(Value::as_f64);
        Config {
            min_time_before_ms: number("minTimeBeforeFeedbackMs"),
            min_time_between_ms: number("minTimeBetweenFeedbackMs"),
            min_time_between_global_ms: number("minTimeBetweenGlobalFeedbackMs"),
            min_turns_before: number("minUserTurnsBeforeFeedback"),
            min_turns_between: number("minUserTurnsBetweenFeedback"),
            hide_thanks_after_ms: number("hideThanksAfterMs"),
            on_for_models: value
                .get("onForModels")
                .and_then(Value::as_array)
                .map(|models| models.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            probability: number("probability"),
        }
    }

    fn on_for(&self, model: &str) -> bool {
        self.on_for_models.as_ref().is_some_and(|models| models.iter().any(|entry| entry == "*" || entry == model))
    }

    fn thanks_for(&self) -> Duration {
        Duration::from_millis(self.hide_thanks_after_ms.filter(|ms| ms.is_finite() && *ms > 0.0).map_or(0, |ms| ms as u64))
    }
}

fn below(a: f64, b: Option<f64>) -> bool {
    b.is_some_and(|b| a < b)
}

pub(super) struct Scene<'a> {
    pub loading: bool,
    pub dialog: bool,
    pub numbered_reply: bool,
    pub model: &'a str,
    pub disabled: bool,
    pub privacy_off: bool,
    pub policy_allows: bool,
    pub forced: bool,
    pub rate: Option<f64>,
    pub global_last_shown_ms: Option<f64>,
    pub now_ms: f64,
}

struct DigitReader {
    since: Instant,
    grace: Duration,
    once: bool,
    fired: bool,
    initial: String,
    seen: String,
    due: Option<(Instant, String)>,
}

fn azerty(text: &str) -> Option<&'static str> {
    Some(match text {
        "&" => "1",
        "\u{e9}" => "2",
        "\"" => "3",
        "'" => "4",
        "(" => "5",
        "-" | "\u{a7}" => "6",
        "\u{e8}" => "7",
        "_" => "8",
        "\u{e7}" => "9",
        "\u{e0}" => "0",
        _ => return None,
    })
}

fn digit_of(text: &str) -> String {
    azerty(text).map_or_else(|| crate::unicode_norm::nfkc(text), str::to_string)
}

fn single(text: &str) -> bool {
    text.encode_utf16().count() == 1
}

impl DigitReader {
    fn new(now: Instant, grace: Duration, once: bool, input: &str) -> DigitReader {
        DigitReader { since: now, grace, once, fired: false, initial: input.to_string(), seen: input.to_string(), due: None }
    }

    fn in_grace(&self, now: Instant) -> bool {
        !self.grace.is_zero() && now < self.since + self.grace
    }

    fn observe(&mut self, input: &str, now: Instant, valid: impl Fn(&str) -> bool) {
        if input == self.seen {
            return;
        }
        self.seen = input.to_string();
        self.due = None;
        if (self.once && self.fired) || self.in_grace(now) || !single(input) {
            return;
        }
        let digit = crate::unicode_norm::nfkc(input);
        if valid(&digit) {
            self.due = Some((now + DEBOUNCE, digit));
        }
    }

    fn poll(&mut self, now: Instant) -> Option<String> {
        let (at, _) = self.due.as_ref()?;
        if now < *at {
            return None;
        }
        self.fired = true;
        self.due.take().map(|(_, digit)| digit)
    }

    fn next_due(&self) -> Option<Instant> {
        self.due.as_ref().map(|(at, _)| *at)
    }

    fn enter(&mut self, input: &str, now: Instant, valid: impl Fn(&str) -> bool) -> Option<String> {
        if (self.once && self.fired) || !single(input) || input == self.initial || self.in_grace(now) {
            return None;
        }
        let normal = crate::unicode_norm::nfkc(input);
        let digit = if valid(&normal) { normal } else { azerty(input).map(str::to_string).unwrap_or(normal) };
        if !valid(&digit) {
            return None;
        }
        self.fired = true;
        self.due = None;
        Some(digit)
    }
}

fn survey_digit(digit: &str) -> bool {
    Response::from_digit(digit).is_some()
}

fn follow_up_digit(digit: &str) -> bool {
    digit == "1"
}

pub(super) struct FeedbackSurvey {
    state: State,
    response: Option<Response>,
    mounted: Instant,
    submit_count: u64,
    last_shown: Option<(Instant, u64)>,
    sample: Option<(u64, bool)>,
    loading: bool,
    loading_ended: Option<Instant>,
    due: Option<Instant>,
    reader: Option<DigitReader>,
    drawn: bool,
    config: Option<Config>,
    shown_at_ms: Option<f64>,
    typing_until: Option<Instant>,
}

impl Default for FeedbackSurvey {
    fn default() -> FeedbackSurvey {
        FeedbackSurvey::new(Instant::now())
    }
}

impl FeedbackSurvey {
    fn new(now: Instant) -> FeedbackSurvey {
        FeedbackSurvey {
            state: State::Closed,
            response: None,
            mounted: now,
            submit_count: 0,
            last_shown: None,
            sample: None,
            loading: false,
            loading_ended: None,
            due: None,
            reader: None,
            drawn: false,
            config: None,
            shown_at_ms: None,
            typing_until: None,
        }
    }

    #[cfg(test)]
    pub(super) fn state(&self) -> State {
        self.state
    }

    fn config(&mut self) -> &Config {
        self.config.get_or_insert_with(|| Config::from_value(crate::config::growthbook_feature("tengu_feedback_survey_config")))
    }

    pub(super) fn mark_submit(&mut self) {
        self.submit_count += 1;
    }

    pub(super) fn note_keyed(&mut self, draft: &str, now: Instant) {
        let running = self.typing_until.filter(|until| *until > now).map(|until| (until - now).min(TYPING_HOLD));
        let wanted = if !draft.trim().is_empty() {
            TYPING_HOLD
        } else if running.is_some() {
            EMPTY_TYPING_HOLD
        } else {
            Duration::ZERO
        };
        let hold = wanted.max(running.unwrap_or(Duration::ZERO));
        self.typing_until = (hold > Duration::ZERO).then(|| now + hold);
        if let Some(until) = self.typing_until {
            super::frame_clock::pass_at(until);
        }
    }

    fn typing(&self, now: Instant) -> bool {
        self.typing_until.is_some_and(|until| now < until)
    }

    pub(super) fn typing_until(&self, now: Instant) -> Option<Instant> {
        self.typing_until.filter(|until| now < *until)
    }

    fn set_loading(&mut self, loading: bool, now: Instant) {
        if self.loading && !loading {
            self.loading_ended = Some(now);
        }
        self.loading = loading;
    }

    fn idle(&self, now: Instant) -> bool {
        !self.loading && self.loading_ended.is_none_or(|ended| now >= ended + IDLE_AFTER)
    }

    fn spaced(&mut self, now: Instant) -> bool {
        let count = self.submit_count as f64;
        let (mounted, last_shown) = (self.mounted, self.last_shown);
        let config = self.config();
        match last_shown {
            Some((at, shown_count)) => {
                !below(now.duration_since(at).as_millis() as f64, config.min_time_between_ms)
                    && !config.min_turns_between.is_some_and(|turns| count < shown_count as f64 + turns)
            }
            None => {
                !below(now.duration_since(mounted).as_millis() as f64, config.min_time_before_ms)
                    && !config.min_turns_before.is_some_and(|turns| count < turns)
            }
        }
    }

    fn may_ask_soon(&mut self, now: Instant, forced: bool) -> bool {
        self.state == State::Closed && self.idle(now) && ((forced && self.last_shown.is_none()) || self.spaced(now))
    }

    fn may_open(&mut self, now: Instant, scene: &Scene, random: impl FnOnce() -> f64) -> bool {
        if self.state != State::Closed || scene.loading || !self.idle(now) || self.typing(now) || scene.numbered_reply || scene.dialog {
            return false;
        }
        if scene.disabled || scene.privacy_off || !scene.policy_allows {
            return false;
        }
        if scene.forced && self.last_shown.is_none() {
            return true;
        }
        if !self.config().on_for(scene.model) || !self.spaced(now) {
            return false;
        }
        if self.sample.is_none_or(|(at, _)| at != self.submit_count) {
            let chance = scene.rate.or(self.config().probability);
            let draw = random();
            self.sample = Some((self.submit_count, chance.is_some_and(|chance| draw <= chance)));
        }
        if !self.sample.is_some_and(|(_, sampled)| sampled) {
            return false;
        }
        let between = self.config().min_time_between_global_ms;
        if let Some(last) = scene.global_last_shown_ms.filter(|last| *last != 0.0) {
            if below(scene.now_ms - last, between) {
                return false;
            }
        }
        true
    }

    fn note_shown(&mut self, now: Instant, now_ms: f64) {
        self.last_shown = Some((now, self.submit_count));
        self.shown_at_ms = Some(now_ms);
    }

    fn open(&mut self, now: Instant, now_ms: f64, input: &str) {
        if self.state != State::Closed {
            return;
        }
        self.state = State::Open;
        self.drawn = false;
        self.reader = Some(DigitReader::new(now, MOUNT_GRACE, false, input));
        self.note_shown(now, now_ms);
    }

    fn select(&mut self, response: Response, now: Instant, now_ms: f64, policy_allows: bool) {
        if self.state != State::Open {
            return;
        }
        self.reader = None;
        self.response = Some(response);
        if response == Response::Dismissed {
            self.commit(now, now_ms, policy_allows);
            return;
        }
        self.state = State::Pending;
        self.due = Some(now + PENDING);
    }

    fn commit(&mut self, now: Instant, now_ms: f64, policy_allows: bool) {
        let Some(response) = self.response else { return };
        self.due = None;
        if response != Response::Dismissed && !policy_allows {
            self.close();
            return;
        }
        self.note_shown(now, now_ms);
        if response == Response::Dismissed {
            self.close();
            return;
        }
        self.state = State::Thanks;
        let thanks = self.config().thanks_for();
        self.due = Some(now + thanks);
        self.reader = Some(DigitReader::new(now, Duration::ZERO, true, ""));
    }

    fn close(&mut self) {
        self.state = State::Closed;
        self.response = None;
        self.due = None;
        self.reader = None;
    }

    fn undo(&mut self, input: &str, now: Instant) -> bool {
        if self.state != State::Pending {
            return false;
        }
        self.state = State::Open;
        self.response = None;
        self.due = None;
        self.reader = Some(DigitReader::new(now, MOUNT_GRACE, false, input));
        true
    }

    fn abandon(&mut self) {
        if self.state != State::Open {
            return;
        }
        self.close();
    }

    fn tick(&mut self, now: Instant, now_ms: f64, policy_allows: bool) {
        if self.due.is_none_or(|due| now < due) {
            return;
        }
        match self.state {
            State::Pending => self.commit(now, now_ms, policy_allows),
            State::Thanks => self.close(),
            State::Closed | State::Open => self.due = None,
        }
    }

    fn read_open(&mut self, input: &str, now: Instant) -> Option<Response> {
        let shown = if single(input) { digit_of(input) } else { input.to_string() };
        if !shown.is_empty() && !survey_digit(&shown) {
            if self.drawn {
                self.abandon();
            }
            return None;
        }
        self.drawn = true;
        let reader = self.reader.as_mut()?;
        reader.observe(input, now, survey_digit);
        reader.poll(now).and_then(|digit| Response::from_digit(&digit))
    }

    fn read_thanks(&mut self, input: &str, now: Instant) -> bool {
        let Some(reader) = self.reader.as_mut() else { return false };
        reader.observe(input, now, follow_up_digit);
        reader.poll(now).is_some()
    }

    fn next_due(&self) -> Option<Instant> {
        [self.due, self.reader.as_ref().and_then(DigitReader::next_due)].into_iter().flatten().min()
    }
}

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

fn privacy_off() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_FEEDBACK_SURVEY_FOR_OTEL") {
        return false;
    }
    crate::config::env_set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
        || crate::config::env_set("DISABLE_TELEMETRY")
        || crate::config::env_flag("DO_NOT_TRACK") == Some(true)
}

fn numbered_line(text: &str) -> bool {
    static NUMBERED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?m)^[ \t]*\d{1,2}[.)][ \t]").expect("valid regex"));
    NUMBERED.is_match(text)
}

fn feedback_available() -> bool {
    crate::feedback::gate::refusal("/feedback").is_none()
}

pub(super) async fn service(app: &mut super::App) {
    let now = Instant::now();
    let survey = &mut app.feedback_survey;
    survey.set_loading(app.agent.is_some(), now);
    let allows = || crate::policy_limits::allowed("allow_product_feedback");
    if survey.due.is_some_and(|due| now >= due) {
        let was = survey.state;
        survey.tick(now, now_ms(), allows());
        if was != survey.state {
            super::frame_clock::changed();
        }
    }
    let state = survey.state;
    match state {
        State::Open => {
            let was = survey.state;
            if let Some(response) = survey.read_open(&app.input.text, now) {
                app.input.set(String::new());
                survey.select(response, now, now_ms(), allows());
            }
            if was != survey.state {
                super::frame_clock::changed();
            }
        }
        State::Thanks if feedback_available() => {
            if survey.read_thanks(&app.input.text, now) {
                request_feedback(app).await;
            }
        }
        State::Thanks | State::Pending => {}
        State::Closed if survey.may_ask_soon(now, crate::env_registry::env_bool("CLAUDE_FORCE_DISPLAY_SURVEY")) => {
            let numbered_reply = app.items.iter().rev().find_map(|item| match item {
                super::UiItem::Assistant { text, .. } => Some(numbered_line(text)),
                _ => None,
            });
            let scene = Scene {
                loading: app.agent.is_some(),
                dialog: app.dialog_active(),
                numbered_reply: numbered_reply.unwrap_or(false),
                model: &app.model,
                disabled: crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY"),
                privacy_off: privacy_off(),
                policy_allows: allows(),
                forced: crate::env_registry::env_bool("CLAUDE_FORCE_DISPLAY_SURVEY"),
                rate: crate::config::settings_value(&app.cwd, "feedbackSurveyRate").and_then(|rate| rate.as_f64()),
                global_last_shown_ms: crate::config::read_global_root()
                    .get("feedbackSurveyState")
                    .and_then(|state| state.get("lastShownTime"))
                    .and_then(Value::as_f64),
                now_ms: now_ms(),
            };
            let survey = &mut app.feedback_survey;
            if survey.may_open(now, &scene, || (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u128 << 53) as f64) {
                survey.open(now, scene.now_ms, &app.input.text);
                super::frame_clock::changed();
            }
        }
        State::Closed => {}
    }
    let survey = &mut app.feedback_survey;
    if let Some(at) = survey.shown_at_ms.take() {
        let stored = crate::config::read_global_root().get("feedbackSurveyState").and_then(|state| state.get("lastShownTime")).and_then(Value::as_f64);
        if stored != Some(at) {
            crate::config::set_global_setting("feedbackSurveyState", serde_json::json!({ "lastShownTime": at as i64 }));
        }
    }
    if let Some(due) = survey.next_due() {
        super::frame_clock::pass_at(due);
    }
}

async fn request_feedback(app: &mut super::App) {
    app.feedback_survey.close();
    app.input.set("/feedback".into());
    super::frame_clock::changed();
    Box::pin(app.submit()).await;
}

pub(super) async fn enter(app: &mut super::App) -> bool {
    let now = Instant::now();
    let survey = &mut app.feedback_survey;
    match survey.state {
        State::Open => {
            let Some(response) = survey.reader.as_mut().and_then(|reader| reader.enter(&app.input.text, now, survey_digit)).and_then(|digit| Response::from_digit(&digit)) else {
                return false;
            };
            app.input.set(String::new());
            survey.select(response, now, now_ms(), crate::policy_limits::allowed("allow_product_feedback"));
            super::frame_clock::changed();
            true
        }
        State::Thanks if feedback_available() => {
            if survey.reader.as_mut().and_then(|reader| reader.enter(&app.input.text, now, follow_up_digit)).is_none() {
                return false;
            }
            request_feedback(app).await;
            true
        }
        _ => false,
    }
}

pub(super) fn escape(app: &mut super::App) -> bool {
    let taken = app.feedback_survey.undo(&app.input.text, Instant::now());
    if taken {
        super::frame_clock::changed();
    }
    taken
}

pub(super) fn lines(app: &super::App, width: u16) -> Vec<Line<'static>> {
    let survey = &app.feedback_survey;
    let input = &app.input.text;
    match survey.state {
        State::Open => {
            let shown = if single(input) { digit_of(input) } else { input.clone() };
            if !shown.is_empty() && !survey_digit(&shown) {
                return Vec::new();
            }
            question_lines(&app.theme, width)
        }
        State::Pending => pending_lines(&app.theme, survey.response),
        State::Thanks => thanks_lines(&app.theme, survey.response, feedback_available()),
        State::Closed => Vec::new(),
    }
}

fn question_lines(theme: &Theme, width: u16) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from("")];
    let lead = vec![Span::styled("⏺", Style::default().fg(theme.suggestion)), Span::raw(" ")];
    lines.extend(super::wrap_reply_line(vec![Span::styled(QUESTION, Style::default().add_modifier(Modifier::BOLD))], lead, width as usize));
    let mut row = vec![Span::raw("  ")];
    for (digit, label) in CHOICES {
        let text = format!(": {label}");
        let pad = CHOICE_WIDTH.saturating_sub(digit.len() + text.len());
        row.push(Span::styled(digit, Style::default().fg(theme.suggestion)));
        row.push(Span::raw(format!("{text}{}", " ".repeat(pad))));
    }
    lines.push(Line::from(row));
    lines
}

fn pending_lines(theme: &Theme, response: Option<Response>) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let label = response.map_or("", Response::label);
    vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("Feedback: ", dim),
            Span::styled(label, dim.fg(theme.text)),
            Span::styled(" \u{b7} Esc to undo", dim),
        ]),
    ]
}

fn thanks_lines(theme: &Theme, response: Option<Response>, feedback: bool) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let mut lines = vec![Line::from(""), Line::from(Span::styled(THANKS, Style::default().fg(theme.success)))];
    match response.filter(|response| *response != Response::Dismissed) {
        Some(response) if feedback => lines.push(Line::from(vec![
            Span::styled("(Optional) Press [", dim),
            Span::styled("1", dim.fg(theme.suggestion)),
            Span::styled(format!("] to {} \u{b7} /feedback", response.follow_up()), dim),
        ])),
        _ if feedback => lines.push(Line::from(Span::styled("Use /feedback to share detailed feedback anytime.", dim))),
        _ => {}
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(model: &str) -> Scene<'_> {
        Scene {
            loading: false,
            dialog: false,
            numbered_reply: false,
            model,
            disabled: false,
            privacy_off: false,
            policy_allows: true,
            forced: false,
            rate: None,
            global_last_shown_ms: None,
            now_ms: 1e12,
        }
    }

    fn fresh(at: Instant) -> FeedbackSurvey {
        let mut survey = FeedbackSurvey::new(at);
        survey.config = Some(Config::default());
        survey
    }

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn the_gate_waits_for_ten_minutes_and_five_prompts_then_draws_once_per_prompt() {
        let start = Instant::now();
        let mut survey = fresh(start);
        let later = start + Duration::from_millis(600_000);
        for _ in 0..4 {
            survey.mark_submit();
        }
        assert!(!survey.may_open(later, &scene("claude-opus"), || 0.0), "four prompts are too few");
        survey.mark_submit();
        assert!(!survey.may_open(start + Duration::from_millis(599_999), &scene("claude-opus"), || 0.0), "before ten minutes");
        let mut draws = 0;
        assert!(!survey.may_open(later, &scene("claude-opus"), || {
            draws += 1;
            0.006
        }));
        assert!(!survey.may_open(later, &scene("claude-opus"), || {
            draws += 1;
            0.0
        }), "the draw stands until the next prompt");
        assert_eq!(draws, 1);
        survey.mark_submit();
        assert!(survey.may_open(later, &scene("claude-opus"), || 0.005));
        survey.mark_submit();
        assert!(!survey.may_open(later, &Scene { rate: Some(0.0), ..scene("claude-opus") }, || 0.001));
        survey.mark_submit();
        assert!(survey.may_open(later, &Scene { rate: Some(1.0), ..scene("claude-opus") }, || 0.9));
    }

    #[test]
    fn the_gate_holds_for_busy_sessions_policy_privacy_and_the_global_spacing() {
        let start = Instant::now();
        let later = start + Duration::from_millis(600_000);
        let ready = || {
            let mut survey = fresh(start);
            for _ in 0..5 {
                survey.mark_submit();
            }
            survey
        };
        let holds: [Scene; 7] = [
            Scene { loading: true, ..scene("m") },
            Scene { dialog: true, ..scene("m") },
            Scene { numbered_reply: true, ..scene("m") },
            Scene { disabled: true, ..scene("m") },
            Scene { privacy_off: true, ..scene("m") },
            Scene { policy_allows: false, ..scene("m") },
            Scene { global_last_shown_ms: Some(1e12 - 99_999_999.0), ..scene("m") },
        ];
        for (index, held) in holds.iter().enumerate() {
            assert!(!ready().may_open(later, held, || 0.0), "case {index}");
        }
        assert!(ready().may_open(later, &Scene { global_last_shown_ms: Some(1e12 - 1e8), ..scene("m") }, || 0.0));
        let mut survey = ready();
        survey.set_loading(true, later);
        survey.set_loading(false, later);
        assert!(!survey.may_open(later + Duration::from_millis(1999), &scene("m"), || 0.0));
        assert!(survey.may_open(later + IDLE_AFTER, &scene("m"), || 0.0));
        let mut survey = ready();
        survey.config = Some(Config { on_for_models: Some(vec!["claude-haiku".into()]), ..Config::default() });
        assert!(!survey.may_open(later, &scene("claude-opus"), || 0.0));
        assert!(survey.may_open(later, &scene("claude-haiku"), || 0.0));
        let mut survey = fresh(start);
        assert!(survey.may_open(start, &Scene { forced: true, ..scene("m") }, || 1.0));
        survey.open(start, 1e12, "");
        survey.close();
        assert!(!survey.may_open(start, &Scene { forced: true, ..scene("m") }, || 1.0));
    }

    #[test]
    fn typing_holds_the_survey_back_for_a_moment() {
        let start = Instant::now();
        let later = start + Duration::from_millis(600_000);
        let mut survey = fresh(start);
        for _ in 0..5 {
            survey.mark_submit();
        }
        survey.note_keyed("hel", later);
        assert!(!survey.may_open(later + Duration::from_millis(1499), &scene("m"), || 0.0));
        survey.note_keyed("", later + Duration::from_millis(1400));
        assert!(!survey.may_open(later + Duration::from_millis(1999), &scene("m"), || 0.0));
        assert!(survey.may_open(later + Duration::from_millis(2000), &scene("m"), || 0.0));
        let mut survey = fresh(start);
        for _ in 0..5 {
            survey.mark_submit();
        }
        survey.note_keyed("  ", later);
        assert!(survey.may_open(later, &scene("m"), || 0.0));
    }

    #[test]
    fn a_served_config_replaces_the_defaults_whole() {
        let config = Config::from_value(Some(serde_json::json!({ "probability": 1, "onForModels": ["*"] })));
        assert_eq!(config.min_time_before_ms, None);
        let start = Instant::now();
        let mut survey = fresh(start);
        survey.config = Some(config);
        assert!(survey.may_open(start, &scene("m"), || 0.5), "no timing holds it back");
        let mut survey = FeedbackSurvey::new(start);
        survey.config = Some(Config::from_value(Some(serde_json::json!({ "probability": 1 }))));
        assert!(!survey.may_open(start, &scene("m"), || 0.0), "without onForModels it is off");
    }

    #[test]
    fn spacing_after_an_appearance_counts_an_hour_and_ten_prompts() {
        let start = Instant::now();
        let mut survey = fresh(start);
        let shown = start + Duration::from_millis(600_000);
        for _ in 0..5 {
            survey.mark_submit();
        }
        survey.open(shown, 1e12, "");
        survey.select(Response::Dismissed, shown, 1e12, true);
        let hour = shown + Duration::from_millis(3_600_000);
        for _ in 0..9 {
            survey.mark_submit();
        }
        assert!(!survey.may_open(hour, &scene("m"), || 0.0), "nine prompts since");
        survey.mark_submit();
        assert!(!survey.may_open(hour - Duration::from_millis(1), &scene("m"), || 0.0), "under an hour");
        assert!(survey.may_open(hour, &scene("m"), || 0.0));
    }

    #[test]
    fn an_answer_waits_for_undo_then_thanks() {
        let start = Instant::now();
        let mut survey = fresh(start);
        survey.open(start, 1e12, "");
        assert_eq!(survey.shown_at_ms.take(), Some(1e12));
        let after_grace = start + MOUNT_GRACE;
        assert_eq!(survey.read_open("3", after_grace), None, "a digit stands for the debounce first");
        let answered = survey.read_open("3", after_grace + DEBOUNCE).expect("taken after the pause");
        assert_eq!(answered, Response::Good);
        survey.select(answered, after_grace + DEBOUNCE, 1e12, true);
        assert_eq!(survey.state(), State::Pending);
        assert_eq!(pending_lines(&Theme::default(), survey.response).iter().map(line_text).collect::<Vec<_>>(), ["", "Feedback: Good · Esc to undo"]);
        assert!(survey.undo("", after_grace + DEBOUNCE));
        assert_eq!(survey.state(), State::Open);
        let at = after_grace + DEBOUNCE + Duration::from_millis(10);
        survey.select(Response::Bad, at, 1e12, true);
        survey.tick(at + PENDING - Duration::from_millis(1), 1e12, true);
        assert_eq!(survey.state(), State::Pending);
        survey.tick(at + PENDING, 2e12, true);
        assert_eq!(survey.state(), State::Thanks);
        assert_eq!(survey.shown_at_ms, Some(2e12), "the answer counts as shown again");
        assert_eq!(
            thanks_lines(&Theme::default(), survey.response, true).iter().map(line_text).collect::<Vec<_>>(),
            ["", "Thanks for the feedback!", "(Optional) Press [1] to tell us what went wrong · /feedback"]
        );
        assert_eq!(thanks_lines(&Theme::default(), survey.response, false).len(), 2, "no /feedback, no offer");
        survey.tick(at + PENDING + Duration::from_millis(5000), 2e12, true);
        assert_eq!(survey.state(), State::Closed);
    }

    #[test]
    fn zero_dismisses_at_once_and_typing_over_abandons() {
        let start = Instant::now();
        let mut survey = fresh(start);
        survey.open(start, 1e12, "");
        survey.select(Response::Dismissed, start, 1e12, true);
        assert_eq!(survey.state(), State::Closed);
        survey.open(start, 1e12, "");
        assert_eq!(survey.read_open("", start), None);
        assert_eq!(survey.read_open("h", start), None);
        assert_eq!(survey.state(), State::Closed);
        let mut survey = fresh(start);
        survey.open(start, 1e12, "draft");
        assert_eq!(survey.read_open("draft", start), None);
        assert_eq!(survey.state(), State::Open);
    }

    #[test]
    fn without_the_policy_an_answer_is_dropped_unsent() {
        let start = Instant::now();
        let mut survey = fresh(start);
        survey.open(start, 1e12, "");
        survey.select(Response::Fine, start, 1e12, true);
        survey.tick(start + PENDING, 1e12, false);
        assert_eq!(survey.state(), State::Closed);
    }

    #[test]
    fn the_digit_reader_keeps_its_grace_debounce_enter_and_azerty_row() {
        let start = Instant::now();
        let mut reader = DigitReader::new(start, MOUNT_GRACE, false, "");
        reader.observe("2", start + Duration::from_millis(100), survey_digit);
        assert_eq!(reader.poll(start + Duration::from_secs(5)), None, "typed in the grace: not taken by the pause");
        assert_eq!(reader.enter("2", start + Duration::from_millis(599), survey_digit), None, "nor by Enter inside it");
        assert_eq!(reader.enter("2", start + MOUNT_GRACE, survey_digit).as_deref(), Some("2"));
        let mut reader = DigitReader::new(start, MOUNT_GRACE, false, "");
        reader.observe("\u{ff11}", start + MOUNT_GRACE, survey_digit);
        assert_eq!(reader.poll(start + MOUNT_GRACE + DEBOUNCE).as_deref(), Some("1"), "full-width digits fold");
        let mut reader = DigitReader::new(start, MOUNT_GRACE, false, "");
        reader.observe("&", start + MOUNT_GRACE, survey_digit);
        assert_eq!(reader.poll(start + Duration::from_secs(5)), None, "the AZERTY key waits for Enter");
        assert_eq!(reader.enter("&", start + Duration::from_secs(5), survey_digit).as_deref(), Some("1"));
        assert_eq!(reader.enter("7", start + Duration::from_secs(5), survey_digit), None);
        let mut once = DigitReader::new(start, Duration::ZERO, true, "");
        once.observe("1", start, follow_up_digit);
        assert!(once.poll(start + DEBOUNCE).is_some());
        once.observe("", start, follow_up_digit);
        once.observe("1", start, follow_up_digit);
        assert_eq!(once.poll(start + Duration::from_secs(5)), None, "the follow-up reads one digit");
    }

    #[test]
    fn the_question_draws_its_bullet_and_ten_column_choices() {
        let rows: Vec<String> = question_lines(&Theme::default(), 80).iter().map(line_text).collect();
        assert_eq!(rows, ["", "⏺ How is Claude doing this session? (optional)", "  1: Bad    2: Fine   3: Good   0: Dismiss"]);
        assert!(numbered_line("Pick one:\n  1. this\n2) that"));
        assert!(!numbered_line("In 2025. we shipped"));
    }
}
