mod auto_default_nudge;
mod cost;
mod fullscreen_upsell;
mod dialogs;
mod held;
pub(in crate::tui) mod ide;
mod recommend;

use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use ratatui::text::{Line, Span};

use super::App;

pub(crate) use recommend::take_hints;

const REVEAL_GRACE: Duration = Duration::from_millis(150);

pub(super) const INPUT_GRACE: Duration = Duration::from_millis(250);

const NON_BLOCKING: [&str; 5] = ["lsp_recommendation", "plugin_hint", "left_arrow_confirm", "ide_onboarding", "transcript_share"];

pub(super) const SUGGESTION_CUE: &str = "MikMik has a suggestion for you. It shows once you send or clear what you're typing.";


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Under,
    #[cfg_attr(not(test), allow(dead_code))]
    Queue,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HideWhile {
    pub panel: bool,
    pub draft: bool,
}

impl HideWhile {
    const PANEL: HideWhile = HideWhile { panel: true, draft: false };
    const NONE: HideWhile = HideWhile { panel: false, draft: false };
    const PANEL_AND_DRAFT: HideWhile = HideWhile { panel: true, draft: true };
}

pub(super) trait Payload {
    fn kind(&self) -> &'static str;
}

#[derive(Clone, Debug)]
pub(super) struct Request<P> {
    pub payload: P,
    pub place: Option<Place>,
    pub ask_order: Option<f64>,
    pub user_invoked: bool,
    pub hide_while: HideWhile,
    pub holds_top: bool,
    pub yields: bool,
    pub succeeds: bool,
    pub kept: bool,
}

impl<P> Request<P> {
    pub(super) fn new(payload: P, hide_while: HideWhile) -> Request<P> {
        Request {
            payload,
            place: None,
            ask_order: None,
            user_invoked: false,
            hide_while,
            holds_top: false,
            yields: false,
            succeeds: false,
            kept: false,
        }
    }

    pub(super) fn under(mut self) -> Request<P> {
        self.place = Some(Place::Under);
        self
    }
}

#[derive(Clone, Debug)]
pub(super) struct Entry<P> {
    pub id: u64,
    pub request: Request<P>,
    pub shown_at: Option<Instant>,
    pub reveal_seq: u32,
}

impl<P> Entry<P> {
    fn yields_holding(&self) -> bool {
        self.request.yields && self.request.holds_top
    }
}

fn same_class<P>(a: &Request<P>, b: &Request<P>) -> bool {
    a.user_invoked == b.user_invoked
}

pub(super) struct Store<P> {
    open: Vec<Entry<P>>,
    next_id: u64,
    bare_top_closed: Option<Instant>,
}

impl<P: Payload> Default for Store<P> {
    fn default() -> Self {
        Store { open: Vec::new(), next_id: 0, bare_top_closed: None }
    }
}

impl<P: Payload> Store<P> {
    fn sits_under(request: &Request<P>) -> bool {
        request.place == Some(Place::Under) && NON_BLOCKING.contains(&request.payload.kind())
    }

    fn floor(open: &[Entry<P>]) -> usize {
        let last_yield = open.iter().rposition(|entry| entry.request.yields).map_or(0, |index| index + 1);
        open[..last_yield]
            .iter()
            .rposition(|entry| if entry.request.yields { !entry.yields_holding() } else { Self::sits_under(&entry.request) })
            .map_or(0, |index| index + 1)
    }

    fn queue_slot(open: &[Entry<P>], request: &Request<P>) -> Option<usize> {
        let order = request.ask_order.unwrap_or(f64::INFINITY);
        let ordered = |entry: &Entry<P>| entry.request.ask_order.is_some();
        let mut slot = open.iter().position(|entry| entry.request.place.is_some() && entry.request.ask_order.is_some_and(|at| at <= order));
        if slot.is_none() {
            let last_queued = open.iter().rposition(|entry| entry.request.place == Some(Place::Queue) && ordered(entry));
            let last_placed = open.iter().rposition(|entry| entry.request.place.is_some() && ordered(entry));
            let after = last_placed.map_or(0, |index| index + 1);
            let interloper = open[after..]
                .iter()
                .any(|entry| entry.request.ask_order.is_none() && !entry.request.holds_top && !entry.request.user_invoked);
            slot = match last_queued {
                Some(_) if !interloper => Some(after),
                _ => open.iter().position(|entry| entry.request.place.is_none() && ordered(entry)),
            };
        }
        let mut slot = slot?;
        if let Some(first_unplaced) = open.iter().position(|entry| entry.request.place.is_none() && ordered(entry)) {
            slot = slot.min(first_unplaced);
        }
        open[slot..].iter().any(|entry| !entry.request.user_invoked).then_some(slot)
    }

