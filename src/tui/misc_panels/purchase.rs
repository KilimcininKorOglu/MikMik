use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, TimeZone};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use reqwest::Method;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use bun_width::StringWidth;

use super::account::spinner_row;
use super::{head, wrap};
use crate::account_commands::{currency_prefix, money_as, MoneyStyle};
use crate::offer_store::one_line;
use crate::tui::markdown::{ansi_color, color, Theme};
use crate::usage_credits::{self, OrgError};

const SETTINGS_URL: &str = usage_credits::PERSONAL_URL;
const HELP_ARTICLE: &str = "https://support.claude.com/en/articles/12429409-extra-usage-for-paid-claude-plans";
const EXPIRY_ARTICLE: &str = "https://support.claude.com/en/articles/12429409";
const CONSUMER_TERMS: &str = "https://www.anthropic.com/legal/consumer-terms";
const POLL_EVERY: Duration = Duration::from_millis(2000);
const POLL_LIMIT: u32 = 30;
const CUSTOM_MINIMUM: i64 = 500;
const RELOAD_GAP: i64 = 1000;
const LIMIT_CONFIRM_ABOVE: i64 = 100_000;
const AMOUNT_CAP: i64 = 1_000_000;
const BUSY_GRACE: Duration = Duration::from_millis(150);
const FRAME: Duration = Duration::from_millis(60);
const PAY_NOTE: &str = "By confirming, you allow Anthropic to charge your card in the amount above.";
const LOADING: &str = "Loading usage credit status\u{2026}";

fn no_card() -> String {
    format!("No card on file \u{2014} add a payment method at {SETTINGS_URL}")
}

fn needs_verification() -> String {
    format!("Your card requires additional verification \u{2014} this purchase was not completed. Try again at {SETTINGS_URL}")
}

pub(super) fn enabled() -> bool {
    if crate::bg_rv::background_session() {
        return false;
    }
    let essential_only = crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
    flag("tengu_ember_latch")
        && usage_credits::enabled()
        && matches!(usage_credits::plan().as_deref(), Some("pro" | "max"))
        && !essential_only
}

fn flag(name: &str) -> bool {
    usage_credits::truthy(crate::config::growthbook_feature(name).as_ref())
}

#[derive(Clone)]
struct Bundle {
    id: String,
    credit: i64,
    price: i64,
    local_credit: i64,
    local_price: i64,
}

impl Bundle {
    fn parse(raw: &Value) -> Bundle {
        Bundle {
            id: raw.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
            credit: int(raw, "credit_minor_units"),
            price: int(raw, "price_minor_units"),
            local_credit: int(raw, "local_credit_minor_units"),
            local_price: int(raw, "local_price_minor_units"),
        }
    }
}

fn default_presets() -> Vec<Bundle> {
    [2500, 5000, 7500, 15000]
        .into_iter()
        .map(|cents| Bundle { id: String::new(), credit: cents, price: cents, local_credit: cents, local_price: cents })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OfferKind {
    PctOff,
    ExtraCredit,
}

#[derive(Clone)]
struct BonusTier {
    min_pay_usd: i64,
    max_pay_usd: Option<i64>,
    min_pay_local: Option<i64>,
    max_pay_local: Option<i64>,
    max_bonus_pay_local: Option<i64>,
    bonus_pct: i64,
}

#[derive(Clone)]
struct Offer {
    kind: OfferKind,
    headline_pct: i64,
    days_left: Option<i64>,
    default_bundle_id: Option<String>,
    bonus_tiers: Option<Vec<BonusTier>>,
}

#[derive(Clone)]
struct DiscountTier {
    min_credit_usd: i64,
    max_credit_usd: Option<i64>,
    pct: i64,
}

#[derive(Clone)]
struct Ctx {
    currency: String,
    presets: Vec<Bundle>,
    offer: Option<Offer>,
    cap_remaining: Option<i64>,
    discount_tiers: Vec<DiscountTier>,
    usd_rate: Option<f64>,
    stripe_product_id: Option<String>,
    expiry_months: Value,
}

impl Default for Ctx {
    fn default() -> Ctx {
        Ctx {
            currency: "USD".into(),
            presets: Vec::new(),
            offer: None,
            cap_remaining: None,
            discount_tiers: Vec::new(),
            usd_rate: None,
            stripe_product_id: None,
            expiry_months: Value::Null,
        }
    }
}

fn int(raw: &Value, key: &str) -> i64 {
    raw.get(key).and_then(Value::as_f64).map(|n| n as i64).unwrap_or(0)
}

fn whole(value: &Value, min: i64, max: i64) -> Option<i64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n >= min as f64 && n <= max as f64).then_some(n as i64)
}

fn optional_whole(raw: &Value, key: &str, min: i64) -> Result<Option<i64>, ()> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => whole(value, min, i64::MAX).map(Some).ok_or(()),
    }
}

fn bonus_tier(raw: &Value) -> Result<BonusTier, ()> {
    Ok(BonusTier {
        min_pay_usd: raw.get("min_pay_minor_units").and_then(|v| whole(v, 0, i64::MAX)).ok_or(())?,
        max_pay_usd: optional_whole(raw, "max_pay_minor_units", 1)?,
        min_pay_local: optional_whole(raw, "local_min_pay_minor_units", 0)?,
        max_pay_local: optional_whole(raw, "local_max_pay_minor_units", 1)?,
        max_bonus_pay_local: optional_whole(raw, "local_max_bonus_pay_minor_units", 0)?,
        bonus_pct: raw.get("bonus_pct").and_then(|v| whole(v, 1, 300)).ok_or(())?,
    })
}

fn parse_offer(raw: Option<&Value>) -> Option<Offer> {
    let raw = raw.filter(|raw| !raw.is_null())?;
    raw.as_object()?;
    let nullable_text = |key: &str| match raw.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    };
    nullable_text("arm_id").ok()?;
    let default_bundle_id = nullable_text("default_bundle_id").ok()?;
    let kind = raw.get("kind")?.as_str()?;
    let headline_pct = whole(raw.get("headline_pct")?, 1, 300)?;
    let days_left = optional_whole(raw, "days_left", 0).unwrap_or(None);
    let tiers: Option<Vec<BonusTier>> = raw
        .get("custom_bonus_tiers")
        .and_then(Value::as_array)
        .and_then(|tiers| tiers.iter().map(bonus_tier).collect::<Result<Vec<_>, ()>>().ok());
    let kind = match kind {
        "pct_off" => OfferKind::PctOff,
        "extra_credit" => OfferKind::ExtraCredit,
        _ => return None,
    };
    let bonus_tiers = match (kind, tiers) {
        (OfferKind::ExtraCredit, Some(tiers)) => {
            let kept: Vec<BonusTier> = tiers
                .into_iter()
                .filter(|tier| tier.max_pay_usd.is_none_or(|max| max > tier.min_pay_usd))
                .map(|tier| {
                    let local = tier.min_pay_local.is_some_and(|min| {
                        tier.max_pay_local.is_none() == tier.max_pay_usd.is_none() && tier.max_pay_local.is_none_or(|max| max > min)
                    });
                    BonusTier {
                        min_pay_local: if local { tier.min_pay_local } else { None },
                        max_pay_local: if local { tier.max_pay_local } else { None },
                        ..tier
                    }
                })
                .collect();
            (!kept.is_empty()).then_some(kept)
        }
        _ => None,
    };
    Some(Offer { kind, headline_pct, days_left, default_bundle_id, bonus_tiers })
}

fn parse_discount_tiers(raw: Option<&Value>) -> Vec<DiscountTier> {
    let Some(tiers) = raw.and_then(Value::as_array) else { return Vec::new() };
    tiers
        .iter()
        .filter_map(|tier| {
            let min = tier.get("min_credit_minor_units").and_then(|v| whole(v, 0, i64::MAX))?;
            let max = optional_whole(tier, "max_credit_minor_units", 1).ok()?;
            let pct = tier.get("discount_pct").and_then(|v| whole(v, 1, 100))?;
            max.is_none_or(|max| max > min).then_some(DiscountTier { min_credit_usd: min, max_credit_usd: max, pct })
        })
        .collect()
}

fn usd_rate(bundles: &[Bundle], currency: &str) -> Option<f64> {
    if currency.eq_ignore_ascii_case("USD") {
        return Some(1.0);
    }
    bundles
        .iter()
        .find(|bundle| bundle.credit > 0 && bundle.local_credit > 0)
        .map(|bundle| bundle.credit as f64 / bundle.local_credit as f64)
}

fn saving_pct(credit: i64, price: i64) -> i64 {
    if credit <= 0 || price >= credit {
        return 0;
    }
    (credit - price) * 100 / credit
}

fn bonus_pct(credit: i64, price: i64) -> i64 {
    if price <= 0 || credit <= price {
        return 0;
    }
    (credit - price) * 100 / price
}

fn pct_of(amount: i64, pct: i64) -> i64 {
    (amount * pct + 50).div_euclid(100)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewKind {
    Plain,
    ExtraCredit,
    Discount,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Withheld {
    Bonus,
    Discount,
}

#[derive(Clone)]
struct Custom {
    kind: PreviewKind,
    pay: i64,
    credit: i64,
    amount: i64,
    pct: i64,
    withheld: Option<Withheld>,
    max_with_bonus: Option<i64>,
    expected_credit: Option<i64>,
    expected_price: Option<i64>,
}

fn preview(typed: i64, ctx: &Ctx) -> Custom {
    let plain = |withheld: Option<Withheld>| Custom {
        kind: PreviewKind::Plain,
        pay: typed,
        credit: typed,
        amount: typed,
        pct: 0,
        withheld,
        max_with_bonus: None,
        expected_credit: None,
        expected_price: None,
    };
    let Some(rate) = ctx.usd_rate.filter(|_| typed > 0) else { return plain(None) };
    let over_cap = |credit: i64| ctx.cap_remaining.is_some_and(|cap| cap <= 0 || (credit as f64 * rate).round() as i64 > cap);
    if let Some(offer) = ctx.offer.as_ref().filter(|offer| offer.kind == OfferKind::ExtraCredit) {
        let Some(tiers) = &offer.bonus_tiers else { return plain(None) };
        let usd = (typed as f64 * rate).round() as i64;
        let all_local = !tiers.is_empty() && tiers.iter().all(|tier| tier.min_pay_local.is_some());
        let tier = tiers.iter().find(|tier| {
            let (amount, min, max) = if all_local {
                (typed, tier.min_pay_local.unwrap_or(0), tier.max_pay_local)
            } else {
                (usd, tier.min_pay_usd, tier.max_pay_usd)
            };
            amount >= min && max.is_none_or(|max| amount < max)
        });
        let Some(tier) = tier else { return plain(None) };
        let credit = typed + pct_of(typed, tier.bonus_pct);
        if let Some(max_bonus) = tier.max_bonus_pay_local {
            if typed > max_bonus {
                let least = tier.min_pay_local.unwrap_or_else(|| (tier.min_pay_usd as f64 / rate).ceil() as i64);
                return Custom { max_with_bonus: Some(if max_bonus >= least { max_bonus } else { 0 }), ..plain(Some(Withheld::Bonus)) };
            }
        } else if over_cap(credit) {
            return plain(Some(Withheld::Bonus));
        }
        return Custom {
            kind: PreviewKind::ExtraCredit,
            pay: typed,
            credit,
            amount: typed,
            pct: tier.bonus_pct,
            withheld: None,
            max_with_bonus: None,
            expected_credit: Some(credit),
            expected_price: None,
        };
    }
    if ctx.discount_tiers.is_empty() {
        return plain(None);
    }
    let usd = (typed as f64 * rate).round() as i64;
    let mut pct = 0;
    let mut floor = -1;
    for tier in &ctx.discount_tiers {
        if usd >= tier.min_credit_usd && tier.max_credit_usd.is_none_or(|max| usd < max) && tier.min_credit_usd > floor {
            pct = tier.pct;
            floor = tier.min_credit_usd;
        }
    }
    if pct == 0 {
        return plain(None);
    }
    if over_cap(typed) {
        return plain(Some(Withheld::Discount));
    }
    let off = pct_of(typed, pct);
    Custom {
        kind: PreviewKind::Discount,
        pay: typed - off,
        credit: typed,
        amount: typed,
        pct,
        withheld: None,
        max_with_bonus: None,
        expected_credit: None,
        expected_price: Some(typed - off),
    }
}

fn withheld_note(custom: &Custom, cap: Option<i64>, currency: &str) -> String {
    let what = if custom.withheld == Some(Withheld::Bonus) { "extra credit" } else { "discount" };
    if let Some(most) = custom.max_with_bonus {
        return if most > 0 {
            format!("No {what} on an amount this large: up to {} still gets it.", money(most, currency))
        } else {
            format!("No {what}: this month's discount limit is used up.")
        };
    }
    if cap.is_some_and(|cap| cap <= 0) {
        format!("No {what}: this month's discount limit is used up.")
    } else {
        format!("No {what} on this amount: it would go over what's left of this month's discount limit.")
    }
}

fn money(minor: i64, currency: &str) -> String {
    money_as(minor as f64, currency, MoneyStyle::Precise)
}

fn money_fit(minor: i64, currency: &str) -> String {
    money_as(minor as f64, currency, MoneyStyle::Fit)
}

fn parse_amount(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Enter an amount".into());
    }
    let (whole_part, fraction) = match text.split_once('.') {
        Some((whole_part, fraction)) => (whole_part, Some(fraction)),
        None => (text, None),
    };
    let digits = |part: &str| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit());
    if !digits(whole_part) || fraction.is_some_and(|fraction| !digits(fraction) || fraction.len() > 2) {
        return Err("Enter an amount like 20 or 20.50".into());
    }
    let units: f64 = whole_part.parse().unwrap_or(f64::INFINITY);
    let cents: f64 = format!("{:0<2}", fraction.unwrap_or("")).parse().unwrap_or(0.0);
    let total = units * 100.0 + cents;
    if total <= 0.0 {
        return Err("Enter an amount".into());
    }
    if total > AMOUNT_CAP as f64 {
        return Err(format!("Enter an amount of {} or less", AMOUNT_CAP / 100));
    }
    Ok(total as i64)
}

