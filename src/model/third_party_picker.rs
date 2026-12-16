//! The `/model` lineup on Bedrock, Vertex, Foundry and Mantle: each family's
//! newest version, the older versions the provider still serves, and, for a
//! family pinned with `ANTHROPIC_DEFAULT_<FAMILY>_MODEL`, the pinned row. On
//! Bedrock and Vertex a pinned family also lists the versions older than the
//! pinned one.

use super::PickerRow;
use crate::model_catalog;

/// What the lineup reads from the session.
pub(super) struct Lineup<'a> {
    /// `bedrock`, `vertex`, `foundry` or `mantle`.
    pub provider: &'a str,
    /// Whether the provider serves a catalog key, or `modelOverrides` maps it.
    pub serves: &'a dyn Fn(&str) -> bool,
    /// The pinned `ANTHROPIC_DEFAULT_<FAMILY>_MODEL` value, trimmed and non-empty.
    pub pinned: &'a dyn Fn(&str) -> Option<String>,
    /// The custom row for a pinned family.
    pub custom: &'a dyn Fn(&str) -> PickerRow,
    /// The model the `haiku` alias runs here.
    pub haiku_alias: &'a str,
    pub region: Option<&'a str>,
    /// Whether `[1m]` rows are offered (`CLAUDE_CODE_DISABLE_1M_CONTEXT` unset).
    pub one_m: bool,
}

impl Lineup<'_> {
    /// Sonnet, Opus and Haiku rows in the order the picker lists them. Fable
    /// and the Default row are placed by the caller.
    pub(super) fn rows(&self) -> Vec<PickerRow> {
        let mut rows = Vec::new();
        for family in ["sonnet", "opus", "haiku"] {
            rows.extend(self.family_rows(family));
        }
        rows
    }

    fn family_rows(&self, family: &str) -> Vec<PickerRow> {
        let Some(pinned) = (self.pinned)(family) else {
            return self.versions(family).into_iter().map(|(_, row)| row).collect();
        };
        let mut rows = vec![(self.custom)(family)];
        if !matches!(self.provider, "bedrock" | "vertex")
            || self.region.is_some_and(|region| super::provider_warnings::mismatched(&pinned, region))
        {
            return rows;
        }
        if let Some(key) = model_catalog::key_for_spelling(&pinned).filter(|key| model_catalog::tier_of(key) == Some(family)) {
            let older = model_catalog::older_in_tier(key, family, false);
            let tagged = pinned.to_ascii_lowercase().ends_with("[1m]");
            for (version, row) in self.versions(family) {
                // Opus 4.1 precedes the version ladder. A context variant of
                // the pin is still a distinct choice, even at the same version.
                if version != "opus41" && (older.contains(&version) || version == key && tagged != row.value.ends_with("[1m]")) {
                    rows.push(row);
                }
            }
        }
        rows
    }

    /// Every version row of a family the provider serves, tagged with its catalog key.
    fn versions(&self, family: &str) -> Vec<(&'static str, PickerRow)> {
        let serves = |key: &str| (self.serves)(key);
        let mut rows = Vec::new();
        match family {
            "sonnet" => {
                if let Some(latest) = latest(family).filter(|entry| serves(entry.key)) {
                    rows.push((latest.key, newest_row(family, latest)));
                }
                if serves("sonnet5") {
                    rows.push(("sonnet5", row("claude-sonnet-5", "Sonnet 5", "Sonnet 5 \u{b7} Previous Sonnet version".into())));
                }
                if serves("sonnet46") {
                    rows.push(("sonnet46", row("claude-sonnet-4-6", "Sonnet 4.6", "Sonnet 4.6 \u{b7} Legacy".into())));
                    if self.one_m {
                        let desc = format!("Sonnet 4.6 for long sessions{}", super::price_suffix("claude-sonnet-4-6"));
                        rows.push(("sonnet46", row("claude-sonnet-4-6[1m]", "Sonnet 4.6 (1M context)", desc)));
                    }
                }
            }
            "opus" => {
                if serves("opus41") {
                    rows.push(("opus41", row("claude-opus-4-1", "Opus 4.1", "Opus 4.1 \u{b7} Legacy".into())));
                }
                if let Some(latest) = latest(family).filter(|entry| serves(entry.key)) {
                    rows.push((latest.key, newest_row(family, latest)));
                    if self.one_m && super::access::takes_1m_suffix(latest.id) {
                        let display = super::display(latest.id).unwrap_or_default();
                        let desc = format!("{display} for long sessions{}", super::price_suffix(latest.id));
                        rows.push((latest.key, row(format!("{}[1m]", latest.id), "Opus (1M context)", desc)));
                    }
                }
                for (key, id, label, desc) in [
                    ("opus5", "claude-opus-5", "Opus 5", "Opus 5 \u{b7} Previous Opus version"),
                    ("opus48", "claude-opus-4-8", "Opus 4.8", "Opus 4.8 \u{b7} Legacy"),
                    ("opus47", "claude-opus-4-7", "Opus 4.7", "Opus 4.7 \u{b7} Legacy"),
                    ("opus46", "claude-opus-4-6", "Opus 4.6", "Opus 4.6 \u{b7} Legacy"),
                ] {
                    if serves(key) {
                        rows.push((key, row(id, label, desc.into())));
                    }
                }
                if serves("opus46") && self.one_m {
                    let desc = format!("Opus 4.6 for long sessions{}", super::price_suffix("claude-opus-4-6"));
                    rows.push(("opus46", row("claude-opus-4-6[1m]", "Opus 4.6 (1M context)", desc)));
                }
            }
            "haiku" => match latest(family).filter(|entry| serves(entry.key)) {
                Some(latest) => {
                    let mut newest = newest_row(family, latest);
                    if self.haiku_alias != latest.id {
                        newest.label = latest.display_name.into();
                    }
                    rows.push((latest.key, newest));
                    if serves("haiku45") {
                        let desc = format!("Haiku 4.5 \u{b7} {}{}", super::slogan("haiku"), super::price_suffix("claude-haiku-4-5"));
                        let alias = self.haiku_alias == "claude-haiku-4-5" && (self.pinned)("haiku").is_none();
                        let (value, label) = if alias { ("haiku", "Haiku") } else { ("claude-haiku-4-5", "Haiku 4.5") };
                        rows.push(("haiku45", row(value, label, desc)));
                    }
                }
                None if serves("haiku45") || serves("haiku35") => {
                    let shown = super::display(self.haiku_alias).unwrap_or_else(|| "Haiku".into());
                    let desc = format!("{shown} \u{b7} {}{}", super::slogan("haiku"), super::price_suffix(self.haiku_alias));
                    let key = model_catalog::key_for(self.haiku_alias).unwrap_or("haiku45");
                    rows.push((key, row("haiku", "Haiku", desc)));
                }
                None => {}
            },
            _ => {}
        }
        rows
    }
}

