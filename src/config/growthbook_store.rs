use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const NEVER_PERSISTED: [&str; 126] = [
    "tengu_steady_bittern",
    "tengu_enumerated_locket",
    "tengu_twinkly_clover",
    "tengu_vivid_alpaca",
    "tengu_wondrous_tulip",
    "tengu_brisk_kiwi",
    "tengu_lovely_hollerith",
    "tengu_fuzzy_crayon",
    "tengu_candid_juniper",
    "tengu_hollow_curlew",
    "tengu_humming_sphinx",
    "tengu_sunny_boot",
    "tengu_toasty_turtle",
    "tengu_nifty_peach",
    "tengu_cuddly_perlis",
    "tengu_sorted_metcalfe",
    "tengu_piped_popcorn",
    "tengu_cozy_axolotl",
    "tengu_immutable_pinwheel",
    "tengu_quizzical_whale",
    "tengu_hashed_phoenix",
    "tengu_smooth_candy",
    "tengu_ethereal_ripple",
    "tengu_mossy_starlight",
    "tengu_iterative_lightning",
    "tengu_kind_lampson",
    "tengu_soft_clock",
    "tengu_wobbly_orbit",
    "tengu_modular_marble",
    "tengu_sunny_perlis",
    "tengu_snug_hippo",
    "tengu_fizzy_adleman",
    "tengu_velvety_melody",
    "tengu_joyful_willow",
    "tengu_lucky_crane",
    "tengu_paper_heron",
    "tengu_virtual_quiche",
    "tengu_valiant_teapot",
    "tengu_indexed_salamander",
    "tengu_gleaming_spring",
    "tengu_partitioned_brook",
    "tengu_wobbly_sundae",
    "tengu_linked_shore",
    "tengu_elegant_mist",
    "tengu_cheeky_toucan",
    "tengu_tender_starfish",
    "tengu_buzzing_kahn",
    "tengu_level_plover",
    "tengu_proud_book",
    "tengu_valiant_sundae",
    "tengu_whimsical_crayon",
    "tengu_peppy_finch",
    "tengu_dreamy_scone",
    "tengu_keen_sparrow",
    "tengu_composed_flask",
    "tengu_snug_quill",
    "tengu_mellow_rainbow",
    "tengu_sprightly_anchor",
    "tengu_wobbly_journal",
    "tengu_steady_canyon",
    "tengu_unhurried_teapot",
    "tengu_mellow_heron",
    "tengu_calm_pixel",
    "tengu_quiet_origami",
    "tengu_crinkled_scarecrow",
    "tengu_honest_magpie",
    "tengu_validated_seal",
    "tengu_soft_parrot",
    "tengu_sleepy_haybale",
    "tengu_elegant_harp",
    "tengu_agile_sketch",
    "tengu_mighty_flask",
    "tengu_lovely_rivest",
    "tengu_squishy_ullman",
    "tengu_snappy_meteor",
    "tengu_happy_axolotl",
    "tengu_wise_brook",
    "tengu_structured_spring",
    "tengu_fallow_lantern",
    "tengu_jazzy_lagoon",
    "tengu_moonlit_wreath",
    "tengu_crispy_rose",
    "tengu_mellow_hollerith",
    "tengu_peppy_crescent",
    "tengu_breezy_cupcake",
    "tengu_starry_waffle",
    "tengu_magical_treehouse",
    "tengu_shiny_painting",
    "tengu_frolicking_popcorn",
    "tengu_starry_wall",
    "tengu_groovy_ember",
    "tengu_composed_plum",
    "tengu_witty_kay",
    "tengu_hashed_pearl",
    "tengu_lazy_pearl",
    "tengu_synchronous_waffle",
    "tengu_vivid_tarjan",
    "tengu_jaunty_salamander",
    "tengu_declarative_frog",
    "tengu_sharded_muffin",
    "tengu_golden_wolf",
    "tengu_kind_dewdrop",
    "tengu_valiant_reef",
    "tengu_structured_fountain",
    "tengu_thistle_orrery",
    "tengu_lexical_dragonfly",
    "tengu_proud_pearl",
    "tengu_patient_walnut",
    "tengu_steady_quail",
    "tengu_piped_planet",
    "tengu_rustling_juggling_acorn",
    "tengu_elegant_milner",
    "tengu_snug_wall",
    "tengu_foamy_pelican",
    "tengu_ashen_plover",
    "tengu_curried_trinket",
    "tengu_mossy_squid",
    "tengu_vivid_hippo",
    "tengu_plaid_kettle",
    "tengu_mellow_kestrel",
    "tengu_peaceful_origami",
    "tengu_parallel_sunrise",
    "tengu_fuzzy_corbato",
    "tengu_deep_pixel",
    "tengu_sorted_bunny",
    "tengu_toasty_teacup",
];