fn amount_text(minor: i64) -> String {
    if minor % 100 == 0 {
        (minor / 100).to_string()
    } else {
        format!("{:.2}", minor as f64 / 100.0)
    }
}

fn card(pm: &Value) -> String {
    let brand = pm.get("brand").filter(|v| !v.is_null()).or_else(|| pm.get("type")).map(value_text).unwrap_or_default();
    let last4 = pm.get("last4").filter(|v| !v.is_null()).map(value_text).unwrap_or_default();
    format!("{brand} \u{b7}\u{b7}\u{b7}\u{b7}{last4}")
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn credits_apply(extra: &Value) -> bool {
    extra.get("is_enabled") == Some(&Value::Bool(true))
        || matches!(
            extra.get("disabled_reason").and_then(Value::as_str),
            Some("org_level_disabled_until" | "org_spend_cap_reached" | "out_of_credits")
        )
}

fn user_facing(error: &OrgError) -> Option<String> {
    let error = error.body.as_ref()?.get("error")?;
    let details = error.get("details")?;
    if details.get("error_visibility").and_then(Value::as_str) != Some("user_facing") {
        return None;
    }
    error.get("message").and_then(Value::as_str).map(str::to_string)
}

fn price_drift(error: &OrgError) -> bool {
    let code = error.body.as_ref().and_then(|body| body.pointer("/error/details/error_code")).and_then(Value::as_str);
    matches!(code, Some("discount_price_drift" | "bundle_offer_drift"))
}

async fn balance() -> Option<Value> {
    let data = usage_credits::org_call(Method::GET, "prepaid/credits", None, Some(Duration::from_secs(5))).await.ok()?;
    data.get("amount").is_some_and(Value::is_number).then_some(data)
}

pub(in crate::tui) async fn prepaid_balance() -> Option<Value> {
    balance().await
}

async fn payment_method() -> Result<Option<Value>, ()> {
    let data = match usage_credits::org_call(Method::GET, "payment_method", None, Some(Duration::from_secs(5))).await {
        Ok(data) => data,
        Err(OrgError { body: Some(body) }) => body,
        Err(OrgError { body: None }) => return Err(()),
    };
    Ok((!data.is_null()).then_some(data))
}

async fn bundles() -> Option<Value> {
    usage_credits::org_call(Method::GET, "prepaid/bundles", None, Some(Duration::from_secs(5))).await.ok()
}

fn remember_enabled() {
    let _ = crate::config::transact_global(|root| {
        if let Some(account) = root.get_mut("oauthAccount").and_then(Value::as_object_mut) {
            if account.get("hasExtraUsageEnabled") != Some(&Value::Bool(true)) {
                account.insert("hasExtraUsageEnabled".into(), Value::Bool(true));
            }
        }
        Ok(())
    });
}

type Saved = Result<(), Option<String>>;

fn saved(answer: Result<Value, OrgError>) -> Saved {
    answer.map(drop).map_err(|error| user_facing(&error))
}

async fn put_spend_limit(cents: Option<i64>, currency: String) -> Saved {
    let body = json!({ "is_enabled": true, "monthly_credit_limit": cents, "currency": currency });
    saved(usage_credits::org_call(Method::PUT, "overage_spend_limit", Some(&body), None).await)
}

async fn put_auto_reload(enabled: bool, threshold: Option<i64>, reload_to: Option<i64>, currency: String) -> Saved {
    let mut body = json!({ "enabled": enabled, "currency": currency });
    if let Some(threshold) = threshold {
        body["threshold_in_minor_units"] = json!(threshold);
    }
    if let Some(reload_to) = reload_to {
        body["reload_to_in_minor_units"] = json!(reload_to);
    }
    saved(usage_credits::org_call(Method::PUT, "contracts/auto_reload_settings", Some(&body), Some(Duration::from_secs(30))).await)
}

#[derive(Clone)]
enum Tax {
    Loading,
    Missing,
    Known { minor: i64, rate: f64, label: Option<String> },
}

async fn tax_preview(price: i64, currency: String, product: Option<String>) -> Tax {
    let Some(product) = product.filter(|product| !product.is_empty()) else { return Tax::Missing };
    let body = json!({ "product_id": product, "price": price, "currency": currency });
    let Ok(data) = usage_credits::org_call(Method::POST, "billing/tax_rate", Some(&body), Some(Duration::from_secs(5))).await else {
        return Tax::Missing;
    };
    let Some(rate) = data.get("tax_rate").and_then(Value::as_f64) else { return Tax::Missing };
    Tax::Known {
        minor: (price as f64 * rate / 100.0).round() as i64,
        rate,
        label: data.get("tax_label").and_then(Value::as_str).map(str::to_string),
    }
}

struct Field {
    value: String,
    cursor: usize,
    prefill: String,
    first_edit: bool,
    moved: bool,
    replacing: bool,
    pending_cursor: Option<usize>,
}

impl Field {
    fn new(prefill: &str) -> Field {
        Field {
            value: prefill.to_string(),
            cursor: prefill.chars().count(),
            prefill: prefill.to_string(),
            first_edit: true,
            moved: false,
            replacing: false,
            pending_cursor: None,
        }
    }

    fn set_value(&mut self, next: String) {
        let prefill_len = self.prefill.chars().count();
        if self.first_edit {
            self.first_edit = false;
            if prefill_len > 0
                && !self.moved
                && self.cursor == prefill_len
                && next.chars().count() > prefill_len
                && next.starts_with(&self.prefill)
            {
                self.replacing = true;
                self.strip_prefill(&next);
                return;
            }
        } else if self.replacing && next.starts_with(&self.prefill) {
            self.strip_prefill(&next);
            return;
        }
        self.value = next;
    }

    fn strip_prefill(&mut self, next: &str) {
        let rest: String = next.chars().skip(self.prefill.chars().count()).collect();
        let len = rest.chars().count();
        self.value = rest;
        self.pending_cursor = Some(len);
        self.cursor = len;
    }

    fn replace(&mut self, next: Vec<char>, cursor: usize) {
        self.set_value(next.into_iter().collect());
        self.set_cursor(cursor);
    }

    fn set_cursor(&mut self, cursor: usize) {
        if let Some(pending) = self.pending_cursor.take() {
            self.cursor = pending;
            return;
        }
        if cursor != self.prefill.chars().count() {
            self.moved = true;
        }
        self.cursor = cursor;
    }

    fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn key(&mut self, key: &KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SUPER);
        let chars: Vec<char> = self.value.chars().collect();
        let at = self.cursor.min(chars.len());
        match key.code {
            KeyCode::Char('a') if ctrl => self.set_cursor(0),
            KeyCode::Char('e') if ctrl => self.set_cursor(chars.len()),
            KeyCode::Char('u') if ctrl => self.replace(chars[at..].to_vec(), 0),
            KeyCode::Char('k') if ctrl => self.replace(chars[..at].to_vec(), at),
            KeyCode::Char(ch) if !ctrl && !alt => {
                let mut next = chars;
                next.insert(at, ch);
                self.replace(next, at + 1);
            }
            KeyCode::Backspace if at > 0 => {
                let mut next = chars;
                next.remove(at - 1);
                self.replace(next, at - 1);
            }
            KeyCode::Delete if at < chars.len() => {
                let mut next = chars;
                next.remove(at);
                self.replace(next, at);
            }
            KeyCode::Left if at > 0 => self.set_cursor(at - 1),
            KeyCode::Right if at < chars.len() => self.set_cursor(at + 1),
            KeyCode::Home => self.set_cursor(0),
            KeyCode::End => self.set_cursor(chars.len()),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right => {}
            _ => return false,
        }
        true
    }

    fn spans(&self, cursor: bool) -> Vec<Span<'static>> {
        if !cursor {
            return vec![Span::raw(self.value.clone())];
        }
        let chars: Vec<char> = self.value.chars().collect();
        let at = self.cursor.min(chars.len());
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let mut spans = vec![Span::raw(chars[..at].iter().collect::<String>())];
        match chars.get(at) {
            Some(ch) => {
                spans.push(Span::styled(ch.to_string(), reversed));
                spans.push(Span::raw(chars[at + 1..].iter().collect::<String>()));
            }
            None => spans.push(Span::styled(" ", reversed)),
        }
        spans
    }
}

struct TypeYes {
    question: &'static str,
    amount: i64,
    field: Field,
    wrong: bool,
    fired: bool,
}

impl TypeYes {
    fn new(question: &'static str, amount: i64) -> TypeYes {
        TypeYes { question, amount, field: Field::new(""), wrong: false, fired: false }
    }

    fn typed_yes(&self) -> bool {
        self.field.value.trim().eq_ignore_ascii_case("yes")
    }
}

enum Typed {
    Stay,
    Back,
    Confirm,
}

impl TypeYes {
    fn key(&mut self, key: &KeyEvent) -> Typed {
        match key.code {
            KeyCode::Esc => Typed::Back,
            KeyCode::Enter => {
                if self.typed_yes() {
                    if self.fired {
                        return Typed::Stay;
                    }
                    self.fired = true;
                    return Typed::Confirm;
                }
                self.field.clear();
                self.wrong = true;
                Typed::Stay
            }
            _ => {
                self.field.key(key);
                Typed::Stay
            }
        }
    }
}

const LIMIT_BUTTONS: [(&str, &str); 3] = [("set", "Set limit"), ("unlimited", "Set to unlimited"), ("cancel", "Cancel")];

struct LimitForm {
    field: Field,
    focus: usize,
    button: usize,
    confirm: Option<TypeYes>,
}

struct ReloadForm {
    on: bool,
    pm: Value,
    threshold: Field,
    reload_to: Field,
    focus: usize,
    button: usize,
    confirm: Option<TypeYes>,
}

impl ReloadForm {
    fn buttons(&self) -> &'static [(&'static str, &'static str)] {
        if self.on {
            &[("save", "Agree and save"), ("off", "Turn off"), ("cancel", "Cancel")]
        } else {
            &[("save", "Agree and turn on"), ("cancel", "Cancel")]
        }
    }

    fn problem(&self, currency: &str) -> String {
        match (parse_amount(&self.threshold.value), parse_amount(&self.reload_to.value)) {
            (Err(error), _) | (_, Err(error)) => error,
            (Ok(threshold), Ok(reload_to)) if reload_to <= threshold => "Reload-to must be above threshold".into(),
            (Ok(threshold), Ok(reload_to)) if currency == "USD" && reload_to - threshold < RELOAD_GAP => {
                format!("Reload must be at least {} above threshold", money_as(RELOAD_GAP as f64, currency, MoneyStyle::Whole))
            }
            _ => String::new(),
        }
    }
}

struct CustomForm {
    field: Field,
    attempted: bool,
}

struct Confirm {
    pm: Value,
    cents: i64,
    bundle: Option<Bundle>,
    custom: Option<Custom>,
    tax: Tax,
    focus: usize,
    typing: Option<TypeYes>,
}

impl Confirm {
    fn pay(&self) -> i64 {
        match (&self.bundle, &self.custom) {
            (Some(bundle), _) => bundle.local_price,
            (None, Some(custom)) => custom.pay,
            (None, None) => self.cents,
        }
    }

    fn credit(&self) -> i64 {
        match (&self.bundle, &self.custom) {
            (Some(bundle), _) => bundle.local_credit,
            (None, Some(custom)) => custom.credit,
            (None, None) => self.cents,
        }
    }

    fn total(&self) -> i64 {
        self.pay() + if let Tax::Known { minor, .. } = self.tax { minor } else { 0 }
    }

    fn options(&self, currency: &str) -> Vec<Choice> {
        match self.tax {
            Tax::Missing => vec![Choice::new("Go back")],
            Tax::Loading => vec![Choice { disabled: true, ..Choice::new("Pay (calculating\u{2026})") }, Choice::new("Go back")],
            Tax::Known { .. } => vec![Choice::new(&format!("Pay {} now", money(self.total(), currency))), Choice::new("Go back")],
        }
    }
}

