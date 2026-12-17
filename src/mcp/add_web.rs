use crate::util::ValueExt;
use super::{ServerConfig,policy};
use crate::mcp_login::connectors::{self, AtAddress, ListFailure, ORGANIZATION_CONNECTS};
use reqwest::Url;
use serde_json::{Value,json};
use sha2::{Sha256,Digest};
use std::{io::IsTerminal,path::Path,sync::LazyLock,time::Duration};
use regex::Regex;
use tokio::io::AsyncBufReadExt;

const LOCAL:&str="claude.ai connectors connect from Anthropic's servers, which can't reach a local, private or IPv6 address like this one. To add it to your local config, remove --web and use --transport http.";
const RELOAD:&str=" To load its tools, run /reload-plugins in an open session or start a new one.";
const TURNED_OFF:&str="A connector at that address is on your claude.ai account, but Claude Code can't use it: it's turned off in /mcp, your MCP settings don't allow it, or your admin has blocked it. Check /mcp, or ask your admin.";
const ORG_CONNECTS:&str="A connector at that address is on your claude.ai account and needs no sign-in from you.";
fn org_plan()->bool {matches!(connectors::plan().as_deref(),Some("team"|"enterprise"))}
fn secret()->String {format!("That address looks like it has a secret, such as a key or token, in its path or query. Nothing was opened, because the --web link would put the address in your browser history. Remove the secret and try again, or {} at {}.",if org_plan(){"look for the connector"}else{"add the connector yourself"},connectors::connectors_page())}
fn invisible(c:char)->bool {c.is_control() || matches!(c,'\u{ad}'|'\u{61c}'|'\u{180e}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}'|'\u{fff9}'..='\u{fffb}'|'\u{e0000}'..='\u{e007f}')}
fn clean(s:&str)->String {crate::policy_helpers::strip_ansi(s).chars().filter(|&c|!invisible(c)).collect()}
fn local(u:&Url)->bool {
    let host=u.host_str().unwrap_or("").trim_end_matches('.');
    if host.starts_with('[')||host=="localhost"||host=="local"||host.ends_with(".localhost")||host.ends_with(".local"){return true;}
    host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip|{let [a,b,..]=ip.octets(); ip.is_private()||ip.is_link_local()||ip.is_loopback()||a==0||a==100&&(64..=127).contains(&b)})
}
static SECRET_KEY:LazyLock<Regex>=LazyLock::new(||Regex::new(r"(?i)(^|[_.\[])([a-z]*token|[a-z]*secret|[a-z]*(api|app|client|shared|subscription)_?key|key|key_?id|auth_?key|passw(or)?d|pw|pwd|pswd|pass(_?(code|phrase))?|auth|authorization|bearer|(o?auth|access|otp|verification)_?code|sig|signature|cred|creds|credentials?|(php)?sess(ion)?(_?id)?|sid|jwt|otp|ticket|hmac|pat)\d*(\[\d*\]|\])*$|^code$").unwrap());
fn key_name(s:&str)->String {let mut r=String::new(); let mut prev=' ';let mut cs=s.chars().peekable();while let Some(c)=cs.next(){if c.is_ascii_uppercase()&&(prev.is_ascii_lowercase()||prev.is_ascii_digit()||prev.is_ascii_uppercase()&&cs.peek().is_some_and(char::is_ascii_lowercase)){r.push('_');}r.push(if c=='-'{'_'}else{c});prev=c;}r}
fn validated(raw:&str)->Result<Url,String>{
    if !raw.contains("://"){return Err("--web needs a name, then an https:// address: claude mcp add --web <name> <url>.".into());}
    let parsed=Url::parse(raw).ok();
    if let Some(u)=parsed.as_ref().filter(|u|u.scheme()=="http"){return Err(if local(u){LOCAL}else{"--web needs an https:// address. To add an http address to your local config, remove --web and use --transport http."}.into());}
    if let Some(u)=parsed.as_ref().filter(|u|u.scheme()=="https"){let authority=raw.split_once("://").unwrap().1.split(['/', '?','#','\\']).next().unwrap_or("");if !authority.rsplit('@').next().unwrap_or("").is_ascii(){return Err(format!("--web needs the host name in ASCII, which here is {}. Use that in the address.",u.host_str().unwrap_or("")));}}
    let ok=parsed.filter(|u|u.scheme()=="https" && u.host_str().is_some() && raw.encode_utf16().count()<=2048 && u.username().is_empty() && u.password().is_none() && !raw.contains(['#','\\']) && !raw.contains("${") && !raw.chars().any(|c|invisible(c)||c.is_whitespace()) && !raw.split('?').next().unwrap_or("").split('/').any(|s|policy::decode_uri_component(s).is_ok_and(|s|s=="."||s=="..")));
    let u=ok.ok_or_else(||"--web needs an https:// address of at most 2048 characters, with no spaces, ./ or ../ parts, # characters, user name or password, hidden characters or ${...} in it.".to_owned())?;
    if local(&u){return Err(LOCAL.into());}
    if crate::redact_secrets::redact_str(raw)!=raw || u.query_pairs().any(|(k,_)|SECRET_KEY.is_match(&key_name(&k))){return Err(secret());}Ok(u)
}
static UUID:LazyLock<Regex>=LazyLock::new(||Regex::new(r"(?i)[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap());
fn secret_path(u:&Url)->bool {u.path().split('/').any(|s|{let Ok(s)=policy::decode_uri_component(s) else{return true;};
    let classes=|v:&str| [v.bytes().any(|c|c.is_ascii_digit()),v.bytes().any(|c|c.is_ascii_lowercase()),v.bytes().any(|c|c.is_ascii_uppercase())].into_iter().filter(|x|*x).count();
    UUID.is_match(&s)||s.len()>=20&&s.get(..3).is_some_and(|p|p.eq_ignore_ascii_case("sk-")||p.eq_ignore_ascii_case("sk_")) || s.split(|c:char|!c.is_ascii_alphanumeric()).any(|v|v.len()>=20&&classes(v)>=2) || s.split(|c:char|!c.is_ascii_alphanumeric()&&!"_+/-".contains(c)).any(|v|v.len()>=20&&classes(v)==3)
})}
struct Listing {name:String,needed:String}
async fn directory(raw:&str,u:&Url)->Result<Option<Listing>,()> {
    let vis=match crate::config::growthbook_feature("tengu_mcp_directory_visibility") {Some(Value::Array(v)) if v.iter().all(Value::is_string)=>v.iter().filter_map(Value::as_str).filter(|s|!s.is_empty()).collect::<Vec<_>>().join(","),_=>"commercial,gsuite,enterprise,health".into()};
    if vis.is_empty(){return Ok(None);}
    let mut stripped=u.clone(); stripped.set_query(None);let key=stripped.as_str().trim_end_matches('/');
    let client=crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(5)).build().map_err(|_|())?;
    let mut res=client.get(format!("{}/api/directory/servers",crate::startup_fetch::base_api_url())).query(&[("url_hash",format!("{:x}",Sha256::digest(key.as_bytes()))),("visibility",vis)]).send().await.map_err(|_|())?.error_for_status().map_err(|_|())?;
    let mut bytes=Vec::new();while let Some(chunk)=res.chunk().await.map_err(|_|())?{if chunk.len()>1_048_576-bytes.len(){return Err(());}bytes.extend_from_slice(&chunk);}
    let body=serde_json::from_slice::<Value>(&bytes).map_err(|_|())?;
    let Some(rows)=body.array_at("servers") else{return if body.is_object() && body.get("servers").is_none_or(Value::is_null){Ok(None)}else{Err(())}};
    let [row]=rows.as_slice() else{return Ok(None)};
    let name=row["name"].as_str().filter(|s|!s.is_empty()).ok_or(())?;
    let id=row["id"].as_str().ok_or(())?;
    let handle=[row["slug"].as_str(),Some(id)].into_iter().flatten().find(|s|s.len()<=64&&s.bytes().next().is_some_and(|b|b.is_ascii_alphanumeric())&&s.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'-'|b'_')));
    let Some(needed)=handle.filter(|_|matches!(row["verified_tier"].as_str(),Some("anthropic"|"partner"))) else{return Ok(None)};
    let Some(address)=row.pointer("/remote/url").and_then(Value::as_str).and_then(connectors::address_key) else{return Ok(None)};
    if Some(&address)!=connectors::address_key(raw).as_ref() && address!=key {return Ok(None);}
    Ok(Some(Listing{name:clean(name).trim().chars().take(80).collect(),needed:needed.into()}))
}
fn blocked(name:&str,raw:&str)->bool {let cfg=ServerConfig{kind:Some("claudeai-proxy".into()),url:Some(raw.into()),extra:[("id".into(),json!("mcpsrv_new"))].into(),..Default::default()};policy::Policy::current().blocks(&format!("claude.ai {name}"),&cfg,policy::Scope::ClaudeAi,false)}
fn usable(here:&AtAddress)->Result<(),String>{if here.listed && here.connectors.is_empty(){return Err(if org_plan()&&here.organization_blocks_all{"The connector at that address is turned off by your organization's connector settings. Ask your admin for access."}else{TURNED_OFF}.into());}Ok(())}
fn forget(here:&AtAddress){for (key,_) in &here.connectors{crate::mcp_oauth::forget_needs_auth(key);}}
fn result(here:&AtAddress,name:&str,already:bool,tail:&str)->bool {
    if here.any_reason(&["connected"]){forget(here);if already{println!("A connector at that address is already connected on claude.ai.{tail}");}else{println!("\"{name}\" is connected on claude.ai.{tail}");}true}
    else if here.any_reason(&ORGANIZATION_CONNECTS){println!("{ORG_CONNECTS}{tail}");true}else{false}
}
pub(crate) async fn run(cwd:&Path,name:&str,raw:&str,flags:&[(bool,&str)])->i32 {match handoff(cwd,name,raw,flags).await{Ok(code)=>code,Err(msg)=>{eprintln!("{msg}");1}}}
async fn handoff(cwd:&Path,name:&str,raw:&str,flags:&[(bool,&str)])->Result<i32,String>{
    let _=tokio::time::timeout(Duration::from_secs(3),crate::config::ensure_growthbook_payload()).await;
    if crate::config::growthbook_feature("tengu_twinkling_aurora")!=Some(json!(true)) {
        let why=if !crate::mcp_login::first_party_provider(){format!("--web isn't available with {}.",crate::tips::provider())}else if !crate::config::growthbook_enabled(){let var=["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC","DISABLE_GROWTHBOOK","CLAUDE_CODE_DISABLE_FEATURE_FLAGS"].into_iter().find(|k|crate::env_registry::env_bool(k));var.map(|k|format!("--web isn't available with {k} set.")).unwrap_or_else(||"--web is off here because Claude Code can't load its feature settings.".into())}else{"--web isn't available yet.".into()};
        return Err(format!("{why} To add the server to your local config, remove --web and use --transport http for an https address."));
    }
    let opts=flags.iter().filter_map(|(set,label)|set.then_some(*label)).collect::<Vec<_>>();
    if !opts.is_empty(){return Err(format!("--web takes only a name and an https address, so it can't be used with {}. To add it to your local config instead, remove --web and use --transport http for an https address, or set other options up on claude.ai after adding it.",opts.join(", ")));}
    if name.is_empty()||clean(name).trim()!=name||name.encode_utf16().count()>128 {return Err("The name must be 1 to 128 characters, with no spaces at either end and no control or hidden characters.".into());}
    let url=validated(raw)?;println!("Checking your claude.ai connectors…");
    if policy::Policy::claudeai_locked_out(){return Err("Your organization manages this computer's MCP servers, so claude.ai connectors don't load in Claude Code here. Ask your admin about adding this server to the managed settings.".into());}
    let initial=connectors::list().await;crate::startup_fetch::print_cross_org_notice();
    let initial=initial.map_err(|e|match e{ListFailure::Unreachable=>"Claude Code couldn't reach claude.ai to read your connectors. Check your network connection and try again.".into(),ListFailure::Unavailable=>format!("Claude Code couldn't read your claude.ai connectors, so \"{name}\" wouldn't load here. Check that you're signed in with a claude.ai account (claude auth login), that claude.ai connectors aren't turned off, and that your network allows claude.ai, then try again.")})?;
    let mut base=url.clone();base.set_query(None);
    let mut address=raw;
    let mut here=connectors::at_address(&initial,address);
    let mut listed=if here.listed || blocked(name,base.as_str()){Ok(None)}else{directory(raw,&url).await};
    if matches!(listed,Ok(Some(_))){address=base.as_str();here=connectors::at_address(&initial,address);if here.listed{listed=Ok(None);}}
    usable(&here)?;
    let existing=here.connectors.first().map(|(_,cfg)|cfg);
    let page=listed.as_ref().ok().and_then(|x|x.as_ref());
    let shown=page.map(|l|l.name.clone()).or_else(||existing.and_then(|c|c.extra.get("displayName")?.as_str()).map(clean).filter(|n|!n.trim().is_empty())).unwrap_or_else(||name.into());
    if existing.is_none()&&blocked(&shown,base.as_str()){return Err(format!("Your MCP settings or your organization's policy don't allow \"{shown}\" in Claude Code."));}
    if existing.is_none()&&page.is_none(){if org_plan(){return Err(if listed.is_err(){"Claude Code couldn't check this address in the claude.ai connector directory, so it can't tell whether you can add it from here. Add the connector on claude.ai instead.".into()}else{format!("Claude Code didn't find that address in the claude.ai connector directory. On a Team or Enterprise plan, look for the connector at {}, or ask your admin to add it.",connectors::connectors_page())});}if secret_path(&url){return Err(secret());}}
    let mut tail=RELOAD;
    if let Some((other,_))=super::load_servers(cwd,&[]).iter().find(|(n,c)|!super::disabled_for_project(n)&&c.url.as_deref().and_then(connectors::address_key)==connectors::address_key(base.as_str())){tail="";println!("Your \"{}\" MCP server has the same address, so Claude Code will keep using it and this connector's tools won't load in interactive sessions. To use the connector, remove or turn off that server.",clean(other));}
    if result(&here,&shown,true,tail){return Ok(0);}
    let (link,instruction)=if let Some(cfg)=existing {
        (if here.connectors.len()==1&&AtAddress::reason(cfg).is_some(){connectors::start_auth_url(cfg)}else{None}.unwrap_or_else(connectors::connectors_page),if AtAddress::reason(cfg)==Some("never_connected_no_auto_connect"){"On claude.ai, connect it if it offers Connect. A server that needs no sign-in shows no Connect."}else{"On claude.ai, find this connector and finish connecting it."})
    }else if let Some(l)=page {println!("That address belongs to \"{}\" in the claude.ai connector directory{}.",l.name,if l.name==name{String::new()}else{format!(", so claude.ai will add it under that name, not \"{name}\"")});(connectors::needed_url(&l.needed),if org_plan(){"On claude.ai, connect it. If it offers only Request, your admin has to add it to your organization first."}else{"On claude.ai, press Connect."})}
    else {if listed.is_err(){println!("Claude Code couldn't check the claude.ai connector directory, so this link opens the form for a custom connector.");}println!("\"{name}\" will connect to {}. Add it on claude.ai only if you trust that server.",match url.port(){Some(p)=>format!("{}:{p}",url.host_str().unwrap_or("")),None=>url.host_str().unwrap_or("").to_owned()});if connectors::at_address(&initial,base.as_str()).listed{println!("Your claude.ai account already has a connector with the same address up to the \"?\". claude.ai doesn't send Claude Code the rest, so that connector may not be this one. If claude.ai says the address is already added, connect that connector instead.");}(connectors::custom_connector_url(name,raw),"On claude.ai, check the name and address, add the connector, then connect it.")};
    if let Some(account)=crate::config::global_oauth_account(){if let Some(email)=account["emailAddress"].as_str(){let org=account["organizationName"].as_str().map(|o|format!(" ({})",clean(o))).unwrap_or_default();println!("Claude Code is signed in as {}{org}. Use the same account on claude.ai.",clean(email));}}
    forget(&here);let tty=std::io::stdin().is_terminal()&&std::io::stdout().is_terminal()&&!crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") && !crate::env_registry::parse_bool(crate::env_registry::process_env("CI").as_deref());
    let browse=tty&&(crate::runtime_env::var("BROWSER").is_ok_and(|v|!v.is_empty()&&v!="true")||crate::runtime_env::var_os("SSH_CONNECTION").is_none()&&(!cfg!(target_os="linux")||crate::runtime_env::var_os("DISPLAY").is_some()||crate::runtime_env::var_os("WAYLAND_DISPLAY").is_some()));
    if browse {println!("Opening claude.ai for \"{shown}\"…");let _=crate::usage_credits::open_browser(&link).await;}
    println!("{}\n  {link}\n",if browse{"If the browser didn't open, visit:"}else{"Open this link:"});
    if !tty{println!("{instruction}{tail}");return Ok(0);}
    println!("{instruction}\nWaiting up to 10 minutes for you to finish… (Enter to check now, ^C to stop)");
    wait(&shown,address,tail).await
}
async fn wait(name:&str,url:&str,tail:&str)->Result<i32,String>{
    use tokio::time::{Instant,sleep_until};
    let deadline=Instant::now()+Duration::from_secs(600);let mut pause=Duration::from_secs(5);let mut refused=false;
    let mut lines=tokio::io::BufReader::new(tokio::io::stdin()).lines();let mut next_check=Instant::now();
    loop{let manual=tokio::select!{_ = tokio::signal::ctrl_c()=>return Ok(130),line=lines.next_line()=>{if line.ok().flatten().is_none(){return Ok(130);}true},_=sleep_until(if refused{deadline}else{deadline.min(Instant::now()+pause)})=>false};
        if manual{sleep_until(next_check).await;}next_check=Instant::now()+Duration::from_secs(2);
        let expired=Instant::now()>=deadline;
        let read=tokio::select!{_ = tokio::signal::ctrl_c()=>return Ok(130),res=connectors::list()=>res};
        match read {Ok(rows)=>{refused=false;let here=connectors::at_address(&rows,url);usable(&here)?;if result(&here,name,false,tail){return Ok(0);}
            if manual||expired {for(n,cfg) in &here.connectors {if AtAddress::reason(cfg)==Some("never_connected_no_auto_connect"){println!("Checking whether \"{name}\" works without a sign-in…");let up=tokio::time::timeout(Duration::from_secs(15),super::check_server(n,cfg,super::policy::Scope::ClaudeAi)).await.is_ok_and(|h|h.status.starts_with('✔'));forget(&here);if up {println!("\"{name}\" is connected on claude.ai.{tail}");return Ok(0);}}}
                if !here.connectors.is_empty()&&here.connectors.iter().all(|(_,c)|AtAddress::reason(c).is_none()){println!("claude.ai didn't say whether \"{name}\" is connected. Check it there.{tail}");return Ok(0);}
                if expired{return Err(format!("Stopped waiting after 10 minutes. \"{name}\" isn't connected yet for the account Claude Code is signed in to. You can still finish on claude.ai, then run this command again to check it."));}
                println!("\"{name}\" isn't connected yet for the account Claude Code is signed in to. Finish on claude.ai. Still waiting. Press Enter to check again, or ^C to stop.");}
            pause=pause.mul_f64(1.5).min(Duration::from_secs(30));}
        Err(ListFailure::Unavailable)=>{if expired||refused&&!manual{return Err(format!("Stopped waiting after 10 minutes. Claude Code can't read your claude.ai connectors, so it can't tell if \"{name}\" is connected. If you signed out or switched accounts, run claude auth login, then run this command again."));}refused=true;println!("Claude Code can't read your claude.ai connectors, so it won't check again by itself. Press Enter to try again, or ^C to stop. If that fails too, run claude auth login, then run this command again.");}
        Err(ListFailure::Unreachable)=>{if expired{return Err(format!("Stopped waiting after 10 minutes. Couldn't check with claude.ai whether \"{name}\" is connected. Finish on claude.ai if you haven't, then run this command again. If checks keep failing, check your network or run claude auth login."));}pause=(pause*2).clamp(Duration::from_secs(30),Duration::from_secs(240));if manual{println!("Couldn't check with claude.ai. Still trying. Press Enter to try now, or ^C to stop. If it keeps failing, check your network or run claude auth login, then run this command again.");}}
        }
    }
}
