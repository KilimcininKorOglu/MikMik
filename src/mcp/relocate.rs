use super::*;

pub fn relocate_project(cwd: &Path) -> Vec<String> {
    let configs = STARTUP_LOAD.lock().as_ref().map(|(_, configs)| configs.clone()).unwrap_or_default();
    held_servers().lock().unwrap_or_else(|error| error.into_inner()).clear();
    let stale: Vec<String> = {
        let mut order = server_order().lock().unwrap_or_else(|error| error.into_inner());
        let stale = order
            .iter()
            .filter(|(_, source)| matches!(source.as_str(), "project" | "local"))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        order.retain(|(name, _)| !stale.contains(name));
        stale
    };
    {
        let mut configured = CONFIGURED_SERVERS.lock();
        for name in &stale {
            configured.remove(name);
        }
    }
    migrate_project_choices(cwd);
    *STARTUP_LOAD.lock() = Some((cwd.to_path_buf(), configs.clone()));
    let loaded = load_inner(cwd, &configs);
    let mut joined = Vec::new();
    for (name, source) in loaded.order {
        let Some(config) = loaded.servers.get(&name).cloned() else { continue };
        {
            let mut order = server_order().lock().unwrap_or_else(|error| error.into_inner());
            if order.iter().any(|(existing, _)| *existing == name) {
                continue;
            }
            order.push((name.clone(), source));
        }
        CONFIGURED_SERVERS.lock().insert(name.clone(), config);
        joined.push(name);
    }
    let held = held_project_servers();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let joined = joined.clone();
        handle.spawn(async move {
            for name in &stale {
                drop_server(name).await;
                if !joined.contains(name) {
                    status_map().lock().unwrap_or_else(|error| error.into_inner()).remove(name);
                    FAILURE_DETAILS.lock().remove(name);
                }
            }
            for name in joined {
                if disabled_for_project(&name) {
                    mark_status(&name, "disabled");
                } else {
                    mark_status(&name, "pending");
                    let _ = reconnect_server(&name).await;
                }
            }
        });
    }
    held
}