struct Clawd {
    celebrate: bool,
    start: Instant,
    still: bool,
}

#[derive(Clone, Copy)]
enum Pose {
    Default,
    ArmsUp,
    LookLeft,
    LookRight,
}

#[derive(Clone, Copy)]
struct Frame {
    pose: Pose,
    offset: usize,
    poof: Option<&'static str>,
}

const fn frame(pose: Pose, offset: usize, poof: Option<&'static str>) -> Frame {
    Frame { pose, offset, poof }
}

const STAND: Frame = frame(Pose::Default, 0, None);
const UP: Frame = frame(Pose::ArmsUp, 0, None);
const DOT: Frame = frame(Pose::Default, 1, Some("\u{b7}"));
const WAVE: Frame = frame(Pose::Default, 1, Some("~"));
const HOP: Frame = frame(Pose::Default, 1, None);
const LEFT: Frame = frame(Pose::LookLeft, 0, None);
const RIGHT: Frame = frame(Pose::LookRight, 0, None);

const CELEBRATE: [Frame; 15] = [DOT, WAVE, UP, UP, UP, STAND, DOT, WAVE, UP, UP, UP, STAND, HOP, HOP, HOP];
const IDLE: [Frame; 22] = [
    STAND, STAND, STAND, STAND, STAND, STAND, STAND, STAND, STAND, STAND, STAND, STAND, RIGHT, RIGHT, RIGHT, RIGHT, RIGHT, LEFT, LEFT,
    LEFT, LEFT, LEFT,
];

impl Clawd {
    fn celebrate(still: bool) -> Clawd {
        Clawd { celebrate: true, start: Instant::now(), still }
    }

    fn idle(still: bool) -> Clawd {
        Clawd { celebrate: false, start: Instant::now(), still }
    }

    fn ticks(&self) -> usize {
        (self.start.elapsed().as_millis() / FRAME.as_millis()) as usize
    }

    fn done(&self) -> bool {
        self.still || self.ticks() >= CELEBRATE.len()
    }

    fn frame(&self) -> Frame {
        match (self.celebrate, self.still) {
            (true, _) if self.done() => CELEBRATE[CELEBRATE.len() - 1],
            (true, _) => CELEBRATE.get(self.ticks()).copied().unwrap_or(CELEBRATE[CELEBRATE.len() - 1]),
            (false, true) => STAND,
            (false, false) => IDLE[self.ticks() % IDLE.len()],
        }
    }

    fn height(&self) -> usize {
        if self.celebrate { 4 } else { 3 }
    }

    fn rows(&self, theme: &Theme) -> Vec<Vec<Span<'static>>> {
        let frame = self.frame();
        let body = clawd_body(frame.pose, theme);
        let blank = || vec![(' ', Style::default()); 9];
        let mut grid: Vec<Vec<(char, Style)>> = (0..self.height()).map(|_| blank()).collect();
        for (index, row) in body.into_iter().enumerate() {
            if let Some(slot) = grid.get_mut(frame.offset + index) {
                *slot = row;
            }
        }
        if let (Some(poof), true) = (frame.poof, frame.offset > 0) {
            let glyph = poof.chars().next().unwrap_or(' ');
            let dim = Style::default().fg(theme.dim);
            grid[2][0] = (glyph, dim);
            grid[2][8] = (glyph, dim);
        }
        grid.into_iter().map(cells_to_spans).collect()
    }
}

fn cells_to_spans(cells: Vec<(char, Style)>) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut style = Style::default();
    for (ch, cell) in cells {
        if cell != style && !run.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        style = cell;
        run.push(ch);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, style));
    }
    spans
}

fn clawd_body(pose: Pose, theme: &Theme) -> Vec<Vec<(char, Style)>> {
    let hair = Style::default().fg(theme.tokens.rgb((110, 74, 54)));
    let face_c = theme.tokens.rgb((230, 168, 133));
    let eye_c = theme.tokens.rgb((20, 19, 18));
    let sweater_c = theme.tokens.rgb((91, 97, 110));
    let face = Style::default().fg(face_c);
    let sweater = Style::default().fg(sweater_c);
    let chin_sweater = Style::default().fg(face_c).bg(sweater_c);
    let put = |row: &mut Vec<(char, Style)>, column: usize, glyphs: &str, style: Style| {
        for (offset, ch) in glyphs.chars().enumerate() {
            if let Some(cell) = row.get_mut(column + offset) {
                *cell = (ch, style);
            }
        }
    };
    let blank = || vec![(' ', Style::default()); 9];
    let (mut top, mut middle, mut feet) = (blank(), blank(), blank());
    put(&mut top, 0, "\u{2597}\u{2588}\u{2588}\u{259f}\u{2588}\u{2599}\u{2588}\u{2588}\u{2596}", hair);
    put(&mut middle, 0, "\u{259d}\u{2588}", hair);
    match pose {
        Pose::LookLeft => {
            put(&mut middle, 2, "\u{2598}", Style::default().fg(eye_c).bg(face_c));
            put(&mut middle, 3, "\u{2588}\u{2588}", face);
            put(&mut middle, 5, "\u{2599}", Style::default().fg(face_c).bg(eye_c));
            put(&mut middle, 6, "\u{2588}", face);
        }
        Pose::LookRight => {
            put(&mut middle, 2, "\u{2588}", face);
            put(&mut middle, 3, "\u{2598}", Style::default().fg(eye_c).bg(face_c));
            put(&mut middle, 4, "\u{2588}\u{2588}", face);
            put(&mut middle, 6, "\u{2599}", Style::default().fg(face_c).bg(eye_c));
        }
        Pose::Default | Pose::ArmsUp => {
            put(&mut middle, 2, "\u{2599}", Style::default().fg(face_c).bg(eye_c));
            put(&mut middle, 3, "\u{2588}\u{2588}\u{2588}", face);
            put(&mut middle, 6, "\u{2598}", Style::default().fg(eye_c).bg(face_c));
        }
    }
    put(&mut middle, 7, "\u{2588}\u{2598}", hair);
    put(&mut feet, 1, "\u{2584}", sweater);
    put(&mut feet, 2, "\u{2580}\u{2580}\u{2580}\u{2580}\u{2580}", chin_sweater);
    put(&mut feet, 7, "\u{2584}", sweater);
    vec![top, middle, feet]
}

enum Step {
    Loading,
    NotEnabled { pm: Option<Value>, focus: usize },
    Enabling { anim: Clawd, ok: Option<bool> },
    Enabled { usage: Value, balance: Option<Value>, pm: Option<Value>, focus: usize },
    AdjustLimit(LimitForm),
    Adjusting,
    AutoReloadConfig(Box<ReloadForm>),
    AutoReloadSaving { enabled: bool, anim: Option<Clawd>, saved: Option<Saved> },
    BuySelect { pm: Value, focus: usize },
    BuyCustom { pm: Value, form: CustomForm },
    BuyConfirm(Box<Confirm>),
    BuyPurchasing { anim: Clawd },
    BuyPolling { anim: Clawd, credit: i64, used_offer: bool, _alive: Arc<()> },
    BuySuccess { credit: i64, anim: Clawd },
    Error { msg: String },
}

impl Step {
    fn kind(&self) -> &'static str {
        match self {
            Step::Loading => "loading",
            Step::NotEnabled { .. } => "not_enabled",
            Step::Enabling { .. } => "enabling",
            Step::Enabled { .. } => "enabled",
            Step::AdjustLimit(_) => "adjust_limit",
            Step::Adjusting => "adjusting",
            Step::AutoReloadConfig(_) => "auto_reload_config",
            Step::AutoReloadSaving { .. } => "auto_reload_saving",
            Step::BuySelect { .. } => "buy_select",
            Step::BuyCustom { .. } => "buy_custom",
            Step::BuyConfirm(_) => "buy_confirm",
            Step::BuyPurchasing { .. } => "buy_purchasing",
            Step::BuyPolling { .. } => "buy_polling",
            Step::BuySuccess { .. } => "buy_success",
            Step::Error { .. } => "error",
        }
    }

    fn busy(&self) -> bool {
        matches!(
            self,
            Step::Loading
                | Step::Enabling { .. }
                | Step::Adjusting
                | Step::AutoReloadSaving { .. }
                | Step::BuyPurchasing { .. }
                | Step::BuyPolling { .. }
        )
    }
}

enum Loaded {
    Failed,
    Fetched { ctx: Ctx, usage: Option<Value>, balance: Option<Value>, pm: Option<Value> },
}

enum PurchaseEnd {
    Success { credit: i64, used_offer: bool },
    Polling { id: String, credit: i64, used_offer: bool },
    Error(String),
}

enum Event {
    Loaded(Box<Loaded>),
    Enabled { generation: u64, ok: bool },
    ReloadSaved { generation: u64, saved: Saved },
    Limit { saved: Saved, cents: Option<i64> },
    Purchased(PurchaseEnd),
    Tax { generation: u64, tax: Tax },
    Polled { generation: u64, outcome: Result<(), String> },
}

