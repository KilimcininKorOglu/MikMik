use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use super::server::{Server, ServerError, State};
use super::uri::{extname, path_to_file_url};
use crate::skills::{debug_log_at, debug_log_line};

const OPEN_LIMIT: usize = 50;

#[derive(Default)]
struct Documents {
    open: IndexMap<String, String>,
    versions: HashMap<String, i64>,
}

pub(crate) struct Manager {
    servers: IndexMap<String, Arc<Server>>,
    extensions: HashMap<String, Vec<String>>,
    documents: Mutex<Documents>,
}

impl Manager {
    pub(crate) fn new(loaded: super::config::Loaded) -> Manager {
        let mut servers = IndexMap::new();
        let mut extensions: HashMap<String, Vec<String>> = HashMap::new();
        let mut invalid = false;
        for (name, config) in loaded.servers {
            if config.command.is_empty() {
                debug_log_at("ERROR", &format!("Failed to initialize LSP server {name}: Server {name} missing required 'command' field"));
                invalid = true;
                continue;
            }
            if config.extension_to_language.is_empty() {
                debug_log_at("ERROR", &format!("Failed to initialize LSP server {name}: Server {name} missing required 'extensionToLanguage' field"));
                invalid = true;
                continue;
            }
            for extension in config.extension_to_language.keys() {
                let extension = extension.to_lowercase();
                let claimed = extensions.entry(extension.clone()).or_default();
                if let Some(first) = claimed.first().filter(|first| **first != name) {
                    debug_log_at("WARN", &format!("LSP: extension {extension} already handled by \"{first}\"; \"{name}\" will not be used for {extension} files"));
                }
                claimed.push(name.clone());
            }
            servers.insert(name.clone(), Server::new(&name, config));
        }
        if loaded.load_failed || invalid {
            debug_log_at("WARN", "LSP config load: some servers were not loaded");
        }
        debug_log_line(&format!("LSP manager initialized with {} servers", servers.len()));
        Manager { servers, extensions, documents: Mutex::new(Documents::default()) }
    }

    pub(crate) fn servers(&self) -> &IndexMap<String, Arc<Server>> {
        &self.servers
    }

    pub(crate) fn start_failures(&self) -> Vec<(String, String)> {
        self.servers
            .iter()
            .filter(|(_, server)| server.state() == super::server::State::Error)
            .filter_map(|(name, server)| server.start_failure_notice().map(|notice| (name.clone(), notice)))
            .collect()
    }

    pub(crate) fn server_for_file(&self, path: &str) -> Option<Arc<Server>> {
        let name = self.extensions.get(&extname(path).to_lowercase())?.first()?;
        self.servers.get(name).cloned()
    }

    async fn ensure_started(&self, path: &str) -> Result<Option<Arc<Server>>, String> {
        let Some(server) = self.server_for_file(path) else { return Ok(None) };
        if matches!(server.state(), State::Stopped | State::Error | State::Starting) {
            if let Err(error) = server.start().await {
                debug_log_at("ERROR", &format!("Failed to start LSP server for file {path}: {error}"));
                return Err(error);
            }
            self.documents.lock().open.retain(|_, holder| *holder != server.name);
        }
        Ok(Some(server))
    }

    fn uri(path: &str) -> String {
        path_to_file_url(&crate::node_path::resolve(path))
    }

    fn touch(documents: &mut Documents, uri: &str, server: &str) {
        documents.open.shift_remove(uri);
        documents.open.insert(uri.to_string(), server.to_string());
    }

    fn next_version(documents: &mut Documents, uri: &str) -> i64 {
        let version = documents.versions.get(uri).copied().unwrap_or(0) + 1;
        documents.versions.insert(uri.to_string(), version);
        version
    }

    fn evict(&self) {
        let evicted: Vec<(String, String)> = {
            let mut documents = self.documents.lock();
            let excess = documents.open.len().saturating_sub(OPEN_LIMIT);
            documents.open.drain(..excess).collect()
        };
        for (uri, holder) in evicted {
            let Some(server) = self.servers.get(&holder).filter(|server| server.state() == State::Running).cloned() else { continue };
            debug_log_line(&format!("LSP: Sending didClose for evicted document {uri}"));
            tokio::spawn(async move {
                if let Err(error) = server.notify("textDocument/didClose", json!({"textDocument": {"uri": uri}})).await {
                    debug_log_at("ERROR", &format!("LSP: Failed to send didClose for evicted document {uri}: {error}"));
                }
            });
        }
    }

