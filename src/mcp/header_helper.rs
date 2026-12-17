use crate::util::ValueExt;
use super::{ServerConfig, policy};
use anyhow::{Result, anyhow};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

#[derive(Clone, Debug)]
pub struct Origin { folder: PathBuf, repository: bool, scrub: bool, pub(super) plugin: Option<PathBuf> }
pub(super) fn set_origin(cfg: &mut ServerConfig, scope: &str) {
    if !cfg.extra.get("headersHelper").is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty())) {return;}
    let repository = matches!(scope,"project"|"local"|"agent"|"plugin");
    cfg.helper_origin=std::env::current_dir().ok().map(|folder| Origin{folder,repository,scrub:repository,plugin:None});
}
async fn invoke(origin: &Origin, script: &str, name: &str, url: &str) -> Option<BTreeMap<String,String>> {
    if origin.repository && !crate::config::persisted_project_trust(&origin.folder) { return None; }
    let cwd=origin.plugin.as_ref().unwrap_or(&origin.folder);
    let mut command = crate::platform::shell::node_shell_async(script);
    command.current_dir(cwd).kill_on_drop(true).stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped());
    let allowlist = crate::config::launch_env("CLAUDE_CODE_MCP_ALLOWLIST_ENV");
    super::apply_mcp_env(&mut command,allowlist.as_deref(),&BTreeMap::new());
    let mut secrets = Vec::new();
    for key in policy::withheld_env_names() {command.env_remove(&key);}
    if origin.scrub {
        let blank = policy::expand::BlankList::current();
        for (k,v) in crate::runtime_env::vars_os() {
            let (Some(key),Some(value))=(k.to_str(),v.to_str()) else {command.env_remove(k);continue};
            if policy::expand::helper_withholds(&blank,key,value) {
                command.env_remove(key);
                if !value.is_empty() { secrets.push(value.to_owned()); }
            }
        }
        secrets.sort_unstable_by_key(|v|std::cmp::Reverse(v.len()));
        for (k,v) in crate::runtime_env::vars_os() { if v.to_str().is_some_and(|s| secrets.iter().any(|v|s.contains(v))) {command.env_remove(k);} }
    }
    for (key,raw) in [("CLAUDE_CODE_MCP_SERVER_NAME",name),("CLAUDE_CODE_MCP_SERVER_URL",url)] {
        let mut val=std::borrow::Cow::Borrowed(raw);
        for secret in &secrets {if val.contains(secret) {val=std::borrow::Cow::Owned(val.replace(secret,"REDACTED"));}}
        command.env(key,val.as_ref());
    }
    if let Some(root)=&origin.plugin {command.env("CLAUDE_PLUGIN_ROOT",root);}
    tokio::time::timeout(Duration::from_secs(10),async {
        let mut child=command.spawn().ok()?;
        let mut out=Vec::new();
        child.stdout.take()?.take(1_000_001).read_to_end(&mut out).await.ok()?;
        if out.len()>1_000_000 || !child.wait().await.ok()?.success() {return None;}
        serde_json::from_slice(&out).ok()
    }).await.ok().flatten()
}
pub(super) async fn headers(name:&str, cfg:&ServerConfig) -> Result<HeaderMap> {
    let mut headers=HeaderMap::new();
    let mut insert=|k:&str,v:&str|->Result<()> {
        let key=HeaderName::from_bytes(k.as_bytes()).map_err(|_|anyhow!("Invalid MCP header name"))?;
        let mut value=HeaderValue::from_bytes(v.as_bytes()).map_err(|_|anyhow!("Invalid MCP header value"))?;
        value.set_sensitive(true);headers.insert(key,value);Ok(())
    };
    for (k,v) in &cfg.headers {insert(k,v)?;}
    if let Some(script)=cfg.extra.non_empty_str("headersHelper") {
        if let Some(origin)=&cfg.helper_origin {
            if let Some(dynamic)=invoke(origin,script,name,cfg.url.as_deref().unwrap_or("")).await {for(k,v) in dynamic {insert(&k,&v)?;}}
        }
    }
    Ok(headers)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_helper_learns_which_server_it_serves() {
        let origin = Origin { folder: std::env::temp_dir(), repository: false, scrub: false, plugin: None };
        let script = r#"printf '{"X-Name":"%s","X-Url":"%s"}' "$CLAUDE_CODE_MCP_SERVER_NAME" "$CLAUDE_CODE_MCP_SERVER_URL""#;
        let got = invoke(&origin, script, "docs", "https://mcp.example/x").await.expect("helper answered");
        assert_eq!(got.get("X-Name").map(String::as_str), Some("docs"));
        assert_eq!(got.get("X-Url").map(String::as_str), Some("https://mcp.example/x"));
        let other = invoke(&origin, script, "tickets", "").await.expect("helper answered");
        assert_eq!(other.get("X-Name").map(String::as_str), Some("tickets"));
        assert_eq!(other.get("X-Url").map(String::as_str), Some(""));
    }
}