async fn load(skip_usage: bool) -> Loaded {
    let token = crate::cloud::claude_ai_token().filter(|_| !skip_usage);
    let usage = async {
        match &token {
            Some(token) => usage_credits::usage(token, false).await,
            None => None,
        }
    };
    let (usage, balance, pm, offered) = tokio::join!(usage, balance(), payment_method(), bundles());
    let Ok(pm) = pm else { return Loaded::Failed };
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let currency = text(offered.as_ref().and_then(|b| b.get("currency")))
        .or_else(|| text(balance.as_ref().and_then(|b| b.get("currency"))))
        .unwrap_or_else(|| "USD".into())
        .to_uppercase();
    let listed: Vec<Bundle> = offered
        .as_ref()
        .and_then(|b| b.get("bundles"))
        .and_then(Value::as_array)
        .map(|list| list.iter().map(Bundle::parse).collect())
        .unwrap_or_default();
    let has_bundles = !listed.is_empty();
    let cap_remaining = offered.as_ref().and_then(|b| {
        let cap = b.get("bundle_monthly_cap_minor_units").filter(|v| !v.is_null())?.as_f64()?;
        let paid = b.get("bundle_paid_this_month_minor_units").and_then(Value::as_f64).unwrap_or(f64::NAN);
        Some((cap - paid).max(0.0) as i64)
    });
    let expiry_months = offered
        .as_ref()
        .and_then(|b| b.get("expiry_policy_months"))
        .filter(|v| !v.is_null())
        .or_else(|| balance.as_ref().and_then(|b| b.get("expiry_policy_months")).filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or(Value::Null);
    let ctx = Ctx {
        usd_rate: usd_rate(&listed, &currency),
        presets: if has_bundles {
            listed.clone()
        } else if currency == "USD" {
            default_presets()
        } else {
            Vec::new()
        },
        offer: if has_bundles { parse_offer(offered.as_ref().and_then(|b| b.get("offer"))) } else { None },
        cap_remaining,
        discount_tiers: if has_bundles {
            parse_discount_tiers(offered.as_ref().and_then(|b| b.get("custom_discount_tiers")))
        } else {
            Vec::new()
        },
        stripe_product_id: text(offered.as_ref().and_then(|b| b.get("stripe_product_id"))),
        expiry_months,
        currency,
    };
    Loaded::Fetched { ctx, usage, balance, pm }
}

pub(in crate::tui) enum Outcome {
    Stay,
    Moved,
    Done(Option<String>),
    Purchased(String),
}

struct BuyEntry {
    set_up: Option<bool>,
}

pub(in crate::tui) struct Flow {
    step: Step,
    entered: Instant,
    after_busy: bool,
    generation: u64,
    ctx: Ctx,
    still: bool,
    buying: Option<BuyEntry>,
    refused: Option<Instant>,
    sender: mpsc::UnboundedSender<Event>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Flow {
    pub(in crate::tui) fn start(reduced_motion: bool) -> Flow {
        Flow::open(reduced_motion, None)
    }

    pub(in crate::tui) fn start_buying(reduced_motion: bool, set_up: Option<bool>) -> Flow {
        Flow::open(reduced_motion, Some(BuyEntry { set_up }))
    }

    fn open(reduced_motion: bool, buying: Option<BuyEntry>) -> Flow {
        let (sender, events) = mpsc::unbounded_channel();
        let mut flow = Flow {
            step: Step::Loading,
            entered: Instant::now(),
            after_busy: false,
            generation: 0,
            ctx: Ctx::default(),
            still: reduced_motion,
            buying,
            refused: None,
            sender,
            events,
        };
        flow.reload(false);
        flow
    }

    fn set_step(&mut self, step: Step) {
        if step.kind() != self.step.kind() {
            self.after_busy = self.step.busy();
            self.entered = Instant::now();
        }
        self.step = step;
        self.generation += 1;
    }

    fn bridging(&self) -> bool {
        self.after_busy && !self.step.busy() && self.entered.elapsed() < BUSY_GRACE
    }

    fn reload(&mut self, show_loading: bool) {
        if show_loading {
            self.set_step(Step::Loading);
        }
        let (sender, skip_usage) = (self.sender.clone(), self.buying.is_some());
        tokio::spawn(async move {
            let _ = sender.send(Event::Loaded(Box::new(load(skip_usage).await)));
        });
    }

    fn loaded(&mut self, loaded: Loaded) -> Option<Outcome> {
        let Loaded::Fetched { ctx, usage, balance, pm } = loaded else {
            self.set_step(Step::Error { msg: "Couldn't load usage credit status".into() });
            return None;
        };
        self.ctx = ctx;
        if self.buying.is_some() {
            match pm {
                None => return Some(Outcome::Done(Some(no_card()))),
                Some(pm) => self.set_step(Step::BuySelect { pm, focus: 0 }),
            }
            return None;
        }
        let Some(usage) = usage else {
            self.set_step(Step::Error { msg: "Couldn't load usage credit status \u{2014} try /login if your session expired.".into() });
            return None;
        };
        let extra = usage
            .get("extra_usage")
            .filter(|extra| !extra.is_null())
            .cloned()
            .unwrap_or_else(|| json!({ "is_enabled": false, "monthly_limit": null, "used_credits": null, "utilization": null }));
        if !credits_apply(&extra) {
            self.set_step(Step::NotEnabled { pm, focus: 1 });
        } else {
            self.set_step(Step::Enabled { usage: extra, balance, pm, focus: 0 });
        }
        None
    }

    fn turn_on(&mut self) {
        self.set_step(Step::Enabling { anim: Clawd::celebrate(self.still), ok: None });
        let (sender, generation) = (self.sender.clone(), self.generation);
        tokio::spawn(async move {
            let ok = usage_credits::setup_overage_billing().await;
            if ok {
                remember_enabled();
                let _ = sender.send(Event::Loaded(Box::new(load(false).await)));
            }
            let _ = sender.send(Event::Enabled { generation, ok });
        });
    }

    fn set_limit(&mut self, cents: Option<i64>) {
        self.set_step(Step::Adjusting);
        let (sender, currency) = (self.sender.clone(), self.ctx.currency.clone());
        tokio::spawn(async move {
            let saved = put_spend_limit(cents, currency).await;
            let _ = sender.send(Event::Limit { saved, cents });
        });
    }

    fn save_reload(&mut self, enabled: bool, threshold: Option<i64>, reload_to: Option<i64>) {
        let anim = enabled.then(|| Clawd::celebrate(self.still));
        self.set_step(Step::AutoReloadSaving { enabled, anim, saved: None });
        let (sender, generation, currency) = (self.sender.clone(), self.generation, self.ctx.currency.clone());
        tokio::spawn(async move {
            let saved = put_auto_reload(enabled, threshold, reload_to, currency).await;
            if enabled && saved.is_ok() {
                let _ = sender.send(Event::Loaded(Box::new(load(false).await)));
            }
            let _ = sender.send(Event::ReloadSaved { generation, saved });
        });
    }

    fn open_confirm(&mut self, pm: Value, cents: i64, bundle: Option<Bundle>, custom: Option<Custom>) {
        let confirm = Confirm { pm, cents, bundle, custom, tax: Tax::Loading, focus: 0, typing: None };
        let price = confirm.pay();
        self.set_step(Step::BuyConfirm(Box::new(confirm)));
        let (sender, generation) = (self.sender.clone(), self.generation);
        let (currency, product) = (self.ctx.currency.clone(), self.ctx.stripe_product_id.clone());
        tokio::spawn(async move {
            let tax = tax_preview(price, currency, product).await;
            let _ = sender.send(Event::Tax { generation, tax });
        });
    }

    fn back_from_confirm(&mut self) {
        let Step::BuyConfirm(confirm) = &self.step else { return };
        let pm = confirm.pm.clone();
        let step = if confirm.bundle.is_some() {
            self.buy_select(pm)
        } else {
            Step::BuyCustom { pm, form: CustomForm { field: Field::new(&format!("{}", confirm.cents as f64 / 100.0)), attempted: false } }
        };
        self.set_step(step);
    }

    fn buy_select(&self, pm: Value) -> Step {
        let focus = self
            .ctx
            .offer
            .as_ref()
            .and_then(|offer| offer.default_bundle_id.as_ref())
            .and_then(|id| self.ctx.presets.iter().position(|bundle| bundle.id == *id))
            .unwrap_or(0);
        Step::BuySelect { pm, focus }
    }

    fn purchase(&mut self, cents: i64, bundle: Option<Bundle>, custom: Option<Custom>) {
        self.set_step(Step::BuyPurchasing { anim: Clawd::idle(self.still) });
        let set_up = self.buying.as_ref().and_then(|entry| entry.set_up);
        let credit = bundle.as_ref().map(|b| b.local_credit).or(custom.as_ref().map(|c| c.credit)).unwrap_or(cents);
        let body = match bundle.as_ref().filter(|bundle| !bundle.id.is_empty()) {
            Some(bundle) => json!({ "amount": bundle.credit, "bundle_id": bundle.id, "expected_price_minor_units": bundle.price }),
            None => {
                let mut body = json!({ "amount": custom.as_ref().map(|c| c.amount).unwrap_or(cents) });
                if let Some(expected) = custom.as_ref().and_then(|c| c.expected_credit) {
                    body["expected_credit_minor_units"] = json!(expected);
                }
                if let Some(expected) = custom.as_ref().and_then(|c| c.expected_price) {
                    body["expected_price_minor_units"] = json!(expected);
                }
                body
            }
        };
        let offered = self.ctx.offer.is_some();
        let bundled = bundle.as_ref().is_some_and(|bundle| !bundle.id.is_empty());
        let previewed = custom.as_ref().is_some_and(|custom| custom.pct != 0);
        let used = move |data: &Value| {
            let discount = data.get("discount_minor_units").and_then(Value::as_f64).unwrap_or(if previewed { 1.0 } else { 0.0 });
            offered && (bundled || discount > 0.0)
        };
        let sender = self.sender.clone();
        tokio::spawn(async move {
            if let Some(skip_live_check) = set_up {
                if !crate::fable_consent::set_up_credits(skip_live_check).await {
                    let _ = sender.send(Event::Purchased(PurchaseEnd::Error(
                        "Couldn't turn on usage credits \u{2014} no charge was made.".into(),
                    )));
                    return;
                }
            }
            let answer = usage_credits::org_call(Method::POST, "contracts/prepaid/credits", Some(&body), Some(Duration::from_secs(30))).await;
            let end = match answer {
                Ok(data) => match data.get("payment_status").and_then(Value::as_str) {
                    Some("success") => PurchaseEnd::Success { credit, used_offer: used(&data) },
                    Some("pending_invoice") if data.get("purchase_id").is_some_and(|id| usage_credits::truthy(Some(id))) => PurchaseEnd::Polling {
                        id: data.get("purchase_id").map(value_text).unwrap_or_default(),
                        credit,
                        used_offer: used(&data),
                    },
                    Some("requires_action") => PurchaseEnd::Error(needs_verification()),
                    _ => PurchaseEnd::Error("Unexpected purchase state".into()),
                },
                Err(error) => PurchaseEnd::Error(if price_drift(&error) {
                    "Prices changed while this was open, so nothing was charged. Run /usage-credits again to see the current prices.".into()
                } else {
                    match user_facing(&error) {
                        Some(message) => format!("Purchase failed: {message}"),
                        None => "Purchase failed".into(),
                    }
                }),
            };
            let _ = sender.send(Event::Purchased(end));
        });
    }

    fn poll(&mut self, id: String, credit: i64, used_offer: bool) {
        let alive = Arc::new(());
        let watch: Weak<()> = Arc::downgrade(&alive);
        self.set_step(Step::BuyPolling { anim: Clawd::idle(self.still), credit, used_offer, _alive: alive });
        let (sender, generation) = (self.sender.clone(), self.generation);
        tokio::spawn(async move {
            let mut checks = 0;
            let outcome = loop {
                if watch.upgrade().is_none() {
                    return;
                }
                checks += 1;
                if checks > POLL_LIMIT {
                    break Err(format!("Purchase timed out \u{2014} check {SETTINGS_URL}"));
                }
                let answer = usage_credits::org_call(Method::GET, &format!("prepaid/commits/{id}"), None, None).await;
                if watch.upgrade().is_none() {
                    return;
                }
                match answer {
                    Ok(data) => match data.get("status").and_then(Value::as_str) {
                        Some("paid") => break Ok(()),
                        Some("failed") => break Err("Payment failed".into()),
                        Some("action_needed") => break Err(needs_verification()),
                        _ => tokio::time::sleep(POLL_EVERY).await,
                    },
                    Err(_) => break Err("Failed to check purchase status".into()),
                }
            };
            let _ = sender.send(Event::Polled { generation, outcome });
        });
    }

    pub(in crate::tui) fn service(&mut self) -> Outcome {
        let before = self.generation;
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Loaded(loaded) => {
                    if let Some(done) = self.loaded(*loaded) {
                        return done;
                    }
                }
                Event::Enabled { generation, ok } if generation == self.generation => {
                    if let Step::Enabling { ok: slot, .. } = &mut self.step {
                        *slot = Some(ok);
                    }
                }
                Event::ReloadSaved { generation, saved } if generation == self.generation => {
                    if let Step::AutoReloadSaving { saved: slot, .. } = &mut self.step {
                        *slot = Some(saved);
                    }
                }
                Event::Limit { saved: Err(reason), .. } => self.set_step(Step::Error {
                    msg: match reason {
                        Some(reason) => format!("Failed to update spend limit: {reason}"),
                        None => "Failed to update spend limit".into(),
                    },
                }),
                Event::Limit { saved: Ok(()), cents } => {
                    return Outcome::Done(Some(match cents {
                        None => "Monthly limit set to unlimited".into(),
                        Some(cents) => format!("Monthly limit updated to {}", money_fit(cents, &self.ctx.currency)),
                    }));
                }
                Event::Purchased(PurchaseEnd::Success { credit, used_offer }) => {
                    if self.ctx.offer.is_some() {
                        crate::offer_store::purchased(used_offer);
                    }
                    self.set_step(Step::BuySuccess { credit, anim: Clawd::celebrate(self.still) });
                }
                Event::Purchased(PurchaseEnd::Polling { id, credit, used_offer }) => {
                    self.poll(id, credit, used_offer);
                }
                Event::Purchased(PurchaseEnd::Error(msg)) => self.set_step(Step::Error { msg }),
                Event::Tax { generation, tax } if generation == self.generation => {
                    if let Step::BuyConfirm(confirm) = &mut self.step {
                        confirm.tax = tax;
                    }
                }
                Event::Polled { generation, outcome } if generation == self.generation => match outcome {
                    Ok(()) => {
                        if let Step::BuyPolling { credit, used_offer, .. } = self.step {
                            if self.ctx.offer.is_some() {
                                crate::offer_store::purchased(used_offer);
                            }
                            self.set_step(Step::BuySuccess { credit, anim: Clawd::celebrate(self.still) });
                        }
                    }
                    Err(msg) => self.set_step(Step::Error { msg }),
                },
                _ => {}
            }
        }
        match &self.step {
            Step::Enabling { anim, ok: Some(false) } if anim.done() => {
                self.set_step(Step::Error { msg: "Couldn't turn on usage credits".into() });
            }
            Step::AutoReloadSaving { anim: Some(anim), saved: Some(Err(reason)), .. } if anim.done() => {
                let msg = reload_failure(reason.as_deref());
                self.set_step(Step::Error { msg });
            }
            Step::AutoReloadSaving { anim: None, saved: Some(Err(reason)), .. } => {
                let msg = reload_failure(reason.as_deref());
                self.set_step(Step::Error { msg });
            }
            Step::AutoReloadSaving { anim: None, saved: Some(Ok(())), .. } => self.reload(true),
            Step::BuySuccess { credit, anim } if anim.done() => {
                let line = format!("Added {} of usage credits", money(*credit, &self.ctx.currency));
                return if self.buying.is_some() { Outcome::Purchased(line) } else { Outcome::Done(Some(line)) };
            }
            _ => {}
        }
        if self.generation != before { Outcome::Moved } else { Outcome::Stay }
    }
}

pub(in crate::tui) fn reduced_motion(cwd: &std::path::Path) -> bool {
    // The kept parses: the prompt's rule asks this every second.
    let read = |path: std::path::PathBuf| crate::config::read_json_cached(&path);
    [
        read(crate::config::local_settings_file(cwd)),
        read(cwd.join(".claude").join("settings.json")),
        read(crate::config::config_dir().join("settings.json")),
    ]
    .iter()
    .flatten()
    .find_map(|settings| settings.get("prefersReducedMotion").and_then(Value::as_bool))
    .unwrap_or(false)
}

fn reload_failure(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("Failed to update auto-reload: {reason}"),
        None => "Failed to update auto-reload".into(),
    }
}

impl LimitForm {
    fn new(current: Option<i64>) -> LimitForm {
        let prefill = current.map(amount_text).unwrap_or_else(|| "150".into());
        LimitForm { field: Field::new(&prefill), focus: 0, button: 0, confirm: None }
    }
}