    pub(crate) async fn request(&self, path: &str, method: &str, params: Value) -> Result<Option<Value>, ServerError> {
        let Some(server) = self.ensure_started(path).await.map_err(|message| ServerError { message })? else {
            return Ok(None);
        };
        let uri = Self::uri(path);
        {
            let mut documents = self.documents.lock();
            if documents.open.get(&uri) == Some(&server.name) {
                Self::touch(&mut documents, &uri, &server.name);
            }
        }
        server.request(method, params).await.inspect_err(|error| {
            debug_log_at("ERROR", &format!("LSP request failed for file {path}, method '{method}': {}", error.message));
        })
    }

    pub(crate) async fn open_file(&self, path: &str, text: &str) -> Result<(), String> {
        let Some(server) = self.ensure_started(path).await? else { return Ok(()) };
        let uri = Self::uri(path);
        let version = {
            let mut documents = self.documents.lock();
            if documents.open.get(&uri) == Some(&server.name) {
                Self::touch(&mut documents, &uri, &server.name);
                drop(documents);
                debug_log_line(&format!("LSP: File already open, skipping didOpen for {path}"));
                return Ok(());
            }
            Self::next_version(&mut documents, &uri)
        };
        let extension = extname(path).to_lowercase();
        let language = server.config.extension_to_language.get(&extension).cloned().unwrap_or_else(|| "plaintext".into());
        let sent = server
            .notify(
                "textDocument/didOpen",
                json!({"textDocument": {"uri": uri, "languageId": language, "version": version, "text": text}}),
            )
            .await;
        if let Err(error) = sent {
            let message = format!("Failed to sync file open {path}: {error}");
            debug_log_at("ERROR", &message);
            return Err(message);
        }
        Self::touch(&mut self.documents.lock(), &uri, &server.name);
        self.evict();
        debug_log_line(&format!("LSP: Sent didOpen for {path} (languageId: {language})"));
        Ok(())
    }

    pub(crate) async fn change_file(&self, path: &str, text: &str) -> Result<(), String> {
        let Some(server) = self.server_for_file(path).filter(|server| server.state() == State::Running) else {
            return self.open_file(path, text).await;
        };
        let uri = Self::uri(path);
        let needs_open = {
            let documents = self.documents.lock();
            documents.open.get(&uri) != Some(&server.name)
        };
        if needs_open {
            return self.open_file(path, text).await;
        }
        let version = {
            let mut documents = self.documents.lock();
            Self::touch(&mut documents, &uri, &server.name);
            Self::next_version(&mut documents, &uri)
        };
        let sent = server
            .notify("textDocument/didChange", json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]}))
            .await;
        match sent {
            Ok(()) => {
                debug_log_line(&format!("LSP: Sent didChange for {path} (v{version})"));
                Ok(())
            }
            Err(error) => {
                let message = format!("Failed to sync file change {path}: {error}");
                debug_log_at("ERROR", &message);
                Err(message)
            }
        }
    }

    pub(crate) async fn save_file(&self, path: &str) -> Result<(), String> {
        let Some(server) = self.server_for_file(path).filter(|server| server.state() == State::Running) else { return Ok(()) };
        let uri = Self::uri(path);
        if self.documents.lock().open.get(&uri) != Some(&server.name) {
            return Ok(());
        }
        match server.notify("textDocument/didSave", json!({"textDocument": {"uri": uri}})).await {
            Ok(()) => {
                debug_log_line(&format!("LSP: Sent didSave for {path}"));
                Ok(())
            }
            Err(error) => {
                let message = format!("Failed to sync file save {path}: {error}");
                debug_log_at("ERROR", &message);
                Err(message)
            }
        }
    }

    pub(crate) fn is_file_open(&self, path: &str) -> bool {
        let uri = Self::uri(path);
        let Some(holder) = self.documents.lock().open.get(&uri).cloned() else { return false };
        self.servers.get(&holder).is_some_and(|server| server.state() == State::Running)
    }

    pub(crate) fn document_version(&self, uri: &str) -> Option<i64> {
        self.documents.lock().versions.get(uri).copied()
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let stopping: Vec<Arc<Server>> =
            self.servers.values().filter(|server| matches!(server.state(), State::Running | State::Error)).cloned().collect();
        let outcomes = futures_util::future::join_all(stopping.iter().map(|server| server.stop())).await;
        let failures: Vec<String> = stopping
            .iter()
            .zip(outcomes)
            .filter_map(|(server, outcome)| outcome.err().map(|error| format!("{}: {error}", server.name)))
            .collect();
        {
            let mut documents = self.documents.lock();
            documents.open.clear();
            documents.versions.clear();
        }
        if failures.is_empty() {
            return Ok(());
        }
        let message = format!("Failed to stop {} LSP server(s): {}", failures.len(), failures.join("; "));
        debug_log_at("ERROR", &message);
        Err(message)
    }
}