    pub(super) fn open(&mut self, request: Request<P>, now: Instant) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let entry = |request: Request<P>, shown_at: Option<Instant>| Entry { id, request, shown_at, reveal_seq: 0 };
        if request.place == Some(Place::Queue) {
            if let Some(slot) = Self::queue_slot(&self.open, &request) {
                self.open.insert(slot, entry(request, None));
                return id;
            }
        }
        let top = self.open.iter().rposition(|entry| !entry.request.user_invoked);
        let held = top.is_some_and(|index| {
            let top = &self.open[index];
            top.request.holds_top
                && same_class(&top.request, &request)
                && !request.succeeds
                && (!top.request.yields || request.hide_while.panel)
        });
        if held && request.place.is_none() && request.ask_order.is_some() {
            let index = top.expect("a held top");
            self.open.insert(index, entry(request, None));
            return id;
        }
        let behind = request.yields || Self::sits_under(&request);
        let scan: &[Entry<P>] = if request.hide_while.panel { &[] } else { &self.open };
        let start = if behind {
            0
        } else {
            Self::floor(&self.open).max(scan.iter().rposition(Entry::yields_holding).map_or(0, |index| index + 1))
        };
        let slides = request.place == Some(Place::Under) || held || behind;
        if slides && self.open[start..].iter().any(|entry| !entry.request.user_invoked && (behind || held || !entry.request.yields)) {
            self.open.insert(start, entry(request, None));
            return id;
        }
        let fresh = self.open.iter().any(|entry| same_class(&entry.request, &request))
            || (!request.user_invoked && self.open.iter().any(|entry| entry.request.user_invoked))
            || (!request.user_invoked && self.bare_top_closed.is_some_and(|at| now.saturating_duration_since(at) < REVEAL_GRACE));
        let shown_at = fresh.then_some(now);
        if request.yields {
            self.open.insert(0, entry(request, shown_at));
        } else {
            self.open.push(entry(request, shown_at));
        }
        id
    }

    pub(super) fn top(&self) -> Option<&Entry<P>> {
        self.open.iter().rev().find(|entry| !entry.request.user_invoked)
    }

    pub(super) fn top_mut(&mut self) -> Option<&mut Entry<P>> {
        self.open.iter_mut().rev().find(|entry| !entry.request.user_invoked)
    }

    pub(super) fn close(&mut self, id: u64, now: Instant) -> Option<Entry<P>> {
        let index = self.open.iter().position(|entry| entry.id == id)?;
        let class: Vec<usize> = (0..self.open.len()).filter(|at| same_class(&self.open[*at].request, &self.open[index].request)).collect();
        let was_top = class.last() == Some(&index);
        let below = class.len().checked_sub(2).map(|at| class[at]);
        if was_top && below.is_none() && !self.open[index].request.user_invoked {
            self.bare_top_closed = Some(now);
        }
        if let (true, Some(below)) = (was_top, below) {
            let revealed = &mut self.open[below];
            revealed.shown_at = Some(now);
            revealed.reveal_seq += 1;
        }
        Some(self.open.remove(index))
    }

    #[cfg(test)]
    fn kinds(&self) -> Vec<&'static str> {
        self.open.iter().map(|entry| entry.request.payload.kind()).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hidden {
    Panel,
    Draft,
}