impl ReloadForm {
    fn new(current: Option<&Value>, pm: Value) -> ReloadForm {
        let prefill = |key: &str, default: &str| {
            current
                .and_then(|settings| settings.get(key))
                .and_then(Value::as_f64)
                .map(|minor| amount_text(minor as i64))
                .unwrap_or_else(|| default.into())
        };
        ReloadForm {
            on: current.and_then(|settings| settings.get("enabled")) == Some(&Value::Bool(true)),
            pm,
            threshold: Field::new(&prefill("threshold_in_minor_units", "5")),
            reload_to: Field::new(&prefill("reload_to_in_minor_units", "15")),
            focus: 0,
            button: 0,
            confirm: None,
        }
    }
}

struct Choice {
    label: String,
    description: Option<String>,
    disabled: bool,
}

impl Choice {
    fn new(label: &str) -> Choice {
        Choice { label: label.to_string(), description: None, disabled: false }
    }
}

enum Pick {
    Nothing,
    Cancel,
    Chosen(usize),
}

fn select_key(key: &KeyEvent, focus: &mut usize, choices: &[Choice], digits: bool) -> Pick {
    let count = choices.len();
    if count == 0 {
        return Pick::Nothing;
    }
    *focus = (*focus).min(count - 1);
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    match crate::tui::panel::select_code(key.code) {
        KeyCode::Esc => Pick::Cancel,
        KeyCode::Up => {
            *focus = (*focus + count - 1) % count;
            Pick::Nothing
        }
        KeyCode::Down => {
            *focus = (*focus + 1) % count;
            Pick::Nothing
        }
        KeyCode::Enter if !choices[*focus].disabled => Pick::Chosen(*focus),
        KeyCode::Char(digit @ '1'..='9') if digits && plain => {
            let index = digit as usize - '1' as usize;
            if index < count && !choices[index].disabled { Pick::Chosen(index) } else { Pick::Nothing }
        }
        _ => Pick::Nothing,
    }
}

enum Act {
    Stay,
    Done(Option<String>),
    Reload,
    TurnOn,
    Go(Step),
    BuySelect(Value),
    Confirm { pm: Value, cents: i64, bundle: Option<Bundle>, custom: Option<Custom> },
    Back,
    Purchase(i64, Option<Bundle>, Option<Custom>),
    Limit(Option<i64>),
    SaveReload(bool, Option<i64>, Option<i64>),
    OpenSettings(Option<String>),
}

fn enabled_choices(usage: &Value, balance: Option<&Value>, currency: &str) -> Vec<(Choice, &'static str)> {
    let shown = balance.and_then(|b| b.get("amount")).and_then(Value::as_f64).map(|amount| money(amount as i64, currency));
    let auto = balance.and_then(|b| b.pointer("/auto_reload_settings/enabled")) == Some(&Value::Bool(true));
    let label = format!("{} balance \u{b7} auto-reload {}\n", shown.unwrap_or_else(|| "\u{2014}".into()), if auto { "on" } else { "off" });
    let mut choices = vec![(Choice::new(&label), "auto_reload"), (Choice::new("Buy more"), "buy")];
    if usage.get("is_enabled") != Some(&Value::Bool(false)) {
        choices.push((Choice::new("Continue with usage credits"), "continue"));
    }
    choices.push((Choice::new("Adjust monthly limit"), "adjust"));
    choices.push((Choice::new("Manage on claude.ai"), "manage"));
    choices
}

fn preset_choices(ctx: &Ctx) -> Vec<Choice> {
    let extra = ctx.offer.as_ref().is_some_and(|offer| offer.kind == OfferKind::ExtraCredit);
    let mut choices: Vec<Choice> = ctx
        .presets
        .iter()
        .map(|bundle| {
            if extra && bundle.local_credit > bundle.local_price {
                let pct = bonus_pct(bundle.credit, bundle.price);
                return Choice {
                    label: format!("Pay {} \u{b7} Get {}", money_fit(bundle.local_price, &ctx.currency), money_fit(bundle.local_credit, &ctx.currency)),
                    description: (pct > 0).then(|| format!("+{pct}% credit")),
                    disabled: false,
                };
            }
            let pct = saving_pct(bundle.credit, bundle.price);
            Choice {
                label: money_fit(bundle.local_credit, &ctx.currency),
                description: (pct > 0).then(|| format!("Save {pct}%")),
                disabled: false,
            }
        })
        .collect();
    let least_bonus = ctx
        .offer
        .as_ref()
        .filter(|offer| offer.kind == OfferKind::ExtraCredit && ctx.usd_rate.is_some())
        .and_then(|offer| offer.bonus_tiers.as_ref())
        .and_then(|tiers| tiers.iter().map(|tier| tier.bonus_pct).min());
    choices.push(Choice {
        label: "Custom amount\u{2026}".into(),
        description: least_bonus.map(|pct| format!("Get {pct}% extra credit or more")),
        disabled: false,
    });
    choices.push(Choice::new("Cancel"));
    choices
}

impl Flow {
    pub(in crate::tui) fn key(&mut self, key: KeyEvent) -> Outcome {
        if self.bridging() {
            return Outcome::Stay;
        }
        if matches!(self.step, Step::NotEnabled { .. }) && matches!(key.code, KeyCode::Enter | KeyCode::Esc | KeyCode::Up | KeyCode::Down) {
            let recent = self.refused.is_some_and(|at| at.elapsed() < BUSY_GRACE);
            if self.entered.elapsed() < BUSY_GRACE || recent {
                self.refused = Some(Instant::now());
                return Outcome::Stay;
            }
        }
        let self_buying = self.buying.is_some();
        let Flow { step, ctx, .. } = self;
        let act = match step {
            Step::NotEnabled { focus, .. } => {
                match select_key(&key, focus, &[Choice::new("Turn on"), Choice::new("Cancel")], false) {
                    Pick::Nothing => Act::Stay,
                    Pick::Chosen(0) => Act::TurnOn,
                    Pick::Cancel | Pick::Chosen(_) => Act::Done(None),
                }
            }
            Step::Enabled { usage, balance, pm, focus } => {
                let listed = enabled_choices(usage, balance.as_ref(), &ctx.currency);
                let (choices, actions): (Vec<Choice>, Vec<&str>) = listed.into_iter().unzip();
                match select_key(&key, focus, &choices, true) {
                    Pick::Nothing => Act::Stay,
                    Pick::Cancel => Act::Done(None),
                    Pick::Chosen(index) => match (actions[index], pm.as_ref()) {
                        ("continue", _) => Act::Done(Some("Continuing with usage credits".into())),
                        ("buy" | "auto_reload", None) => Act::Done(Some(no_card())),
                        ("buy", Some(pm)) => Act::BuySelect(pm.clone()),
                        ("auto_reload", Some(pm)) => {
                            let current = balance.as_ref().and_then(|b| b.get("auto_reload_settings")).filter(|v| !v.is_null());
                            Act::Go(Step::AutoReloadConfig(Box::new(ReloadForm::new(current, pm.clone()))))
                        }
                        ("adjust", _) => {
                            let current = usage.get("monthly_limit").and_then(Value::as_f64).map(|cents| cents as i64);
                            Act::Go(Step::AdjustLimit(LimitForm::new(current)))
                        }
                        _ => Act::OpenSettings(Some(format!("Opening {SETTINGS_URL}"))),
                    },
                }
            }
            Step::AdjustLimit(form) => limit_key(form, &key),
            Step::AutoReloadConfig(form) => reload_key(form, &key, &ctx.currency),
            Step::BuySelect { pm, focus } => {
                let choices = preset_choices(ctx);
                let presets = ctx.presets.len();
                match select_key(&key, focus, &choices, true) {
                    Pick::Nothing => Act::Stay,
                    Pick::Chosen(index) if index < presets => {
                        let bundle = ctx.presets[index].clone();
                        Act::Confirm { pm: pm.clone(), cents: bundle.local_price, bundle: Some(bundle), custom: None }
                    }
                    Pick::Chosen(index) if index == presets => {
                        Act::Go(Step::BuyCustom { pm: pm.clone(), form: CustomForm { field: Field::new("75"), attempted: false } })
                    }
                    Pick::Cancel | Pick::Chosen(_) if self_buying => Act::Done(None),
                    Pick::Cancel | Pick::Chosen(_) => Act::Reload,
                }
            }
            Step::BuyCustom { pm, form } => match key.code {
                KeyCode::Esc => Act::BuySelect(pm.clone()),
                KeyCode::Enter => match parse_amount(&form.field.value) {
                    Ok(cents) if !(ctx.currency == "USD" && cents < CUSTOM_MINIMUM) => {
                        let shown = preview(cents, ctx);
                        let custom = (shown.kind != PreviewKind::Plain || shown.withheld.is_some()).then_some(shown);
                        Act::Confirm { pm: pm.clone(), cents, bundle: None, custom }
                    }
                    _ => {
                        form.attempted = true;
                        Act::Stay
                    }
                },
                _ => {
                    form.field.key(&key);
                    Act::Stay
                }
            },
            Step::BuyConfirm(confirm) => match confirm.typing.as_mut().map(|typing| typing.key(&key)) {
                Some(Typed::Stay) => Act::Stay,
                Some(Typed::Back) => {
                    confirm.typing = None;
                    Act::Stay
                }
                Some(Typed::Confirm) => Act::Purchase(confirm.cents, confirm.bundle.clone(), confirm.custom.clone()),
                None => {
                    let choices = confirm.options(&ctx.currency);
                    let go_back_only = matches!(confirm.tax, Tax::Missing);
                    match select_key(&key, &mut confirm.focus, &choices, true) {
                        Pick::Nothing => Act::Stay,
                        Pick::Chosen(0) if !go_back_only => {
                            confirm.typing = Some(TypeYes::new("Buy usage credits for", confirm.total()));
                            Act::Stay
                        }
                        Pick::Cancel | Pick::Chosen(_) => Act::Back,
                    }
                }
            },
            Step::Error { .. } => match key.code {
                KeyCode::Enter => Act::OpenSettings(None),
                KeyCode::Esc => Act::Done(None),
                _ => Act::Stay,
            },
            Step::Loading
            | Step::Enabling { .. }
            | Step::Adjusting
            | Step::AutoReloadSaving { .. }
            | Step::BuyPurchasing { .. }
            | Step::BuyPolling { .. }
            | Step::BuySuccess { .. } => Act::Stay,
        };
        self.apply(act)
    }

    fn apply(&mut self, act: Act) -> Outcome {
        match act {
            Act::Stay => {}
            Act::Done(text) => return Outcome::Done(text),
            Act::Reload => self.reload(true),
            Act::TurnOn => self.turn_on(),
            Act::Go(step) => self.set_step(step),
            Act::BuySelect(pm) => {
                let step = self.buy_select(pm);
                self.set_step(step);
            }
            Act::Confirm { pm, cents, bundle, custom } => self.open_confirm(pm, cents, bundle, custom),
            Act::Back => self.back_from_confirm(),
            Act::Purchase(cents, bundle, custom) => self.purchase(cents, bundle, custom),
            Act::Limit(cents) => self.set_limit(cents),
            Act::SaveReload(enabled, threshold, reload_to) => self.save_reload(enabled, threshold, reload_to),
            Act::OpenSettings(text) => {
                tokio::spawn(async {
                    usage_credits::open_browser(SETTINGS_URL).await;
                });
                return Outcome::Done(text);
            }
        }
        Outcome::Stay
    }
}

fn limit_key(form: &mut LimitForm, key: &KeyEvent) -> Act {
    if let Some((typed, amount)) = form.confirm.as_mut().map(|confirm| (confirm.key(key), confirm.amount)) {
        return match typed {
            Typed::Stay => Act::Stay,
            Typed::Back => {
                form.confirm = None;
                Act::Stay
            }
            Typed::Confirm => Act::Limit(Some(amount)),
        };
    }
    match key.code {
        KeyCode::Tab | KeyCode::BackTab => form.focus = if form.focus == 0 { 1 } else { 0 },
        KeyCode::Esc => return Act::Reload,
        KeyCode::Enter | KeyCode::Down if form.focus == 0 => form.focus = 1,
        _ if form.focus == 0 => {
            form.field.key(key);
        }
        KeyCode::Up => form.focus = 0,
        KeyCode::Left => form.button = form.button.saturating_sub(1),
        KeyCode::Right => form.button = (form.button + 1).min(LIMIT_BUTTONS.len() - 1),
        KeyCode::Enter => match LIMIT_BUTTONS[form.button].0 {
            "set" => match parse_amount(&form.field.value) {
                Ok(cents) if cents > LIMIT_CONFIRM_ABOVE => {
                    form.confirm = Some(TypeYes::new("Set your monthly spend limit to", cents));
                }
                Ok(cents) => return Act::Limit(Some(cents)),
                Err(_) => {}
            },
            "unlimited" => return Act::Limit(None),
            _ => return Act::Reload,
        },
        _ => {}
    }
    Act::Stay
}

