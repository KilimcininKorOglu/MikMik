use serde_json::{json, Value};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

pub async fn print_notice() -> bool {
    if !crate::account_commands::privacy_enabled() || crate::config::essential_traffic_only() {
        return true;
    }
    let account = crate::config::global_oauth_account()
        .and_then(|v| v.get("accountUuid").and_then(Value::as_str).map(str::to_lowercase))
        .or_else(|| crate::runtime_env::var("CLAUDE_CODE_ACCOUNT_UUID").ok().map(|s| s.to_lowercase()));
    let now = chrono::Utc::now().timestamp_millis();
    let root = crate::config::read_global_root();
    if account.as_ref().and_then(|id| root.get("groveChoiceSeenAt")?.get(id))
        .and_then(Value::as_i64).is_some_and(|at| (0..HOUR_MS).contains(&(now - at))) {
        return true;
    }
    let (settings, config) = tokio::join!(crate::account_commands::account_settings(), crate::account_commands::grove_config());
    if let (Some(id), Some(settings)) = (&account, &settings) {
        let answered = settings.get("grove_enabled").is_some_and(Value::is_boolean);
        let _ = crate::config::transact_global(|root| {
            if let Some(obj) = root.as_object_mut() {
                let choices = obj.entry("groveChoiceSeenAt").or_insert_with(|| json!({}));
                if let Some(choices) = choices.as_object_mut() {
                    choices.retain(|_, stamp| stamp.as_i64().is_some_and(|at| (0..HOUR_MS).contains(&(now - at))));
                    if answered { choices.insert(id.clone(), json!(now)); } else { choices.remove(id); }
                }
            }
            Ok(())
        });
    }
    let (Some(settings), Some(config)) = (settings, config) else { return true };
    if config.get("grove_enabled").and_then(Value::as_bool) != Some(true)
        || settings.get("grove_enabled") != Some(&Value::Null) {
        return true;
    }
    let grace = config.get("notice_is_grace_period").and_then(Value::as_bool).unwrap_or(true);
    if grace {
        let viewed = settings.get("grove_notice_viewed_at").and_then(Value::as_str).filter(|s| !s.is_empty());
        let due = match (viewed, config.get("notice_reminder_frequency").and_then(Value::as_f64)) {
            (Some(at), Some(frequency)) => chrono::DateTime::parse_from_rfc3339(at)
                .map(|date| ((now - date.timestamp_millis()) as f64 / DAY_MS as f64).floor() >= frequency)
                .unwrap_or(true),
            (Some(_), None) => false,
            (None, _) => true,
        };
        if !due || crate::runtime_env::var("CLAUDE_CODE_CONFIG_PROBE").is_ok_and(|value| !value.is_empty()) { return true; }
        println!("\nAn update to our Consumer Terms and Privacy Policy will take effect on October 8, 2025. Run `claude` to review the updated terms.\n");
        crate::account_commands::mark_grove_notice_viewed().await;
        true
    } else {
        println!("\n[ACTION REQUIRED] An update to our Consumer Terms and Privacy Policy has taken effect on October 8, 2025. You must run `claude` to review the updated terms.\n");
        false
    }
}