pub(super) fn hidden(hide_while: HideWhile, panel_open: bool, draft: &str) -> Option<Hidden> {
    if hide_while.panel && panel_open {
        Some(Hidden::Panel)
    } else if hide_while.draft && !draft.trim().is_empty() {
        Some(Hidden::Draft)
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub(super) enum Ask {
    IdeOnboarding(dialogs::IdeOnboarding),
    LeftArrowConfirm(dialogs::LeftConfirm),
    LspRecommendation(dialogs::PluginOffer),
    PluginHint(dialogs::PluginOffer),
    #[cfg_attr(not(test), allow(dead_code))]
    TranscriptShare(dialogs::TranscriptShare),
    CostThreshold,
    HeldMessage(held::HeldPeer),
    FullscreenUpsell(fullscreen_upsell::Upsell),
    AutoDefaultNudge(auto_default_nudge::Nudge),
}

impl Payload for Ask {
    fn kind(&self) -> &'static str {
        match self {
            Ask::IdeOnboarding(_) => "ide_onboarding",
            Ask::LeftArrowConfirm(_) => "left_arrow_confirm",
            Ask::LspRecommendation(_) => "lsp_recommendation",
            Ask::PluginHint(_) => "plugin_hint",
            Ask::TranscriptShare(_) => "transcript_share",
            Ask::CostThreshold => "cost_threshold",
            Ask::HeldMessage(_) => "peer_inbound_approval",
            Ask::FullscreenUpsell(_) => "fullscreen_upsell",
            Ask::AutoDefaultNudge(_) => "auto_default_nudge",
        }
    }
}

impl Ask {
    fn hide_while(&self) -> HideWhile {
        match self {
            Ask::IdeOnboarding(_) => HideWhile::PANEL,
            Ask::LeftArrowConfirm(_) => HideWhile::NONE,
            Ask::LspRecommendation(_) | Ask::PluginHint(_) | Ask::TranscriptShare(_) | Ask::AutoDefaultNudge(_) => HideWhile::PANEL_AND_DRAFT,
            Ask::CostThreshold | Ask::HeldMessage(_) | Ask::FullscreenUpsell(_) => HideWhile::PANEL,
        }
    }

    #[cfg(test)]
    fn results(&self) -> &'static [&'static str] {
        match self {
            Ask::IdeOnboarding(_) => &["dismissed", "cancelled"],
            Ask::LeftArrowConfirm(_) => &["confirm", "stay", "cancelled"],
            Ask::LspRecommendation(_) => &["yes", "no", "timeout", "never", "disable", "cancelled"],
            Ask::PluginHint(_) => &["yes", "no", "disable", "cancelled"],
            Ask::TranscriptShare(_) => &["yes", "no", "dont_ask_again", "dismissed", "keys_taken", "cancelled"],
            Ask::CostThreshold => &["acknowledged", "cancelled"],
            Ask::HeldMessage(_) => &["approve", "deny", "cancelled"],
            Ask::FullscreenUpsell(_) => &["accept", "dismiss", "cancelled"],
            Ask::AutoDefaultNudge(_) => &["accept", "decline", "cancelled"],
        }
    }

    fn request(self) -> Request<Ask> {
        let hide_while = self.hide_while();
        Request::new(self, hide_while)
    }
}

pub(super) enum AskKey {
    Ignored,
    Taken,
    LeftConfirmed,
}

#[derive(Default)]
pub(super) struct Asks {
    store: Store<Ask>,
    recommend: recommend::Recommend,
    ide: ide::Check,
    left_confirmed: bool,
    cost: cost::Watch,
    held: held::Watch,
    nudge: Option<auto_default_nudge::Nudge>,
}

impl App {
    fn ask_shown(&self) -> Option<&Entry<Ask>> {
        let top = self.asks.store.top()?;
        if self.dialog_active() || hidden(top.request.hide_while, false, &self.input.text).is_some() {
            return None;
        }
        Some(top)
    }

    pub(super) fn ask_key_scope(&self) -> Option<(&'static [&'static str], Option<bool>)> {
        match &self.ask_shown()?.request.payload {
            Ask::HeldMessage(peer) if peer.chord_live() => Some((&["HeldMessage", "Confirmation", "Select"], Some(false))),
            Ask::HeldMessage(_) => Some((&["Confirmation", "Select"], Some(false))),
            _ => None,
        }
    }

    fn raise_ask(&mut self, request: Request<Ask>) -> u64 {
        let id = self.asks.store.open(request, Instant::now());
        self.repin();
        id
    }

    pub(super) fn raise_ide_onboarding(&mut self, ide: &str, installed_version: Option<String>) {
        if ide::shown_before() || self.remote_attached() || super::background::background_session() {
            return;
        }
        let onboarding = dialogs::IdeOnboarding { ide_type: Some(ide.to_string()), installed_version };
        self.raise_ask(Ask::IdeOnboarding(onboarding).request().under());
    }

    pub(super) fn ask_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        let top = self.ask_shown()?;
        // The dialogs count down and hold their keys for a grace after they
        // show: what they draw moves with the clock.
        super::frame_clock::live();
        Some(dialogs::lines(&top.request.payload, width, &self.theme, Instant::now()))
    }

    pub(super) fn ask_cue_lines(&self, width: u16) -> Vec<Line<'static>> {
        let Some(top) = self.asks.store.top() else { return Vec::new() };
        // A held question outranks a held suggestion: one cue shows.
        if self.dialog_active() || self.permission_held_by_draft() || hidden(top.request.hide_while, false, &self.input.text) != Some(Hidden::Draft) {
            return Vec::new();
        }
        cue_lines(SUGGESTION_CUE, width, &self.theme)
    }
}