fn reload_key(form: &mut ReloadForm, key: &KeyEvent, currency: &str) -> Act {
    if let Some(typed) = form.confirm.as_mut().map(|confirm| confirm.key(key)) {
        return match typed {
            Typed::Stay => Act::Stay,
            Typed::Back => {
                form.confirm = None;
                Act::Stay
            }
            Typed::Confirm => match (parse_amount(&form.threshold.value), parse_amount(&form.reload_to.value)) {
                (Ok(threshold), Ok(reload_to)) => Act::SaveReload(true, Some(threshold), Some(reload_to)),
                _ => Act::Stay,
            },
        };
    }
    let back = |focus: usize| focus.saturating_sub(1);
    match (key.code, form.focus) {
        (KeyCode::BackTab, _) => form.focus = back(form.focus),
        (KeyCode::Tab, _) if key.modifiers.contains(KeyModifiers::SHIFT) => form.focus = back(form.focus),
        (KeyCode::Tab, _) => form.focus = (form.focus + 1).min(2),
        (KeyCode::Esc, _) => return Act::Reload,
        (KeyCode::Enter | KeyCode::Down, 0) => form.focus = 1,
        (_, 0) => {
            form.threshold.key(key);
        }
        (KeyCode::Up, 1) => form.focus = 0,
        (KeyCode::Enter | KeyCode::Down, 1) => form.focus = 2,
        (_, 1) => {
            form.reload_to.key(key);
        }
        (KeyCode::Up, _) => form.focus = 1,
        (KeyCode::Left, _) => form.button = form.button.saturating_sub(1),
        (KeyCode::Right, _) => form.button = (form.button + 1).min(form.buttons().len() - 1),
        (KeyCode::Enter, _) => match form.buttons()[form.button].0 {
            "save" => {
                let parsed = (parse_amount(&form.threshold.value), parse_amount(&form.reload_to.value));
                if let (Ok(_), Ok(reload_to)) = parsed {
                    if form.problem(currency).is_empty() {
                        form.confirm = Some(TypeYes::new("Auto-reload will top your balance up to", reload_to));
                    }
                }
            }
            "off" => return Act::SaveReload(false, None, None),
            _ => return Act::Reload,
        },
        _ => {}
    }
    Act::Stay
}

fn para(text: &str, style: Style, cap: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.is_empty() {
            out.push(Line::default());
            continue;
        }
        for row in wrap(line, cap) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
        }
    }
    out
}

fn dialog(width: usize, title: &str, accent: Color, groups: Vec<Vec<Line<'static>>>, guide: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = head(width, title, accent);
    for group in groups.into_iter().filter(|group| !group.is_empty()) {
        out.push(Line::default());
        out.extend(group);
    }
    out.push(Line::default());
    out.push(super::guide(&guide.map_or_else(crate::keybindings::confirm_guide, str::to_string), crate::tui::dialog_guide::Escape::Cancel, theme));
    out
}

fn choice_lines(choices: &[Choice], focus: usize, indexes: bool, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let dim = theme.dim_style();
    let number_width = if indexes { format!("{}. ", choices.len()).len() } else { 0 };
    let first = |choice: &Choice| choice.label.split('\n').next().unwrap_or_default().to_string();
    let label_width = choices.iter().map(|choice| first(choice).width()).max().unwrap_or(0);
    let mut out = Vec::new();
    for (index, choice) in choices.iter().enumerate() {
        let focused = index == focus;
        let style = if choice.disabled {
            dim
        } else if focused {
            accent
        } else {
            Style::default()
        };
        let mut rows = choice.label.split('\n');
        let head_text = rows.next().unwrap_or_default().to_string();
        let mut spans = vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
            Span::raw(" "),
        ];
        if indexes {
            spans.push(Span::styled(format!("{:<number_width$}", format!("{}. ", index + 1)), dim));
        }
        let head_width = head_text.width();
        spans.push(Span::styled(head_text, style));
        if let Some(description) = &choice.description {
            spans.push(Span::raw(" ".repeat(label_width - head_width + 2)));
            spans.push(Span::styled(description.clone(), dim));
        }
        out.push(Line::from(spans));
        for row in rows {
            if row.is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from(vec![Span::raw(" ".repeat(5 + number_width)), Span::styled(row.to_string(), style)]));
            }
        }
    }
    out
}

fn input_box(content: Vec<Span<'static>>, border: Color, width: usize) -> Vec<Line<'static>> {
    let width = width.max(4);
    let edge = Style::default().fg(border);
    let used: usize = content.iter().map(|span| span.content.width()).sum();
    let mut middle = vec![Span::raw("  "), Span::styled("\u{2502}", edge), Span::raw(" ")];
    middle.extend(content);
    middle.push(Span::raw(" ".repeat(width.saturating_sub(4 + used))));
    middle.push(Span::raw(" "));
    middle.push(Span::styled("\u{2502}", edge));
    vec![
        Line::from(vec![Span::raw("  "), Span::styled(format!("\u{250c}{}\u{2510}", "\u{2500}".repeat(width - 2)), edge)]),
        Line::from(middle),
        Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2514}{}\u{2518}", "\u{2500}".repeat(width - 2)), edge)]),
    ]
}

fn buttons_line(labels: &[&str], active: bool, button: usize, theme: &Theme) -> Vec<Span<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    let mut spans = vec![Span::raw("  ")];
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let chosen = active && index == button;
        let style = if chosen { accent } else { Style::default() };
        spans.push(Span::styled(format!("{} {label}", if chosen { "\u{276f}" } else { " " }), style));
    }
    spans
}

fn bar(ratio: f64, width: usize, fill: Color, empty: Color) -> Span<'static> {
    const STEPS: [&str; 9] = [" ", "\u{258f}", "\u{258e}", "\u{258d}", "\u{258c}", "\u{258b}", "\u{258a}", "\u{2589}", "\u{2588}"];
    let ratio = ratio.clamp(0.0, 1.0);
    let full = (ratio * width as f64).floor() as usize;
    let mut text = STEPS[8].repeat(full);
    if full < width {
        let part = ratio * width as f64 - full as f64;
        text.push_str(STEPS[(part * 8.0).floor() as usize]);
        text.push_str(&" ".repeat(width - full - 1));
    }
    Span::styled(text, Style::default().fg(fill).bg(empty))
}

pub(in crate::tui) fn bar_colors(theme_name: &str) -> (Color, Color) {
    match crate::system_theme::resolve(theme_name) {
        "light" => (color(87, 105, 247), color(213, 218, 253)),
        "light-daltonized" => (color(51, 102, 255), color(204, 217, 255)),
        "dark-daltonized" => (color(153, 204, 255), color(69, 92, 115)),
        "light-ansi" => (ansi_color("blue"), ansi_color("white")),
        "dark-ansi" => (ansi_color("yellow"), ansi_color("blackBright")),
        _ => (color(177, 185, 249), color(80, 83, 112)),
    }
}

fn offer_header(offer: Option<&Offer>) -> Option<String> {
    let offer = offer?;
    let (key, fallback) = match offer.kind {
        OfferKind::PctOff => ("dialogHeaderPctOff", "Limited-time offer: at least {pct}% off \u{b7} {days} left"),
        OfferKind::ExtraCredit => ("dialogHeaderExtraCredit", "Limited-time offer: at least {pct}% extra credit \u{b7} {days} left"),
    };
    crate::offer_store::offer_text(key, fallback, offer.headline_pct, offer.days_left)
}

fn validity_notice(months: &Value) -> Option<String> {
    if !flag("tengu_satchel_banjo") {
        return None;
    }
    let months = months.as_f64().filter(|months| months.fract() == 0.0 && *months > 0.0)? as i64;
    Some(format!("Usage credits are valid for {months} {}. Learn more: {EXPIRY_ARTICLE}", if months == 1 { "month" } else { "months" }))
}

fn expiry_notice(balance: Option<&Value>) -> Option<(String, bool)> {
    if !flag("tengu_juniper_bassoon") {
        return None;
    }
    let now = Local::now();
    let now_ms = now.timestamp_millis();
    let mut soonest: Option<(i64, i64, String, Option<String>)> = None;
    for tranche in balance.and_then(|b| b.get("promo_tranches")).and_then(Value::as_array).into_iter().flatten() {
        let Some(amount) = tranche.get("remaining_amount_minor_units").and_then(Value::as_f64).filter(|amount| *amount > 0.0) else { continue };
        let Some(expires) = tranche
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis())
        else {
            continue;
        };
        if expires <= now_ms {
            continue;
        }
        let Some(currency) = one_line(tranche.get("currency").and_then(Value::as_str).unwrap_or_default()) else { continue };
        if soonest.as_ref().is_none_or(|(at, ..)| expires < *at) {
            let name = tranche.get("name").and_then(Value::as_str).and_then(one_line);
            soonest = Some((expires, amount as i64, currency, name));
        }
    }
    let (expires, amount, currency, name) = soonest?;
    let shown = money(amount, &currency);
    let named = name.map(|name| format!(" \u{b7} {name}")).unwrap_or_default();
    let at = Local.timestamp_millis_opt(expires).single()?;
    if expires - now_ms < 864_000_000 {
        let days = at.date_naive().signed_duration_since(now.date_naive()).num_days();
        let when = if days <= 0 {
            "today".to_string()
        } else if days == 1 {
            "in 1 day".to_string()
        } else {
            format!("in {days} days")
        };
        return Some((format!("{shown} of your balance expires {when}{named}"), true));
    }
    let date = if at.year() == now.year() { at.format("%b %-d").to_string() } else { at.format("%b %-d, %Y").to_string() };
    Some((format!("{shown} expires {date}{named}"), false))
}

fn next_reset() -> String {
    let now = Local::now();
    let (year, month) = if now.month() == 12 { (now.year() + 1, 1) } else { (now.year(), now.month() + 1) };
    chrono::NaiveDate::from_ymd_opt(year, month, 1).map(|date| date.format("%b %-d").to_string()).unwrap_or_default()
}

impl Flow {
    pub(in crate::tui) fn lines(&self, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let currency = self.ctx.currency.as_str();
        let spinner = |message: &str| vec![Line::default(), spinner_row(message, theme)];
        if self.bridging() {
            return spinner(LOADING);
        }
        match &self.step {
            Step::Loading => spinner(LOADING),
            Step::Adjusting => spinner("Updating spend limit\u{2026}"),
            Step::AutoReloadSaving { anim: None, .. } => spinner("Turning off auto-reload\u{2026}"),
            Step::AutoReloadSaving { anim: Some(anim), .. } => {
                clawd_view(anim, Span::styled("Turning on auto-reload\u{2026}", dim), 1, theme)
            }
            Step::Enabling { anim, .. } => clawd_view(anim, Span::styled("Turning on usage credits\u{2026}", dim), 1, theme),
            Step::BuyPurchasing { anim } => {
                clawd_view(anim, Span::styled("Processing payment\u{2026} (may take a few seconds)", dim), 2, theme)
            }
            Step::BuyPolling { anim, .. } => {
                clawd_view(anim, Span::styled("Confirming payment\u{2026} (may take a few seconds)", dim), 2, theme)
            }
            Step::BuySuccess { credit, anim } => clawd_view(
                anim,
                Span::styled(format!("Added {} of usage credits", money(*credit, currency)), Style::default().fg(theme.success)),
                1,
                theme,
            ),
            Step::NotEnabled { pm, focus } => {
                let card_line = match pm {
                    Some(pm) => format!("Card on file: {}", card(pm)),
                    None => format!("No card on file \u{2014} add one at {SETTINGS_URL} before buying."),
                };
                let groups = vec![
                    para("Keep using Claude when you hit a limit.", Style::default(), inner),
                    para(&card_line, dim, inner),
                    para(&format!("By turning on, you agree to turn on usage credits as defined in our Help Center article:\n{HELP_ARTICLE}"), dim, inner),
                    choice_lines(&[Choice::new("Turn on"), Choice::new("Cancel")], *focus, false, theme),
                ];
                dialog(width, "Turn on usage credits", theme.suggestion, groups, None, theme)
            }
            Step::Enabled { usage, balance, focus, .. } => self.enabled_view(usage, balance.as_ref(), *focus, width, theme_name, theme),
            Step::AdjustLimit(form) => match &form.confirm {
                Some(confirm) => type_yes_view(confirm, width, currency, theme),
                None => limit_view(form, width, currency, theme),
            },
            Step::AutoReloadConfig(form) => match &form.confirm {
                Some(confirm) => type_yes_view(confirm, width, currency, theme),
                None => reload_view(form, width, currency, theme),
            },
            Step::BuySelect { pm, focus } => {
                let mut groups = Vec::new();
                if let Some(header) = offer_header(self.ctx.offer.as_ref()) {
                    groups.push(para(&header, Style::default().fg(theme.success), inner));
                }
                groups.push(para(&format!("Payment: {}", card(pm)), dim, inner));
                groups.push(choice_lines(&preset_choices(&self.ctx), *focus, true, theme));
                groups.push(para(PAY_NOTE, dim, inner));
                if let Some(notice) = validity_notice(&self.ctx.expiry_months) {
                    groups.push(para(&notice, dim, inner));
                }
                dialog(width, "Buy usage credits", theme.suggestion, groups, None, theme)
            }
            Step::BuyCustom { pm, form } => self.custom_view(pm, form, width, theme),
            Step::BuyConfirm(confirm) => match &confirm.typing {
                Some(typing) => type_yes_view(typing, width, currency, theme),
                None => self.confirm_view(confirm, width, theme),
            },
            Step::Error { msg } => dialog(
                width,
                "Usage credits",
                theme.error,
                vec![para(msg, Style::default().fg(theme.error), inner)],
                Some(&format!("Enter to open {SETTINGS_URL} \u{b7} Esc to cancel")),
                theme,
            ),
        }
    }

