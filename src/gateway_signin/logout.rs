use std::time::Duration;

use super::{save, storage, GatewayAuth, STORAGE_KEY};

pub(crate) async fn revoke_stored() {
    if !super::provider_is_gateway() {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Some(running) = super::refresh::in_flight() {
        if tokio::time::timeout_at(deadline, running).await.is_err() {
            break;
        }
    }
    #[cfg(not(test))]
    crate::keychain::expire_cache();
    if let Some(stored) = storage::read().get(STORAGE_KEY).and_then(GatewayAuth::from_json) {
        save::revoke(&stored, true).await;
    }
}

pub(crate) fn forget() {
    super::hold(None);
}