pub(super) fn cue_lines(cue: &str, width: u16, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
    super::misc_panels::wrap(cue, width.max(1) as usize)
        .into_iter()
        .map(|row| Line::from(Span::styled(row, theme.dim_style())))
        .collect()
}

impl App {
    pub(super) fn ask_key(&mut self, key: KeyEvent) -> AskKey {
        let Some(id) = self.ask_shown().map(|entry| entry.id) else { return AskKey::Ignored };
        let now = Instant::now();
        let outcome = match self.asks.store.top_mut() {
            Some(entry) => dialogs::key(&mut entry.request.payload, key, now),
            None => return AskKey::Ignored,
        };
        match outcome {
            dialogs::Outcome::Stay => AskKey::Taken,
            // Ctrl-C and Ctrl-D reach the session's own exit handling.
            dialogs::Outcome::Pass => AskKey::Ignored,
            // Typing moves on from the question; the key is the prompt's.
            dialogs::Outcome::Typed => {
                self.settle_ask(id, "cancelled");
                AskKey::Ignored
            }
            dialogs::Outcome::Answer(result) => {
                if self.settle_ask(id, result) {
                    AskKey::LeftConfirmed
                } else {
                    AskKey::Taken
                }
            }
        }
    }

    fn settle_ask(&mut self, id: u64, result: &'static str) -> bool {
        let Some(entry) = self.asks.store.close(id, Instant::now()) else { return false };
        self.hint_at = Instant::now();
        self.repin();
        match entry.request.payload {
            Ask::IdeOnboarding(_) => false,
            Ask::LeftArrowConfirm(confirm) => {
                dialogs::log_left_confirm(&confirm, result == "confirm");
                if result == "confirm" {
                    self.asks.left_confirmed = true;
                }
                result == "confirm"
            }
            Ask::LspRecommendation(offer) => {
                let notice = self.asks.recommend.lsp_answered(&offer, result);
                self.take_install(notice);
                false
            }
            Ask::PluginHint(offer) => {
                let notice = self.asks.recommend.hint_answered(&offer, result);
                self.take_install(notice);
                false
            }
            Ask::TranscriptShare(_) => {
                if result == "dont_ask_again" {
                    let _ = crate::config::transact_global(|root| {
                        root["transcriptShareDismissed"] = serde_json::Value::Bool(true);
                        Ok(())
                    });
                }
                false
            }
            Ask::CostThreshold => {
                if result == "acknowledged" {
                    cost::acknowledge();
                    self.asks.cost.settle();
                }
                false
            }
            Ask::FullscreenUpsell(_) => {
                self.fullscreen_upsell_answered(result);
                false
            }
            Ask::AutoDefaultNudge(nudge) => {
                self.auto_default_nudge_answered(&nudge, result);
                false
            }
            Ask::HeldMessage(peer) => {
                self.settle_held(peer, result);
                false
            }
        }
    }

    fn take_install(&mut self, started: Option<recommend::Install>) {
        if let Some(install) = started {
            self.asks.recommend.installs.push(install);
        }
    }

    pub(super) fn left_arrow_asks(&mut self) -> bool {
        if std::mem::take(&mut self.asks.left_confirmed) {
            return false;
        }
        let Some(confirm) = dialogs::LeftConfirm::gather(self) else { return false };
        self.raise_ask(Ask::LeftArrowConfirm(confirm).request());
        true
    }