    fn enabled_view(&self, usage: &Value, balance: Option<&Value>, focus: usize, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let currency = self.ctx.currency.as_str();
        let number = |key: &str| usage.get(key).and_then(Value::as_f64);
        let spent = number("used_credits").map(|cents| money(cents as i64, currency)).unwrap_or_else(|| "\u{2014}".into());
        let limit = number("monthly_limit").map(|cents| money_fit(cents as i64, currency)).unwrap_or_else(|| "Unlimited".into());
        let used = number("utilization").map(|pct| pct.round() as i64).unwrap_or(0);
        let expiry = expiry_notice(balance);
        let mut groups = Vec::new();
        if usage.get("is_enabled") == Some(&Value::Bool(false)) {
            let warning = if usage.get("disabled_reason").and_then(Value::as_str) == Some("out_of_credits") {
                "Out of usage credits \u{2014} buy more below to keep going."
            } else {
                "You've hit your monthly limit \u{2014} raise it below, or it resets next month."
            };
            groups.push(para(warning, Style::default().fg(theme.warning), inner));
        }
        if let Some((text, true)) = &expiry {
            groups.push(para(text, Style::default().fg(theme.warning), inner));
        }
        let (fill, empty) = bar_colors(theme_name);
        let mut status = vec![Line::from(vec![
            Span::raw("  "),
            Span::raw(format!("{spent} spent")),
            Span::raw(" "),
            bar(used as f64 / 100.0, width.saturating_sub(6).min(50), fill, empty),
            Span::raw(" "),
            Span::raw(format!("{used}% used")),
        ])];
        status.extend(para(&format!("Resets {} \u{b7} {limit} monthly limit", next_reset()), dim, inner));
        if let Some((text, false)) = &expiry {
            status.extend(para(text, dim, inner));
        }
        groups.push(status);
        let choices: Vec<Choice> = enabled_choices(usage, balance, currency).into_iter().map(|(choice, _)| choice).collect();
        groups.push(choice_lines(&choices, focus, true, theme));
        dialog(width, "Usage credits", theme.suggestion, groups, None, theme)
    }

    fn custom_view(&self, pm: &Value, form: &CustomForm, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let ctx = &self.ctx;
        let currency = ctx.currency.as_str();
        let tiered = ctx.offer.as_ref().is_some_and(|offer| offer.kind == OfferKind::ExtraCredit && offer.bonus_tiers.is_some());
        let subtitle = if tiered && ctx.usd_rate.is_some() {
            format!("Amount to pay \u{b7} Payment: {}", card(pm))
        } else {
            format!("Payment: {}", card(pm))
        };
        let parsed = parse_amount(&form.field.value);
        let minimum = (currency == "USD").then_some(CUSTOM_MINIMUM);
        let below = matches!((&parsed, minimum), (Ok(cents), Some(least)) if *cents < least);
        let error = match (&parsed, minimum) {
            (Err(error), _) if !form.field.value.trim().is_empty() || form.attempted => error.clone(),
            (Ok(_), Some(least)) if below => format!("Minimum is {}", money_as(least as f64, currency, MoneyStyle::Whole)),
            _ => String::new(),
        };
        let mut entry = vec![Span::raw("  "), Span::raw(currency_prefix(currency)), Span::raw(" ")];
        entry.extend(form.field.spans(true));
        let mut groups = vec![para(&subtitle, dim, inner), vec![Line::from(entry)], para(PAY_NOTE, dim, inner)];
        if let (Ok(cents), false) = (&parsed, below) {
            let shown = custom_preview_text(*cents, ctx).unwrap_or_else(|| format!("Buys {} of usage credits", money(*cents, currency)));
            groups.push(para(&shown, Style::default().fg(theme.success), inner));
        }
        if !error.is_empty() {
            groups.push(para(&error, Style::default().fg(theme.error), inner));
        }
        dialog(width, "Buy usage credits", theme.suggestion, groups, None, theme)
    }

    fn confirm_view(&self, confirm: &Confirm, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let ctx = &self.ctx;
        let currency = ctx.currency.as_str();
        let (pay, credit) = (confirm.pay(), confirm.credit());
        let difference = credit - pay;
        let off = saving_pct(credit, pay);
        let extra_kind = match &confirm.custom {
            Some(custom) => custom.kind == PreviewKind::ExtraCredit,
            None => ctx.offer.as_ref().is_some_and(|offer| offer.kind == OfferKind::ExtraCredit),
        };
        let extra = credit > pay && extra_kind;
        let months = validity_notice(&ctx.expiry_months).and_then(|_| ctx.expiry_months.as_f64()).map(|months| months as i64);
        let unit = |months: i64| if months == 1 { "mo" } else { "mos" };
        let column = width.saturating_sub(6).min(44);
        let row = |label: &str, value: &str, style: Style| {
            let gap = column.saturating_sub(label.width() + value.width()).max(1);
            Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), style), Span::raw(" ".repeat(gap)), Span::styled(value.to_string(), style)])
        };
        let rule = Line::from(vec![Span::raw("  "), Span::styled("\u{2500}".repeat(column), dim)]);
        let mut summary = Vec::new();
        if extra {
            let label = match months {
                Some(months) => format!("Credits +{}% (valid for {months} {})", bonus_pct(credit, pay), unit(months)),
                None => format!("Usage credits (+{}% extra)", bonus_pct(credit, pay)),
            };
            summary.push(row(&label, &money(credit, currency), Style::default()));
            summary.push(rule.clone());
            summary.push(row("You pay", &money(pay, currency), Style::default()));
        } else {
            let label = match months {
                Some(months) => format!("Usage credits (valid for {months} {})", unit(months)),
                None => "Subtotal".into(),
            };
            summary.push(row(&label, &money(credit, currency), Style::default()));
            if difference > 0 {
                let label = if off > 0 { format!("Discount ({off}%)") } else { "Discount".into() };
                summary.push(row(&label, &format!("\u{2212}{}", money(difference, currency)), Style::default()));
                summary.push(rule.clone());
                summary.push(row("Subtotal after discount", &money(pay, currency), Style::default()));
            }
        }
        let total = match &confirm.tax {
            Tax::Loading => {
                summary.push(row("Tax", "\u{2026}", dim));
                "\u{2026}".to_string()
            }
            Tax::Missing => {
                summary.push(row("Tax", "\u{2014}", dim));
                "\u{2014}".to_string()
            }
            Tax::Known { minor, rate, label } => {
                let rate = (rate * 100.0).round() / 100.0;
                let named = format!("{} ({rate}%)", label.as_deref().unwrap_or("Tax"));
                summary.push(row(&named, &money(*minor, currency), Style::default()));
                money(confirm.total(), currency)
            }
        };
        summary.push(rule);
        summary.push(row("Total due", &total, Style::default().add_modifier(Modifier::BOLD)));
        let mut groups = vec![summary];
        if let Some(custom) = confirm.custom.as_ref().filter(|custom| custom.withheld.is_some()) {
            groups.push(para(&withheld_note(custom, ctx.cap_remaining, currency), dim, inner));
        }
        groups.push(vec![Line::from(vec![Span::raw("  "), Span::raw("Payment "), Span::styled(card(&confirm.pm), dim)])]);
        let missing = matches!(confirm.tax, Tax::Missing);
        if missing {
            groups.push(para(&format!("Couldn't calculate tax. Try again, or buy at {SETTINGS_URL}"), Style::default().fg(theme.warning), inner));
        }
        groups.push(choice_lines(&confirm.options(currency), confirm.focus, true, theme));
        if !missing {
            groups.push(para(PAY_NOTE, dim, inner));
        }
        dialog(width, "Buy usage credits", theme.suggestion, groups, None, theme)
    }
}

fn custom_preview_text(cents: i64, ctx: &Ctx) -> Option<String> {
    let shown = preview(cents, ctx);
    let currency = ctx.currency.as_str();
    match shown.kind {
        PreviewKind::ExtraCredit => Some(format!(
            "Pay {} \u{b7} Get {} of usage credits (+{}%)",
            money(shown.pay, currency),
            money(shown.credit, currency),
            shown.pct
        )),
        PreviewKind::Discount => Some(format!(
            "Buys {} of usage credits for {} ({}% off)",
            money(shown.credit, currency),
            money(shown.pay, currency),
            shown.pct
        )),
        PreviewKind::Plain => shown
            .withheld
            .map(|_| format!("Buys {} of usage credits \u{b7} {}", money(shown.credit, currency), withheld_note(&shown, ctx.cap_remaining, currency))),
    }
}

fn clawd_view(anim: &Clawd, message: Span<'static>, padding: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::default(); padding];
    let level = if anim.height() == 4 { 2 } else { 1 };
    for (index, mut spans) in anim.rows(theme).into_iter().enumerate() {
        if index == level {
            spans.push(Span::raw("  "));
            spans.push(message.clone());
        }
        out.push(Line::from(spans));
    }
    out
}

fn type_yes_view(typing: &TypeYes, width: usize, currency: &str, theme: &Theme) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let state = if typing.typed_yes() {
        Some(theme.success)
    } else if typing.wrong {
        Some(theme.error)
    } else {
        None
    };
    let prompt = state.map(|tone| Style::default().fg(tone)).unwrap_or_else(|| theme.dim_style());
    let groups = vec![
        para(&format!("{} {}.", typing.question, money(typing.amount, currency)), Style::default(), inner),
        para("Type yes to confirm.", prompt, inner),
        input_box(typing.field.spans(true), state.unwrap_or(theme.warning), inner),
    ];
    dialog(width, "Confirm amount", theme.warning, groups, None, theme)
}

fn limit_view(form: &LimitForm, width: usize, currency: &str, theme: &Theme) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let parsed = parse_amount(&form.field.value);
    let error = match &parsed {
        Err(error) if !form.field.value.trim().is_empty() || form.focus == 1 => error.clone(),
        _ => String::new(),
    };
    let border = if form.focus == 0 { theme.suggestion } else { theme.dim };
    let mut entry = vec![Span::raw(currency_prefix(currency))];
    entry.extend(form.field.spans(form.focus == 0));
    let mut groups = vec![
        para("You can set a maximum amount you can spend on usage credits per month.", Style::default(), inner),
        input_box(entry, border, inner),
    ];
    if let Ok(cents) = parsed {
        groups.push(para(&format!("Monthly limit: {}", money(cents, currency)), Style::default().fg(theme.success), inner));
    }
    if !error.is_empty() {
        groups.push(para(&error, Style::default().fg(theme.error), inner));
    }
    groups.push(para("This spend limit goes into effect immediately.", theme.dim_style(), inner));
    let labels: Vec<&str> = LIMIT_BUTTONS.iter().map(|(_, label)| *label).collect();
    groups.push(vec![Line::from(buttons_line(&labels, form.focus == 1, form.button, theme))]);
    dialog(width, "Set monthly spend limit", theme.suggestion, groups, None, theme)
}