fn latest(family: &str) -> Option<&'static model_catalog::Entry> {
    let (_, id) = model_catalog::LATEST_PER_FAMILY.iter().find(|(name, _)| *name == family)?;
    model_catalog::by_id(id)
}

fn newest_row(family: &str, entry: &model_catalog::Entry) -> PickerRow {
    let desc = format!("{} \u{b7} {}{}", entry.display_name, super::slogan(family), super::price_suffix(entry.id));
    row(entry.id, super::family_label(family), desc)
}

fn row(value: impl Into<String>, label: &str, desc: String) -> PickerRow {
    PickerRow { value: value.into(), label: label.into(), desc, disabled: false, overflow: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lineup_rows(provider: &str, served: &[&str], pins: &[(&str, &str)], one_m: bool) -> Vec<(String, String, String)> {
        let serves = |key: &str| served.contains(&key);
        let pinned = |family: &str| pins.iter().find(|(name, _)| *name == family).map(|(_, value)| value.to_string());
        let custom = |family: &str| row(family, "Custom", format!("Custom {family} model"));
        let lineup = Lineup { provider, serves: &serves, pinned: &pinned, custom: &custom, haiku_alias: "claude-haiku-4-5", region: None, one_m };
        lineup.rows().into_iter().map(|row| (row.value, row.label, row.desc)).collect()
    }

    fn values(rows: &[(String, String, String)]) -> Vec<&str> {
        rows.iter().map(|(value, _, _)| value.as_str()).collect()
    }

    const BEDROCK: [&str; 13] =
        ["sonnet55", "sonnet5", "sonnet46", "opus41", "opus55", "opus5", "opus48", "opus47", "opus46", "haiku55", "haiku45", "haiku35", "fable52"];

    #[test]
    fn an_unpinned_bedrock_lineup_lists_every_served_version_with_haiku_5_5_ahead_of_haiku_4_5() {
        let rows = lineup_rows("bedrock", &BEDROCK, &[], true);
        assert_eq!(
            values(&rows),
            [
                "claude-sonnet-5-5",
                "claude-sonnet-5",
                "claude-sonnet-4-6",
                "claude-sonnet-4-6[1m]",
                "claude-opus-4-1",
                "claude-opus-5-5",
                "claude-opus-5",
                "claude-opus-4-8",
                "claude-opus-4-7",
                "claude-opus-4-6",
                "claude-opus-4-6[1m]",
                "claude-haiku-5-5",
                "haiku",
            ]
        );
        let haiku = &rows[11];
        assert_eq!((haiku.1.as_str(), haiku.2.starts_with("Haiku 5.5 \u{b7} Fastest for quick answers")), ("Haiku 5.5", true));
        assert!(rows[12].2.starts_with("Haiku 4.5 \u{b7} Fastest for quick answers"), "{rows:?}");
        assert_eq!(rows[2].2, "Sonnet 4.6 \u{b7} Legacy");
        assert_eq!(rows[6].2, "Opus 5 \u{b7} Previous Opus version");
    }

    #[test]
    fn without_haiku_5_5_the_haiku_alias_row_names_the_model_it_runs() {
        let rows = lineup_rows("foundry", &["sonnet55", "opus55", "haiku45"], &[], false);
        assert_eq!(values(&rows), ["claude-sonnet-5-5", "claude-opus-5-5", "haiku"]);
        assert!(rows[2].2.starts_with("Haiku 4.5 \u{b7} Fastest for quick answers"), "{rows:?}");
        assert!(lineup_rows("vertex", &["sonnet55"], &[], true).iter().all(|(value, _, _)| !value.contains("haiku")));
    }

    #[test]
    fn turning_off_1m_drops_only_the_1m_rows() {
        let rows = lineup_rows("vertex", &BEDROCK, &[], false);
        assert!(values(&rows).iter().all(|value| !value.ends_with("[1m]")), "{rows:?}");
        assert_eq!(rows.len(), 11);
    }

    #[test]
    fn a_pin_on_bedrock_or_vertex_also_lists_the_older_versions_the_provider_serves() {
        let pins = [("opus", "eu.anthropic.claude-opus-4-8"), ("sonnet", "claude-sonnet-5@20991231"), ("haiku", "us.anthropic.claude-haiku-5-5")];
        for provider in ["bedrock", "vertex"] {
            let rows = lineup_rows(provider, &BEDROCK, &pins, true);
            assert_eq!(
                values(&rows),
                [
                    "sonnet",
                    "claude-sonnet-4-6",
                    "claude-sonnet-4-6[1m]",
                    "opus",
                    "claude-opus-4-7",
                    "claude-opus-4-6",
                    "claude-opus-4-6[1m]",
                    "haiku",
                    "claude-haiku-4-5",
                ],
                "{provider}"
            );
        }
    }

    #[test]
    fn a_pin_keeps_the_other_context_window_without_repeating_the_pinned_row() {
        let rows = lineup_rows("vertex", &["sonnet46", "opus46", "opus41"], &[("sonnet", "claude-sonnet-4-6[1m]"), ("opus", "claude-opus-4-6")], true);
        assert_eq!(values(&rows), ["sonnet", "claude-sonnet-4-6", "opus", "claude-opus-4-6[1m]"]);
    }

    #[test]
    fn a_pin_lists_no_older_version_that_the_provider_does_not_serve() {
        let rows = lineup_rows("bedrock", &["opus55", "opus46"], &[("opus", "us.anthropic.claude-opus-5-5-v1:0")], false);
        assert_eq!(values(&rows), ["opus", "claude-opus-4-6"]);
    }

    #[test]
    fn a_pin_on_foundry_or_mantle_or_to_an_unknown_model_lists_only_the_pinned_row() {
        let pins = [("opus", "claude-opus-4-8")];
        assert_eq!(values(&lineup_rows("foundry", &BEDROCK, &pins, true))[4..6], ["opus", "claude-haiku-5-5"]);
        let unknown = lineup_rows("bedrock", &BEDROCK, &[("opus", "arn:aws:bedrock:us-east-1:1:application-inference-profile/abc")], true);
        assert_eq!(values(&unknown)[4..6], ["opus", "claude-haiku-5-5"]);
        let other_family = lineup_rows("vertex", &BEDROCK, &[("haiku", "claude-sonnet-5")], true);
        assert_eq!(values(&other_family).last(), Some(&"haiku"));
    }
}