    pub(super) fn left_abandoned_tasks(&self) -> usize {
        dialogs::LeftConfirm::gather(self).map_or(0, |confirm| confirm.abandoned())
    }

    pub(super) fn service_asks(&mut self) {
        self.service_held();
        let now = Instant::now();
        let shown = self.ask_shown().map(|entry| entry.id);
        let mut expired = None;
        let mut first_reveal = false;
        for entry in self.asks.store.open.iter_mut() {
            let visible = Some(entry.id) == shown;
            match dialogs::mount(&mut entry.request.payload, visible, now) {
                dialogs::Mount::Expired(result) => expired = Some((entry.id, result)),
                dialogs::Mount::FirstReveal => first_reveal = true,
                dialogs::Mount::Quiet => {}
            }
        }
        if first_reveal {
            ide::mark_shown();
        }
        if let Some((id, result)) = expired {
            self.settle_ask(id, result);
        }
        let busy = self.remote_attached() || super::background::background_session();
        if let Some(upsell) = fullscreen_upsell::opening(self) {
            self.raise_ask(Ask::FullscreenUpsell(upsell).request().under());
        }
        if let Some(nudge) = auto_default_nudge::opening(self) {
            self.asks.nudge = Some(nudge);
        }
        let upsell_open = self.asks.store.open.iter().any(|entry| matches!(entry.request.payload, Ask::FullscreenUpsell(_)));
        if self.asks.nudge.is_some() && crate::onboarding::onboarding_shown() {
            self.asks.nudge = None;
        }
        if self.asks.nudge.is_some() && !upsell_open && !self.streaming && self.agent.is_none() && self.initial_prompt.is_none() {
            if let Some(nudge) = self.asks.nudge.take() {
                self.raise_ask(Ask::AutoDefaultNudge(nudge).request().under());
            }
        }
        if let Some(ask) = self.asks.recommend.service(&self.rt, busy, now) {
            self.raise_ask(ask.request().under());
        }
        let notices = self.asks.recommend.reap_installs();
        for note in notices {
            self.notifications.add(note, now);
        }
        if let Some(onboarding) = self.asks.ide.service(busy) {
            self.raise_ask(Ask::IdeOnboarding(onboarding).request().under());
        }
        let turn = cost::Turn {
            remote: self.remote_attached(),
            loading: self.streaming,
            initial_pending: self.initial_prompt.is_some(),
            spent_usd: self.cost,
        };
        let open = self.asks.store.open.iter().any(|entry| matches!(entry.request.payload, Ask::CostThreshold));
        if self.asks.cost.due(&turn, cost::Account::current, open) {
            self.raise_ask(Ask::CostThreshold.request());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Payload for &'static str {
        fn kind(&self) -> &'static str {
            self
        }
    }