fn reload_view(form: &ReloadForm, width: usize, currency: &str, theme: &Theme) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4).max(1);
    let dim = theme.dim_style();
    let error_style = Style::default().fg(theme.error);
    let threshold = parse_amount(&form.threshold.value);
    let reload_to = parse_amount(&form.reload_to.value);
    let problem = form.problem(currency);
    let threshold_error = match &threshold {
        Err(error) if !form.threshold.value.trim().is_empty() || form.focus != 0 => error.clone(),
        _ => String::new(),
    };
    let reload_error = match &reload_to {
        Err(error) if !form.reload_to.value.trim().is_empty() || form.focus == 2 => error.clone(),
        _ => String::new(),
    };
    let mut intro = vec![Span::raw("  "), Span::raw("Automatically buy more usage credits when your balance is low.")];
    if form.on {
        intro.push(Span::styled(" \u{b7} Currently on", Style::default().fg(theme.success)));
    }
    let field_group = |label: &str, field: &Field, focused: bool, error: &str| {
        let border = if !error.is_empty() {
            theme.error
        } else if focused {
            theme.suggestion
        } else {
            theme.dim
        };
        let mut entry = vec![Span::raw(currency_prefix(currency))];
        entry.extend(field.spans(focused));
        let mut lines = para(label, dim, inner);
        lines.extend(input_box(entry, border, inner));
        if !error.is_empty() {
            lines.extend(para(error, error_style, inner));
        }
        lines
    };
    let mut groups = vec![
        vec![Line::from(intro)],
        para(&format!("Card on file: {}", card(&form.pm)), dim, inner),
        field_group("When usage credit balance falls below:", &form.threshold, form.focus == 0, &threshold_error),
        field_group("Reload balance to:", &form.reload_to, form.focus == 1, &reload_error),
    ];
    if let (Ok(threshold), Ok(reload_to), true) = (&threshold, &reload_to, problem.is_empty()) {
        groups.push(para(
            &format!("Tops up to {} when your balance falls below {}", money(*reload_to, currency), money(*threshold, currency)),
            Style::default().fg(theme.success),
            inner,
        ));
    }
    groups.push(para(
        &format!(
            "By selecting Agree, you authorize Anthropic to automatically charge {} on a recurring basis whenever your balance reaches the threshold, per the Consumer Terms ({CONSUMER_TERMS}). Turn off any time here or at {SETTINGS_URL}.",
            card(&form.pm)
        ),
        dim,
        inner,
    ));
    let labels: Vec<&str> = form.buttons().iter().map(|(_, label)| *label).collect();
    let mut buttons = buttons_line(&labels, form.focus == 2, form.button, theme);
    let on_save = form.focus == 2 && form.buttons()[form.button].0 == "save";
    if !problem.is_empty() && threshold.is_ok() && reload_to.is_ok() && on_save {
        buttons.push(Span::raw("  "));
        buttons.push(Span::styled(format!("\u{b7} {problem}"), error_style));
    }
    groups.push(vec![Line::from(buttons)]);
    dialog(width, "Auto-reload", theme.suggestion, groups, None, theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn labels(choices: &[Choice]) -> Vec<&str> {
        choices.iter().map(|choice| choice.label.as_str()).collect()
    }

    #[test]
    fn limit_bar_colours_follow_each_theme() {
        assert_eq!(bar_colors("light"), (color(87, 105, 247), color(213, 218, 253)));
        assert_eq!(bar_colors("light-daltonized"), (color(51, 102, 255), color(204, 217, 255)));
        assert_eq!(bar_colors("light-ansi"), (Color::Blue, Color::Gray));
        assert_eq!(bar_colors("dark-ansi"), (Color::Yellow, Color::DarkGray));
        assert_eq!(bar_colors("dark"), (color(177, 185, 249), color(80, 83, 112)));
        assert_eq!(bar_colors("dark-daltonized"), (color(153, 204, 255), color(69, 92, 115)));
    }

    #[test]
    fn a_typed_amount_reads_as_minor_units() {
        assert_eq!(parse_amount("20"), Ok(2000));
        assert_eq!(parse_amount("20.5"), Ok(2050));
        assert_eq!(parse_amount("20.05"), Ok(2005));
        assert_eq!(parse_amount(" 12.50 "), Ok(1250));
        assert_eq!(parse_amount("10000"), Ok(1_000_000));
        assert_eq!(amount_text(5000), "50");
        assert_eq!(amount_text(5050), "50.50");
    }

    #[test]
    fn a_typed_amount_outside_its_range_is_named() {
        assert_eq!(parse_amount(""), Err("Enter an amount".into()));
        assert_eq!(parse_amount("0"), Err("Enter an amount".into()));
        assert_eq!(parse_amount("0.00"), Err("Enter an amount".into()));
        for text in ["abc", "1.234", "-5", "20.", "1,000", "1e3"] {
            assert_eq!(parse_amount(text), Err("Enter an amount like 20 or 20.50".into()), "{text}");
        }
        assert_eq!(parse_amount("10000.01"), Err("Enter an amount of 10000 or less".into()));
    }

    #[test]
    fn the_balance_choice_names_the_balance_and_auto_reload() {
        let balance = |enabled: bool| json!({ "amount": 2500, "auto_reload_settings": { "enabled": enabled } });
        let usage = json!({ "is_enabled": true });
        let off = enabled_choices(&usage, Some(&balance(false)), "USD");
        let all: Vec<&str> = off.iter().map(|(choice, _)| choice.label.as_str()).collect();
        assert_eq!(all[0], "$25.00 balance \u{b7} auto-reload off\n");
        assert_eq!(all[1..].to_vec(), vec!["Buy more", "Continue with usage credits", "Adjust monthly limit", "Manage on claude.ai"]);
        let actions: Vec<&str> = off.iter().map(|(_, action)| *action).collect();
        assert_eq!(actions, ["auto_reload", "buy", "continue", "adjust", "manage"]);
        let on = enabled_choices(&usage, Some(&balance(true)), "USD");
        assert_eq!(on[0].0.label, "$25.00 balance \u{b7} auto-reload on\n");
    }

    #[test]
    fn out_of_credits_leaves_no_continue_choice() {
        let choices = enabled_choices(&json!({ "is_enabled": false }), None, "USD");
        let all: Vec<&str> = choices.iter().map(|(choice, _)| choice.label.as_str()).collect();
        assert_eq!(all[0], "\u{2014} balance \u{b7} auto-reload off\n");
        assert_eq!(all[1..].to_vec(), vec!["Buy more", "Adjust monthly limit", "Manage on claude.ai"]);
    }

    #[test]
    fn presets_name_their_saving_before_the_custom_amount() {
        let mut ctx = Ctx::default();
        ctx.presets = vec![
            Bundle { id: "b25".into(), credit: 2500, price: 2500, local_credit: 2500, local_price: 2500 },
            Bundle { id: "b100".into(), credit: 10000, price: 9000, local_credit: 10000, local_price: 9000 },
        ];
        let choices = preset_choices(&ctx);
        assert_eq!(labels(&choices), ["$25", "$100", "Custom amount\u{2026}", "Cancel"]);
        assert_eq!(choices[0].description, None);
        assert_eq!(choices[1].description.as_deref(), Some("Save 10%"));
        assert!(choices.iter().all(|choice| !choice.disabled));
    }

    #[test]
    fn the_limit_form_moves_between_its_amount_and_buttons() {
        let mut form = LimitForm::new(Some(5000));
        assert_eq!((form.field.value.as_str(), form.focus, form.button), ("50", 0, 0));
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Tab)), Act::Stay));
        assert_eq!((form.focus, form.button), (1, 0));
        for expected in [1, 2, 2] {
            assert!(matches!(limit_key(&mut form, &press(KeyCode::Right)), Act::Stay));
            assert_eq!(form.button, expected);
        }
        for expected in [1, 0, 0] {
            assert!(matches!(limit_key(&mut form, &press(KeyCode::Left)), Act::Stay));
            assert_eq!(form.button, expected);
        }
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Tab)), Act::Stay));
        assert_eq!((form.focus, form.button), (0, 0));
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Tab)), Act::Stay));
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Enter)), Act::Limit(Some(5000))));
    }

    #[test]
    fn the_unlimited_button_drops_the_amount() {
        let mut form = LimitForm::new(Some(5000));
        form.focus = 1;
        for _ in 0..2 {
            limit_key(&mut form, &press(KeyCode::Right));
        }
        assert_eq!(form.button, 2);
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Left)), Act::Stay));
        assert_eq!(form.button, 1);
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Enter)), Act::Limit(None)));
    }

    #[test]
    fn a_limit_above_the_threshold_asks_for_yes() {
        let mut form = LimitForm::new(None);
        form.field.clear();
        for ch in "2000".chars() {
            form.field.key(&press(KeyCode::Char(ch)));
        }
        assert_eq!(form.field.value, "2000");
        limit_key(&mut form, &press(KeyCode::Enter));
        assert_eq!(form.focus, 1);
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Enter)), Act::Stay));
        let confirm = form.confirm.as_mut().expect("a yes row");
        assert_eq!((confirm.question, confirm.amount), ("Set your monthly spend limit to", 200_000));
        for ch in "yes".chars() {
            confirm.key(&press(KeyCode::Char(ch)));
        }
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Enter)), Act::Limit(Some(200_000))));
    }

    #[test]
    fn escape_leaves_the_yes_row_before_the_form() {
        let mut form = LimitForm::new(Some(5000));
        form.confirm = Some(TypeYes::new("Set your monthly spend limit to", 200_000));
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Esc)), Act::Stay));
        assert!(form.confirm.is_none());
        assert!(matches!(limit_key(&mut form, &press(KeyCode::Esc)), Act::Reload));
    }

    #[test]
    fn the_select_list_wraps_focus_and_takes_digits() {
        let choices = vec![Choice::new("a"), Choice::new("b"), Choice::new("c")];
        let mut focus = 0;
        assert!(matches!(select_key(&press(KeyCode::Down), &mut focus, &choices, true), Pick::Nothing));
        assert_eq!(focus, 1);
        assert!(matches!(select_key(&press(KeyCode::Up), &mut focus, &choices, true), Pick::Nothing));
        assert_eq!(focus, 0);
        assert!(matches!(select_key(&press(KeyCode::Up), &mut focus, &choices, true), Pick::Nothing));
        assert_eq!(focus, 2);
        assert!(matches!(select_key(&press(KeyCode::Char('2')), &mut focus, &choices, true), Pick::Chosen(1)));
        assert!(matches!(select_key(&press(KeyCode::Enter), &mut focus, &choices, true), Pick::Chosen(2)));
        assert!(matches!(select_key(&press(KeyCode::Esc), &mut focus, &choices, true), Pick::Cancel));
        let mut past = 5;
        assert!(matches!(select_key(&press(KeyCode::Down), &mut past, &choices, true), Pick::Nothing));
        assert_eq!(past, 0);
        let mut digits = 0;
        assert!(matches!(select_key(&press(KeyCode::Char('9')), &mut digits, &choices, true), Pick::Nothing));
        let disabled = vec![Choice { label: "x".into(), description: None, disabled: true }];
        let mut only = 0;
        assert!(matches!(select_key(&press(KeyCode::Enter), &mut only, &disabled, true), Pick::Nothing));
        assert!(matches!(select_key(&press(KeyCode::Char('1')), &mut only, &disabled, true), Pick::Nothing));
    }

    #[test]
    fn the_buttons_row_marks_the_focused_one() {
        let theme = Theme::default();
        let row = ["Set limit", "Set to unlimited", "Cancel"];
        let idle: Vec<String> = buttons_line(&row, false, 1, &theme).iter().map(|span| span.content.to_string()).collect();
        assert_eq!(idle, ["  ", "  Set limit", "  ", "  Set to unlimited", "  ", "  Cancel"]);
        let focused = buttons_line(&row, true, 1, &theme);
        assert_eq!(&*focused[3].content, "\u{276f} Set to unlimited");
        assert_eq!(focused[3].style.fg, Some(theme.suggestion));
        assert_eq!(focused[1].style.fg, None);
    }

    #[test]
    fn the_input_box_colours_its_border_alone() {
        let border = Color::Indexed(153);
        let lines = input_box(vec![Span::raw("$5")], border, 20);
        let width: usize = lines[1].spans.iter().map(|span| span.content.width()).sum();
        assert_eq!(width, 22, "the box and its two-column indent fill the row");
        let edge = Some(border);
        assert_eq!(lines[0].spans[1].style.fg, edge);
        assert_eq!(lines[2].spans[1].style.fg, edge);
        let middle = &lines[1].spans;
        assert_eq!((&*middle[1].content, middle[1].style.fg), ("\u{2502}", edge));
        assert_eq!((&*middle[2].content, middle[2].style.fg), (" ", None));
        assert_eq!(middle[middle.len() - 2].style.fg, None);
        let last = middle.last().expect("a closing edge");
        assert_eq!((&*last.content, last.style.fg), ("\u{2502}", edge));
    }

    #[test]
    fn the_card_line_reads_the_payment_method() {
        assert_eq!(card(&json!({ "type": "card", "brand": "visa", "last4": "4242" })), "visa \u{b7}\u{b7}\u{b7}\u{b7}4242");
        assert_eq!(card(&json!({ "brand": "mastercard", "last4": "4444" })), "mastercard \u{b7}\u{b7}\u{b7}\u{b7}4444");
        assert_eq!(card(&json!({ "error": { "message": "nope" } })), " \u{b7}\u{b7}\u{b7}\u{b7}");
    }

    #[test]
    fn the_reload_form_names_the_gap_between_its_two_amounts() {
        let form = ReloadForm::new(None, json!({}));
        assert_eq!((form.threshold.value.as_str(), form.reload_to.value.as_str()), ("5", "15"));
        assert_eq!(form.problem("USD"), "");
        let mut close = ReloadForm::new(None, json!({}));
        close.reload_to = Field::new("8");
        assert_eq!(close.problem("USD"), "Reload must be at least $10 above threshold");
        let saved_at = json!({ "threshold_in_minor_units": 2000, "reload_to_in_minor_units": 1000 });
        let below = ReloadForm::new(Some(&saved_at), json!({}));
        assert_eq!(below.problem("USD"), "Reload-to must be above threshold");
        let saved = ReloadForm::new(Some(&json!({ "enabled": true })), json!({}));
        assert!(saved.on);
        assert_eq!(saved.buttons()[0].1, "Agree and save");
        assert_eq!(ReloadForm::new(None, json!({})).buttons()[0].1, "Agree and turn on");
    }
}