pub(super) fn never_persisted(name: &str) -> bool {
    NEVER_PERSISTED.contains(&name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Payload,
    Override,
    Disk,
    Fallback,
    Disabled,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Read {
    pub value: Option<Value>,
    pub source: Source,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadOpts {
    pub own_answer_only: bool,
    pub ignores_copy_saved_without_plan: bool,
}

pub(crate) fn kill_switch_bool(read: &Read, safe: bool, default_host: bool) -> bool {
    let served = read.value.as_ref().map(|value| value == &Value::Bool(!safe)).unwrap_or(false);
    if served && read.source == Source::Payload && default_host { !safe } else { safe }
}

pub(crate) fn kill_switch_one_of<'a>(read: &Read, safe: &'a str, others: &[&'a str], default_host: bool) -> &'a str {
    let served = read.value.as_ref().and_then(Value::as_str).and_then(|value| others.iter().copied().find(|other| *other == value));
    match served {
        Some(value) if read.source == Source::Payload && default_host => value,
        _ => safe,
    }
}

pub(super) fn saved_flags(root: &Value) -> Option<&Value> {
    ["cachedGrowthBookFeatures", "cachedFeatureFlags"].iter().find_map(|key| root.get(key).filter(|value| !value.is_null()))
}

fn saved_at(root: &Value) -> Option<&Value> {
    let key = if root.get("cachedGrowthBookFeatures").is_some_and(|value| !value.is_null()) {
        "cachedGrowthBookFeaturesAt"
    } else {
        "cachedFeatureFlagsAt"
    };
    root.get(key)
}

pub(super) fn saved_without_plan(root: &Value) -> bool {
    root.get("cachedFeatureFlagsWithoutPlanAt").is_some_and(|stamp| Some(stamp) == saved_at(root))
}

pub(super) fn disk_read(root: &Value, name: &str, opts: ReadOpts, enabled: bool, has_plan: bool) -> Read {
    let fallback = Read { value: None, source: Source::Fallback };
    if never_persisted(name) || (opts.own_answer_only && enabled) {
        return fallback;
    }
    let Some(saved) = saved_flags(root).and_then(|flags| flags.get(name)) else {
        return fallback;
    };
    if opts.ignores_copy_saved_without_plan && saved_without_plan(root) && enabled && has_plan {
        return fallback;
    }
    Read { value: Some(saved.clone()).filter(|value| !value.is_null()), source: Source::Disk }
}

pub(super) struct SavedPayload {
    pub flags: Map<String, Value>,
    pub experiment_features: Vec<String>,
    pub experiment_data: Map<String, Value>,
}

pub(super) fn payload_as_saved(values: &Map<String, Value>, experiments: &Map<String, Value>) -> SavedPayload {
    let flags: Map<String, Value> = values.iter().filter(|(name, _)| !never_persisted(name)).map(|(name, value)| (name.clone(), value.clone())).collect();
    let experiment_data: Map<String, Value> =
        experiments.iter().filter(|(name, _)| !never_persisted(name)).map(|(name, record)| (name.clone(), record.clone())).collect();
    let mut experiment_features: Vec<String> = experiment_data.keys().cloned().collect();
    experiment_features.sort();
    SavedPayload { flags, experiment_features, experiment_data }
}

impl SavedPayload {
    pub(super) fn already_saved(&self, root: &Value, sent_plan: bool) -> bool {
        if sent_plan && saved_without_plan(root) {
            return false;
        }
        let flags = Value::Object(self.flags.clone());
        root.get("cachedFeatureFlags") == Some(&flags)
            && root.get("cachedExperimentFeatures") == Some(&serde_json::json!(self.experiment_features))
            && root.get("cachedExperimentData") == Some(&Value::Object(self.experiment_data.clone()))
            && saved_flags(root) == Some(&flags)
    }

    pub(super) fn write_into(&self, root: &mut Map<String, Value>, sent_plan: bool, now_ms: i64) {
        let keeps_old_pair = root.get("cachedGrowthBookFeatures").is_some_and(|value| !value.is_null())
            || root.get("cachedGrowthBookFeaturesAt").is_some_and(|value| !value.is_null())
            || root.get("cachedFeatureFlagsAt").is_none_or(Value::is_null);
        let flags = Value::Object(self.flags.clone());
        root.insert("cachedFeatureFlags".into(), flags.clone());
        root.insert("cachedExperimentFeatures".into(), serde_json::json!(self.experiment_features));
        root.insert("cachedExperimentData".into(), Value::Object(self.experiment_data.clone()));
        root.insert("cachedFeatureFlagsAt".into(), serde_json::json!(now_ms));
        if sent_plan {
            root.remove("cachedFeatureFlagsWithoutPlanAt");
        } else {
            root.insert("cachedFeatureFlagsWithoutPlanAt".into(), serde_json::json!(now_ms));
        }
        if keeps_old_pair {
            root.insert("cachedGrowthBookFeatures".into(), flags);
            root.insert("cachedGrowthBookFeaturesAt".into(), serde_json::json!(now_ms));
        }
    }
}

pub(super) fn saves_what_it_fetched(created_before_trust: bool) -> bool {
    !created_before_trust
}

pub(super) struct Cadence {
    pub interval_ms: u64,
    pub flagged: bool,
}

pub(super) const REFRESH_MINUTES: f64 = 360.0;

pub(super) fn refresh_cadence(flag: Option<&Value>, random: f64) -> Cadence {
    let Some(flag) = flag.filter(|value| !value.is_null()) else {
        return Cadence { interval_ms: (REFRESH_MINUTES * 60_000.0) as u64, flagged: false };
    };
    let number = match flag {
        Value::String(text) => Some(js_number(text)),
        Value::Number(number) => number.as_f64(),
        _ => None,
    };
    let minutes = match number {
        Some(minutes) if minutes.is_finite() && minutes > 0.0 => minutes.clamp(5.0, REFRESH_MINUTES),
        _ => REFRESH_MINUTES,
    };
    let jittered = (minutes * (0.9 + random * 0.2)).min(REFRESH_MINUTES);
    Cadence { interval_ms: (jittered * 60_000.0).round() as u64, flagged: true }
}

fn js_number(text: &str) -> f64 {
    let text = text.trim();
    if text.is_empty() {
        return 0.0;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

fn pins() -> &'static Mutex<HashMap<String, Option<Value>>> {
    static PINS: OnceLock<Mutex<HashMap<String, Option<Value>>>> = OnceLock::new();
    PINS.get_or_init(Default::default)
}

pub(super) fn pinned(name: &str, read: impl FnOnce() -> Option<Value>) -> Option<Value> {
    let mut pins = pins().lock().unwrap_or_else(|error| error.into_inner());
    pins.entry(name.to_string()).or_insert_with(read).clone()
}

pub(super) fn peek_pinned(name: &str, read: impl FnOnce() -> Option<Value>) -> Option<Value> {
    match pins().lock().unwrap_or_else(|error| error.into_inner()).get(name) {
        Some(pinned) => pinned.clone(),
        None => read(),
    }
}

pub(super) fn experiment_record(entry: &Map<String, Value>, value: &Value) -> Option<Value> {
    if entry.get("source").and_then(Value::as_str) != Some("experiment") {
        return None;
    }
    let key = entry.get("experiment")?.get("key")?.as_str()?;
    let variation = entry.get("experimentResult")?.get("variationId").filter(|variation| variation.is_number())?;
    Some(json!({"experimentId": key, "variationId": variation, "value": value}))
}

#[cfg(test)]
mod experiment_tests {
    use super::*;

    fn entry_of(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn an_integer_variation_is_saved_as_an_integer() {
        let record = experiment_record(
            &entry_of(&json!({"source": "experiment", "experiment": {"key": "exp-1"}, "experimentResult": {"variationId": 2}})),
            &json!("b"),
        )
        .unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), r#"{"experimentId":"exp-1","variationId":2,"value":"b"}"#);
    }

    #[test]
    fn entries_without_a_string_key_or_numeric_variation_have_no_record() {
        let value = json!(true);
        for entry in [
            json!({"source": "force", "experiment": {"key": "k"}, "experimentResult": {"variationId": 1}}),
            json!({"source": "experiment", "experiment": {"key": 3}, "experimentResult": {"variationId": 1}}),
            json!({"source": "experiment", "experiment": {"key": "k"}, "experimentResult": {"variationId": "1"}}),
            json!({"source": "experiment", "experiment": {"key": "k"}}),
        ] {
            assert!(experiment_record(&entry_of(&entry), &value).is_none(), "{entry}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(value: Value) -> Read {
        Read { value: Some(value), source: Source::Payload }
    }

    fn from(source: Source, value: Option<Value>) -> Read {
        Read { value, source }
    }

    #[test]
    fn never_persisted_is_the_bundles_126_keys() {
        let unique: std::collections::HashSet<_> = NEVER_PERSISTED.iter().collect();
        assert_eq!(unique.len(), 126);
        assert!(never_persisted("tengu_steady_bittern"));
        for stale in [
            "tengu_steadfast_wren",
            "tengu_cobalt_plinth_orpine",
            "tengu_valiant_lantern",
            "tengu_splendid_lynx",
            "tengu_tender_mitten",
            "tengu_wondrous_haven",
            "tengu_goofy_hare",
            "tengu_zippy_harbor",
        ] {
            assert!(!never_persisted(stale), "{stale}");
        }
        assert!(!never_persisted("tengu_swift_sunset"));
    }

    #[test]
    fn kill_switch_flips_only_for_a_fresh_default_host_payload() {
        assert!(!kill_switch_bool(&payload(json!(false)), true, true));
        assert!(kill_switch_bool(&from(Source::Disk, Some(json!(false))), true, true));
        assert!(kill_switch_bool(&payload(json!(false)), true, false));
        assert!(kill_switch_bool(&from(Source::Fallback, None), true, true));
        assert!(kill_switch_bool(&payload(json!("off")), true, true));
        assert!(kill_switch_bool(&payload(json!(true)), true, true));
        assert!(kill_switch_bool(&payload(json!(true)), false, true));
        assert!(!kill_switch_bool(&from(Source::Disk, Some(json!(true))), false, true));
        assert!(!kill_switch_bool(&payload(json!(true)), false, false));
        assert!(!kill_switch_bool(&payload(json!(null)), false, true));
        assert!(!kill_switch_bool(&from(Source::Override, Some(json!(true))), false, true));
    }

    #[test]
    fn safe_one_of_takes_a_listed_value_from_a_fresh_payload_only() {
        let others = ["direct", "all", "direct_and_handoffs", "all_and_handoffs"];
        assert_eq!(kill_switch_one_of(&payload(json!("all")), "off", &others, true), "all");
        assert_eq!(kill_switch_one_of(&payload(json!("everything")), "off", &others, true), "off");
        assert_eq!(kill_switch_one_of(&payload(json!(7)), "off", &others, true), "off");
        assert_eq!(kill_switch_one_of(&from(Source::Disk, Some(json!("all"))), "off", &others, true), "off");
        assert_eq!(kill_switch_one_of(&payload(json!("all")), "off", &others, false), "off");
        assert_eq!(kill_switch_one_of(&from(Source::Fallback, None), "off", &others, true), "off");
    }

    #[test]
    fn the_disk_copy_reads_the_old_key_first_then_the_new_one() {
        let both = json!({"cachedGrowthBookFeatures": {"a": 1}, "cachedFeatureFlags": {"a": 2}});
        assert_eq!(saved_flags(&both), Some(&json!({"a": 1})));
        let new_only = json!({"cachedFeatureFlags": {"a": 2}});
        assert_eq!(saved_flags(&new_only), Some(&json!({"a": 2})));
        let null_old = json!({"cachedGrowthBookFeatures": null, "cachedFeatureFlags": {"a": 2}});
        assert_eq!(saved_flags(&null_old), Some(&json!({"a": 2})));
        assert_eq!(saved_flags(&json!({})), None);
    }

    #[test]
    fn disk_reads_skip_keys_the_reference_never_saves() {
        let root = json!({"cachedFeatureFlags": {"tengu_steady_bittern": true, "tengu_swift_sunset": true, "tengu_nil": null}});
        let read = |name: &str, opts: ReadOpts| disk_read(&root, name, opts, true, false);
        assert_eq!(read("tengu_swift_sunset", ReadOpts::default()), from(Source::Disk, Some(json!(true))));
        assert_eq!(read("tengu_steady_bittern", ReadOpts::default()), from(Source::Fallback, None));
        assert_eq!(read("tengu_absent", ReadOpts::default()), from(Source::Fallback, None));
        assert_eq!(read("tengu_nil", ReadOpts::default()), from(Source::Disk, None));
        let own = ReadOpts { own_answer_only: true, ..Default::default() };
        assert_eq!(read("tengu_swift_sunset", own), from(Source::Fallback, None));
        assert_eq!(disk_read(&root, "tengu_swift_sunset", own, false, false), from(Source::Disk, Some(json!(true))));
    }

    #[test]
    fn a_copy_saved_without_a_plan_is_skipped_once_the_session_has_one() {
        let root = json!({
            "cachedFeatureFlags": {"k": true},
            "cachedFeatureFlagsAt": 5,
            "cachedFeatureFlagsWithoutPlanAt": 5,
        });
        assert!(saved_without_plan(&root));
        let opts = ReadOpts { ignores_copy_saved_without_plan: true, ..Default::default() };
        assert_eq!(disk_read(&root, "k", opts, true, true), from(Source::Fallback, None));
        assert_eq!(disk_read(&root, "k", opts, true, false), from(Source::Disk, Some(json!(true))));
        assert_eq!(disk_read(&root, "k", ReadOpts::default(), true, true), from(Source::Disk, Some(json!(true))));
        let newer = json!({"cachedFeatureFlags": {"k": true}, "cachedFeatureFlagsAt": 9, "cachedFeatureFlagsWithoutPlanAt": 5});
        assert!(!saved_without_plan(&newer));
        let old_pair = json!({
            "cachedGrowthBookFeatures": {"k": true},
            "cachedGrowthBookFeaturesAt": 7,
            "cachedFeatureFlagsAt": 5,
            "cachedFeatureFlagsWithoutPlanAt": 5,
        });
        assert!(!saved_without_plan(&old_pair));
    }

    fn saved_sample() -> SavedPayload {
        let values: Map<String, Value> = [
            ("tengu_b".to_string(), json!(true)),
            ("tengu_a".to_string(), json!("x")),
            ("tengu_steady_bittern".to_string(), json!(true)),
            ("tengu_enumerated_locket".to_string(), json!(1)),
        ]
        .into_iter()
        .collect();
        let experiments: Map<String, Value> = [
            ("tengu_b".to_string(), json!({"experimentId": "e", "variationId": 1, "value": true})),
            ("tengu_a".to_string(), json!({"experimentId": "f", "variationId": 0, "value": "x"})),
            ("tengu_enumerated_locket".to_string(), json!({"experimentId": "g", "variationId": 2, "value": 1})),
        ]
        .into_iter()
        .collect();
        payload_as_saved(&values, &experiments)
    }

    #[test]
    fn the_saved_payload_drops_never_persisted_keys_from_flags_and_experiments() {
        let saved = saved_sample();
        let mut flags: Vec<_> = saved.flags.keys().cloned().collect();
        flags.sort();
        assert_eq!(flags, ["tengu_a", "tengu_b"]);
        assert_eq!(saved.experiment_features, ["tengu_a", "tengu_b"]);
        assert!(!saved.experiment_data.contains_key("tengu_enumerated_locket"));
    }

    #[test]
    fn a_first_save_writes_both_key_families_and_marks_a_plan_less_save() {
        let saved = saved_sample();
        let mut root = Map::new();
        saved.write_into(&mut root, false, 1_000);
        for key in ["cachedFeatureFlags", "cachedGrowthBookFeatures"] {
            assert_eq!(root[key], Value::Object(saved.flags.clone()), "{key}");
        }
        assert_eq!(root["cachedFeatureFlagsAt"], json!(1_000));
        assert_eq!(root["cachedGrowthBookFeaturesAt"], json!(1_000));
        assert_eq!(root["cachedFeatureFlagsWithoutPlanAt"], json!(1_000));
        assert_eq!(root["cachedExperimentFeatures"], json!(["tengu_a", "tengu_b"]));

        saved.write_into(&mut root, true, 2_000);
        assert!(!root.contains_key("cachedFeatureFlagsWithoutPlanAt"));
        assert_eq!(root["cachedFeatureFlagsAt"], json!(2_000));
    }

    #[test]
    fn the_old_key_pair_is_only_kept_in_step_when_it_exists_or_nothing_was_saved() {
        let saved = saved_sample();
        let mut only_new = json!({"cachedFeatureFlagsAt": 1, "cachedFeatureFlags": {}}).as_object().cloned().unwrap();
        saved.write_into(&mut only_new, true, 5);
        assert!(!only_new.contains_key("cachedGrowthBookFeatures"));
        assert!(!only_new.contains_key("cachedGrowthBookFeaturesAt"));
        assert_eq!(only_new["cachedFeatureFlags"], Value::Object(saved.flags.clone()));

        let mut has_old = json!({"cachedFeatureFlagsAt": 1, "cachedGrowthBookFeatures": {}}).as_object().cloned().unwrap();
        saved.write_into(&mut has_old, true, 5);
        assert_eq!(has_old["cachedGrowthBookFeatures"], Value::Object(saved.flags.clone()));
        assert_eq!(has_old["cachedGrowthBookFeaturesAt"], json!(5));

        let mut has_old_at = json!({"cachedFeatureFlagsAt": 1, "cachedGrowthBookFeaturesAt": 3}).as_object().cloned().unwrap();
        saved.write_into(&mut has_old_at, true, 5);
        assert_eq!(has_old_at["cachedGrowthBookFeaturesAt"], json!(5));
    }

    #[test]
    fn an_unchanged_fetch_is_recognised_only_when_everything_already_matches() {
        let saved = saved_sample();
        let mut root = Map::new();
        saved.write_into(&mut root, true, 10);
        let root = Value::Object(root);
        assert!(saved.already_saved(&root, true));
        let mut without = root.as_object().cloned().unwrap();
        without.insert("cachedFeatureFlagsWithoutPlanAt".into(), json!(10));
        let without = Value::Object(without);
        assert!(!saved.already_saved(&without, true));
        assert!(saved.already_saved(&without, false));
        let mut changed = root.as_object().cloned().unwrap();
        changed.insert("cachedGrowthBookFeatures".into(), json!({}));
        assert!(!saved.already_saved(&Value::Object(changed), true));
        let mut changed = root.as_object().cloned().unwrap();
        changed.insert("cachedExperimentFeatures".into(), json!([]));
        assert!(!saved.already_saved(&Value::Object(changed), true));
        let mut changed = root.as_object().cloned().unwrap();
        changed.remove("cachedExperimentData");
        assert!(!saved.already_saved(&Value::Object(changed), true));
        assert!(!saved.already_saved(&json!({}), true));
    }

    #[test]
    fn a_client_built_before_trust_never_saves() {
        assert!(!saves_what_it_fetched(true));
        assert!(saves_what_it_fetched(false));
    }

    #[test]
    fn the_refresh_cadence_is_six_hours_unless_flagged() {
        let six_hours = 360 * 60_000;
        let unflagged = refresh_cadence(None, 0.5);
        assert_eq!((unflagged.interval_ms, unflagged.flagged), (six_hours, false));
        let null = refresh_cadence(Some(&Value::Null), 0.5);
        assert_eq!((null.interval_ms, null.flagged), (six_hours, false));
        assert_eq!(refresh_cadence(Some(&json!(30)), 0.5).interval_ms, 30 * 60_000);
        assert_eq!(refresh_cadence(Some(&json!(1)), 0.5).interval_ms, 5 * 60_000);
        assert_eq!(refresh_cadence(Some(&json!(100_000)), 0.5).interval_ms, six_hours);
        assert_eq!(refresh_cadence(Some(&json!(100)), 0.0).interval_ms, 90 * 60_000);
        assert_eq!(refresh_cadence(Some(&json!(100)), 1.0).interval_ms, 110 * 60_000);
        assert_eq!(refresh_cadence(Some(&json!(360)), 1.0).interval_ms, six_hours);
        assert_eq!(refresh_cadence(Some(&json!("60")), 0.5).interval_ms, 60 * 60_000);
        for odd in [json!("soon"), json!(""), json!(0), json!(-5), json!(true), json!({"minutes": 5})] {
            let cadence = refresh_cadence(Some(&odd), 0.5);
            assert_eq!((cadence.interval_ms, cadence.flagged), (six_hours, true), "{odd}");
        }
    }

    #[test]
    fn a_pinned_read_keeps_the_first_value_for_the_process() {
        let name = "tengu_test_pin_first_value";
        assert_eq!(pinned(name, || Some(json!(1))), Some(json!(1)));
        assert_eq!(pinned(name, || Some(json!(2))), Some(json!(1)));
        let empty = "tengu_test_pin_no_answer";
        assert_eq!(pinned(empty, || None), None);
        assert_eq!(pinned(empty, || Some(json!(true))), None);
        assert_eq!(peek_pinned(name, || Some(json!(3))), Some(json!(1)));
        assert_eq!(peek_pinned("tengu_test_pin_never_read", || Some(json!(3))), Some(json!(3)));
        assert_eq!(peek_pinned("tengu_test_pin_never_read", || Some(json!(4))), Some(json!(4)));
    }
}
