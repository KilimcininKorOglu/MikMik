use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use crate::api::ToolDef;
use crate::tools::Runtime;

const DEFAULT_PERCENT: f64 = 10.0;
const CHARS_PER_TOKEN: f64 = 2.5;
const COUNT_OVERHEAD: u64 = 500;

static RUNTIME: Mutex<Option<Arc<Runtime>>> = Mutex::new(None);
static CACHE: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);
static DECIDING: AtomicBool = AtomicBool::new(false);

pub fn bind(rt: Arc<Runtime>) {
    *RUNTIME.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(rt);
}

fn named_percent(value: &str) -> Option<f64> {
    let rest = value.strip_prefix("auto:")?;
    let number = rest.trim().parse::<f64>().ok()?;
    (!number.is_nan()).then(|| number.clamp(0.0, 100.0))
}

pub fn is_auto(value: &str) -> bool {
    if !(value == "auto" || value.starts_with("auto:")) {
        return false;
    }
    !matches!(named_percent(value), Some(percent) if percent == 0.0 || percent == 100.0)
}

fn percent(value: &str) -> f64 {
    if value == "auto" {
        return DEFAULT_PERCENT;
    }
    named_percent(value).unwrap_or(DEFAULT_PERCENT)
}

fn deferred_defs(model: &str) -> Vec<ToolDef> {
    let mut defs = crate::tools::deferred_defs_for(model);
    defs.extend(crate::mcp::deferred_defs());
    defs
}

pub fn below_threshold(value: &str) -> bool {
    if DECIDING.load(Ordering::Acquire) {
        return false;
    }
    let Some(rt) = RUNTIME.lock().unwrap_or_else(|poison| poison.into_inner()).clone() else { return false };
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return false };
    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
        return false;
    }
    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    if DECIDING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let defs = deferred_defs(&model);
    let mut key = format!("{value}\u{0}{model}");
    for def in &defs {
        key.push(',');
        key.push_str(&def.name);
    }
    let cached = CACHE.lock().unwrap_or_else(|poison| poison.into_inner()).get_or_insert_default().get(&key).copied();
    let enabled = match cached {
        Some(enabled) => enabled,
        None => {
            let enabled = tokio::task::block_in_place(|| handle.block_on(decide(&rt, &model, &defs, percent(value))));
            CACHE.lock().unwrap_or_else(|poison| poison.into_inner()).get_or_insert_default().insert(key, enabled);
            enabled
        }
    };
    DECIDING.store(false, Ordering::Release);
    !enabled
}

fn text_length(text: &str) -> usize {
    text.encode_utf16().count()
}

async fn decide(rt: &Runtime, model: &str, defs: &[ToolDef], percent: f64) -> bool {
    if defs.is_empty() {
        return false;
    }
    let threshold = (crate::config::context_window(model) as f64 * (percent / 100.0)).floor();
    let body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "foo"}],
        "tools": defs.iter().map(|def| json!({
            "name": def.name,
            "description": def.description,
            "input_schema": def.input_schema,
        })).collect::<Vec<_>>(),
    });
    let counted = match rt.api.count_tokens(&body, None).await {
        Ok(0) | Err(_) => None,
        Ok(tokens) => Some(tokens.saturating_sub(COUNT_OVERHEAD)),
    };
    match counted {
        Some(tokens) => tokens as f64 >= threshold,
        None => {
            let chars: usize = defs
                .iter()
                .map(|def| text_length(&def.name) + text_length(&def.description) + text_length(&def.input_schema.to_string()))
                .sum();
            chars as f64 >= (threshold * CHARS_PER_TOKEN).floor()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_middle_of_the_range_decides_by_threshold() {
        assert!(is_auto("auto"));
        assert!(is_auto("auto:50"));
        assert!(is_auto("auto:abc"));
        assert!(!is_auto("auto:0"));
        assert!(!is_auto("auto:100"));
        assert!(!is_auto("auto:250"));
        assert!(!is_auto("true"));
    }

    #[test]
    fn the_share_of_the_window_defaults_to_ten_percent() {
        assert_eq!(percent("auto"), 10.0);
        assert_eq!(percent("auto:25"), 25.0);
        assert_eq!(percent("auto:abc"), 10.0);
        assert_eq!(percent("auto:-5"), 0.0);
    }
}