    fn plain(kind: &'static str) -> Request<&'static str> {
        Request::new(kind, HideWhile::PANEL)
    }

    #[test]
    fn non_blocking_requests_placed_under_queue_behind_what_is_open() {
        let mut store = Store::default();
        let now = Instant::now();
        store.open(plain("permission_bash"), now);
        store.open(plain("lsp_recommendation").under(), now);
        store.open(plain("plugin_hint").under(), now);
        assert_eq!(store.kinds(), ["plugin_hint", "lsp_recommendation", "permission_bash"]);
        assert_eq!(store.top().map(|entry| entry.request.payload), Some("permission_bash"));
        let top = store.top().unwrap().id;
        store.close(top, now);
        assert_eq!(store.top().map(|entry| entry.request.payload), Some("lsp_recommendation"));
    }

    #[test]
    fn a_plain_request_goes_on_top_and_an_empty_store_takes_under_requests_on_top() {
        let mut store = Store::default();
        let now = Instant::now();
        store.open(plain("ide_onboarding").under(), now);
        assert_eq!(store.kinds(), ["ide_onboarding"]);
        store.open(plain("left_arrow_confirm"), now);
        assert_eq!(store.top().map(|entry| entry.request.payload), Some("left_arrow_confirm"));
    }

    #[test]
    fn a_blocking_request_placed_under_still_slides_beneath_the_top() {
        let mut store = Store::default();
        let now = Instant::now();
        store.open(plain("permission_bash"), now);
        store.open(plain("permission_edit").under(), now);
        assert_eq!(store.kinds(), ["permission_edit", "permission_bash"]);
    }

    #[test]
    fn closing_the_top_reveals_the_one_under_it_again() {
        let mut store = Store::default();
        let now = Instant::now();
        let first = store.open(plain("permission_bash"), now);
        let second = store.open(plain("permission_edit"), now);
        store.close(second, now);
        let revealed = store.open.iter().find(|entry| entry.id == first).unwrap();
        assert_eq!(revealed.reveal_seq, 1);
        assert_eq!(revealed.shown_at, Some(now));
    }

    #[test]
    fn a_request_soon_after_a_bare_top_closed_counts_as_freshly_shown() {
        let mut store = Store::default();
        let now = Instant::now();
        let only = store.open(plain("permission_bash"), now);
        store.close(only, now);
        let next = store.open(plain("permission_edit"), now + Duration::from_millis(100));
        assert!(store.open.iter().find(|entry| entry.id == next).unwrap().shown_at.is_some());
        let mut later = Store::default();
        let only = later.open(plain("permission_bash"), now);
        later.close(only, now);
        let next = later.open(plain("permission_edit"), now + Duration::from_millis(200));
        assert!(later.open.iter().find(|entry| entry.id == next).unwrap().shown_at.is_none());
    }

    #[test]
    fn user_opened_dialogs_are_never_the_top() {
        let mut store = Store::default();
        let now = Instant::now();
        let mut panel = plain("panel");
        panel.user_invoked = true;
        store.open(panel, now);
        assert!(store.top().is_none());
        let id = store.open(plain("plugin_hint").under(), now);
        assert_eq!(store.top().map(|entry| entry.id), Some(id));
    }

    #[test]
    fn queued_asks_keep_their_order() {
        let mut store = Store::default();
        let now = Instant::now();
        let ask = |order: f64| {
            let mut request = plain("permission_bash");
            request.place = Some(Place::Queue);
            request.ask_order = Some(order);
            request
        };
        store.open(plain("permission_edit"), now);
        let first = store.open(ask(1.0), now);
        let second = store.open(ask(2.0), now);
        let ids: Vec<u64> = store.open.iter().map(|entry| entry.id).collect();
        let at = |id| ids.iter().position(|entry| *entry == id).unwrap();
        assert!(at(second) < at(first));
    }

    #[test]
    fn a_top_that_holds_keeps_a_later_ordered_request_beneath_it() {
        let mut store = Store::default();
        let now = Instant::now();
        let mut holder = plain("sandbox_network_access");
        holder.holds_top = true;
        store.open(holder, now);
        let mut later = plain("permission_bash");
        later.ask_order = Some(3.0);
        store.open(later, now);
        assert_eq!(store.kinds(), ["permission_bash", "sandbox_network_access"]);
    }

    #[test]
    fn the_kinds_hide_as_the_reference_declares() {
        assert_eq!(hidden(HideWhile::PANEL_AND_DRAFT, false, "draft"), Some(Hidden::Draft));
        assert_eq!(hidden(HideWhile::PANEL_AND_DRAFT, true, ""), Some(Hidden::Panel));
        assert_eq!(hidden(HideWhile::NONE, true, "draft"), None);
        assert_eq!(hidden(HideWhile::PANEL, false, "draft"), None);
        assert_eq!(hidden(HideWhile::PANEL_AND_DRAFT, false, "   "), None);
    }

    #[test]
    fn each_kind_declares_its_results_and_hiding() {
        let share = Ask::TranscriptShare(dialogs::TranscriptShare::default());
        assert_eq!(share.kind(), "transcript_share");
        assert_eq!(share.results(), ["yes", "no", "dont_ask_again", "dismissed", "keys_taken", "cancelled"]);
        assert_eq!(share.hide_while(), HideWhile::PANEL_AND_DRAFT);
        let confirm = Ask::LeftArrowConfirm(dialogs::LeftConfirm::for_test("", 0));
        assert_eq!(confirm.hide_while(), HideWhile::NONE);
        assert_eq!(confirm.results(), ["confirm", "stay", "cancelled"]);
        for kind in NON_BLOCKING {
            assert!(["lsp_recommendation", "plugin_hint", "left_arrow_confirm", "ide_onboarding", "transcript_share"].contains(&kind));
        }
    }
}
