use super::{answer_brief, frame_send, Map, Runtime, Value};
use crate::platform::{self, OpenOptionsExt};
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::Read, path::Path, sync::LazyLock, time::Duration};

const MB: usize = 1024 * 1024;
const TYPES: &[(&str, &str)] = &[
    ("html", "text/html"), ("css", "text/css"), ("js", "text/javascript"), ("mjs", "text/javascript"),
    ("json", "application/json"), ("map", "application/json"), ("geojson", "application/json"),
    ("webmanifest", "application/manifest+json"), ("txt", "text/plain"), ("md", "text/markdown"),
    ("csv", "text/csv"), ("xml", "application/xml"), ("svg", "image/svg+xml"),
    ("png", "image/png"), ("jpg", "image/jpeg"), ("jpeg", "image/jpeg"), ("gif", "image/gif"),
    ("webp", "image/webp"), ("avif", "image/avif"), ("ico", "image/vnd.microsoft.icon"),
    ("woff", "font/woff"), ("woff2", "font/woff2"), ("ttf", "font/ttf"), ("otf", "font/otf"),
    ("mp3", "audio/mpeg"), ("wav", "audio/wav"), ("ogg", "audio/ogg"), ("mp4", "video/mp4"),
    ("webm", "video/webm"), ("pdf", "application/pdf"), ("wasm", "application/wasm"),
];

const SERVED_TYPES: &str = r#"Served types, by extension (a file named with one of these needs no contentType): pages .html; styles .css; scripts .js .mjs .wasm; data .json .map .geojson .webmanifest .txt .md .csv .xml; images .svg .png .jpg .jpeg .gif .webp .avif .ico; fonts .woff .woff2 .ttf .otf; media .mp3 .wav .ogg .mp4 .webm; documents .pdf. Publish again with every file as a served type. A source, config, log or other text file goes as text/plain (contentType "text/plain", or a .txt name) or rendered into the page. A document or archive (.xlsx .pptx .zip) can't be attached from here yet under any contentType: render what the page needs from it into the page, or link to where it already lives; a data: or blob: download link is not a way around this (the viewer blocks page-initiated downloads). A .docx can't be published either: where this tool offers asset uploads, upload it as an asset of an existing artifact; otherwise render or link it as above."#;

fn invalid(expected: &str, value: Option<&Value>, path: Value) -> Value {
    let actual = value.map_or("undefined", super::super::js_type);
    json!({"expected":expected,"code":"invalid_type","path":path,"message":format!("Invalid input: expected {expected}, received {actual}")})
}

fn spec_issues(spec: &Value, field: &str, index: Option<usize>) -> Vec<Value> {
    let mut path: Vec<Value> = index.into_iter().map(Value::from).collect();
    let Some(map) = spec.as_object() else {
        return vec![invalid("object", Some(spec), Value::Array(path))];
    };
    let mut errors = Vec::new();
    for key in [field, "contentType"] {
        if map.get(key).map_or(key == field, |v| !v.is_string()) {
            path.push(json!(key));
            errors.push(invalid("string", map.get(key), json!(path)));
            path.pop();
        }
    }
    let unknown: Vec<_> = map.keys().filter(|k| *k != field && *k != "contentType").collect();
    if !unknown.is_empty() {
        let noun = if unknown.len() == 1 { "key" } else { "keys" };
        let shown = unknown.iter().map(|k| json!(k).to_string()).collect::<Vec<_>>().join(", ");
        errors.push(json!({"code":"unrecognized_keys","keys":unknown,"path":path,"message":format!("Unrecognized {noun}: {shown}")}));
    }
    errors
}

pub(in crate::tools) fn file_issues(files: &Value, issues: &mut Vec<Value>) {
    let mut errors = Vec::new();
    match files {
        Value::Array(list) => {
            for (index, spec) in list.iter().enumerate() {
                if spec.is_string() { continue; }
                errors.extend(spec_issues(spec, "path", Some(index)));
            }
        }
        Value::Object(map) => {
            for (key, spec) in map {
                if spec.is_string() || spec.is_null() { continue; }
                let nested = spec_issues(spec, "from", None);
                if nested.iter().any(|error| error["code"] == "invalid_type") {
                    errors.push(json!({"code":"invalid_union","errors":[[invalid("string",Some(spec),json!([]))],nested,[invalid("null",Some(spec),json!([]))]],"path":[key],"message":"Invalid input"}));
                } else {
                    for mut issue in nested {
                        issue["path"] = json!([key]);
                        errors.push(issue);
                    }
                }
            }
        }
        _ => {}
    }
    if files.is_object() || files.is_array() {
        if errors.is_empty() { return; }
        if errors.iter().all(|issue| issue["code"] == "unrecognized_keys") {
            for mut issue in errors {
                let prefix = match &issue["path"][0] {
                    Value::String(name) => format!("files.{name}"),
                    index => format!("files[{index}]"),
                };
                for key in issue["keys"].as_array_mut().unwrap() {
                    *key = json!(format!("{prefix}.{}", key.as_str().unwrap()));
                }
                issues.push(issue);
            }
            return;
        }
    }
    let mut branches = Vec::new();
    if !files.is_array() { branches.push(vec![invalid("array",Some(files),json!([]))]); }
    if !errors.is_empty() { branches.push(errors); }
    if !files.is_object() { branches.push(vec![invalid("record",Some(files),json!([]))]); }
    issues.push(json!({"code":"invalid_union","errors":branches,"path":["files"],"message":"Invalid input"}));
}

pub(in crate::tools) fn check_paths(input: &Value, cwd: &Path, additional: &[std::path::PathBuf]) -> Result<(), String> {
    let base = super::super::normalize(&cwd.join(input["root"].as_str().unwrap_or("")));
    let check = |name: &str, from: Option<&str>| -> Result<(), String> {
        published(name, from.is_none())?;
        let Some(from) = from else { return Ok(()) };
        let path = super::super::normalize(&base.join(from));
        if !Path::new(from).is_absolute() && !path.starts_with(&base) {
            return Err(format!("files: {} escapes the publish base — only files under the working directory ({}) or your scratchpad directory can be published", json!(from), json!(cwd)));
        }
        if !path.starts_with(cwd) && !additional.iter().any(|dir| path.starts_with(dir))
            && !crate::scratchpad::contains(cwd, &path.to_string_lossy()) {
            return Err(format!("files: {} is outside the working directory ({}) or your scratchpad directory, so a publish cannot read it. Copy the file to a path inside one of those directories and use the copy's path.", json!(from), json!(cwd)));
        }
        Ok(())
    };
    match &input["files"] {
        Value::Object(map) => for (name, spec) in map {
            check(name, spec.as_str().or_else(|| spec["from"].as_str()))?;
        },
        Value::Array(list) => for spec in list {
            if let Some(path) = spec.as_str().or_else(|| spec["path"].as_str()) { check(path, Some(path))?; }
        },
        _ => {}
    }
    Ok(())
}

fn published(path: &str, removal: bool) -> Result<String, String> {
    static INVALID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Zl}\p{Zp}]").unwrap());
    if path.is_empty() { return Err("files: published path may not be empty".into()); }
    if path.encode_utf16().count() > 512 { return Err("files: published path is longer than 512 characters".into()); }
    let name = crate::unicode_norm::nfc(path);
    let reason = if INVALID.is_match(&name) { "contains control, formatting, line-separator, or private-use characters, or a malformed one" }
        else if name.contains('\\') { "contains a backslash — published paths use forward slashes on every platform" }
        else if name.contains(['?', '#', '%']) { "contains characters that cannot appear in a served URL path (\"?\", \"#\", \"%\")" }
        else if name.starts_with('/') { "is absolute — published paths are relative to the artifact root" }
        else if name.split('/').any(str::is_empty) { "has an empty path segment" }
        else if name.split('/').any(|s| matches!(s, "." | "..")) { "contains \".\" or \"..\" segments — pass the plain served path" }
        else if name.split('/').any(|s| matches!(s, "__proto__" | "constructor" | "prototype")) { "contains a reserved name (\"__proto__\", \"constructor\", \"prototype\")" }
        else if name.contains([':', ';']) { "contains \":\" or \";\", which no published path may" }
        else if name == "index.html" { return Err("files: \"index.html\" cannot be a published path: that name is the page itself, the file sent as `file_path`, so `files` takes no entry for it. On an artifact made from a type, the type supplies the page and it cannot be replaced.".into()); }
        else if name.starts_with('_') { "starts with \"_\", which the artifact service reserves for its own names — rename the file or its top-level directory" }
        else if !removal && matches!(name.as_str(), "index.html.json" | ".json") { "is a name the artifact service answers with one of its own views, so the file could never be read back — rename it" }
        else { return Ok(name); };
    Err(format!("files: published path {} {reason}", json!(path)))
}

fn read_source(rt: &Runtime, root: &Path, source: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let path = root.join(source);
    use crate::permissions::Verdict;
    let cwd = rt.cwd();
    let changed = "the file was replaced or changed after its path was checked";
    let failed = |e: std::io::Error| format!("files: {}: {e}", path.display());
    let canonical = path.canonicalize().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound && source.is_relative() {
            format!(r#"files: {} not found in {}. A relative source is read from that folder, which is `root` if given and otherwise the working directory, even when file_path is somewhere else. Give its path relative to that folder, or give its absolute path in the map form ({{"published/path": "/absolute/source"}})."#, json!(source), json!(root))
        } else {
            failed(error)
        }
    })?;
    let scratch = crate::scratchpad::current();
    let inside = std::iter::once(&cwd).chain(rt.additional_dirs.iter()).chain(scratch.iter()).any(|dir| {
        path.starts_with(dir) && dir.canonicalize().is_ok_and(|root| canonical.starts_with(root))
    });
    if !inside { return Err(format!("files: {} is outside the working directories", path.display())); }
    let identity = platform::path_identity(&canonical).map_err(failed)?;
    for spelling in [path.as_path(), canonical.as_path()] {
        let policy = rt.policy.lock().unwrap_or_else(|e| e.into_inner());
        match policy.judge_at(&cwd, "Read", &json!({"file_path":spelling})) {
            Verdict::Allow(_) => (),
            Verdict::Deny(denial) => return Err(denial.message),
            _ => return Err(format!("Claude requested permissions to read from {}, but you haven't granted it yet.", spelling.display())),
        }
    }
    let file = std::fs::OpenOptions::new().read(true).custom_flags(platform::O_NOFOLLOW | platform::O_NONBLOCK).open(&canonical).map_err(failed)?;
    let metadata = file.metadata().map_err(failed)?;
    if !metadata.is_file() || !platform::single_link(&metadata) || platform::file_identity(&file).map_err(failed)? != identity || path.canonicalize().map_err(failed)? != canonical {
        return Err(changed.into());
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes).map_err(failed)?;
    Ok(bytes)
}

#[derive(Default)]
pub(super) struct Files {
    entries: Map<String, Value>,
    staged: Vec<Value>,
    prepared: bool,
    total: usize,
    inline: usize,
}

fn edited_copy_error(name: &str) -> String {
    format!("No edits were applied and nothing was published: `files` also sends the content of `file_path`, as {}, and that copy would not have the edits. Make the change with Edit, then publish without `edits`.", json!(name))
}

fn wire_size(text: &str) -> usize {
    text.bytes().fold(2, |n, c| n + match c { b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2, 0..=31 => 6, _ => 1 })
}

impl Files {
    fn collect(input: &Value, page: &str, patch: bool, read: impl Fn(&str, &Path, usize) -> Result<Vec<u8>, String>) -> Result<Option<Self>, String> {
        let Some(files) = input.get("files").filter(|v| !v.is_null()) else { return Ok(None) };
        let bad = "files: pass a list of paths or a published-path map";
        let count = match files { Value::Array(a) => a.len(), Value::Object(m) => m.len(), _ => return Err(bad.into()) };
        if count == 0 { return Ok(None); }
        if count >= 255 { return Err(format!("`file_path` and `files` list {} entries (removals included), over the limit of 255 one publish may send. Nothing was published: send at most 255 now and add the rest with another publish to the same url — files left out of a later publish are kept, and a version holds up to 511 in all.", count + 1)); }
        let mut result = Files { total: page.len(), inline: (12 * MB).saturating_sub(wire_size(page)), ..Self::default() };
        let mut add = |path: &str, from: Option<&str>, ty: Option<&str>| -> Result<(), String> {
            let name = published(path, from.is_none())?;
            if result.entries.contains_key(&name) { return Err(format!("files: published path {} appears more than once", json!(name))); }
            let Some(from) = from else {
                if !patch { return Err(if input.get("url").is_none() { "A `null` entry in `files` removes a file from an existing artifact, and a first publish has nothing to remove, so nothing was published. Drop the `null` entries." } else { "A removal applies to the artifact's current version, and this publish didn't name that version (`baseVersion`), so nothing was published. Publish again with the version named, or without the `null` entries." }.into()); }
                result.entries.insert(name, Value::Null);
                return Ok(());
            };
            let ext = Path::new(&name).extension().and_then(|s| s.to_str()).unwrap_or("");
            let inferred = TYPES.iter().find(|(k, _)| ext.eq_ignore_ascii_case(k)).map(|(_, v)| *v);
            let Some(mime) = ty.or(inferred).filter(|mime| TYPES.iter().any(|(_, m)| m == mime) || matches!(*mime, "application/javascript" | "text/xml" | "image/x-icon" | "application/font-woff" | "application/font-woff2" | "audio/webm" | "video/ogg")) else {
                if let Some(ty) = ty {
                    let reason = format!("Nothing was published because one file is of a type artifacts don't serve: supporting file {} (contentType {})", json!(name), json!(ty));
                    return Err(match inferred {
                        Some(mime) => format!("{reason} — that extension is already served as {}. Publish again with no contentType on that file.", json!(mime)),
                        None => format!("{reason}. {SERVED_TYPES}"),
                    });
                }
                let reason = if ext.is_empty() { "no extension to infer a served type from".to_owned() }
                    else { format!("extension {} is not served", json!(format!(".{ext}"))) };
                return Err(format!("files: {} (no contentType, and {reason}) — nothing was published. {SERVED_TYPES}", json!(name)));
            };
            let text = mime.starts_with("text/") || matches!(mime, "application/javascript" | "application/json" | "application/manifest+json" | "application/xml" | "image/svg+xml");
            let limit = if text { 16 * MB } else { 15 * MB };
            let data = read(&name, Path::new(from), limit)?;
            if data.len() > limit { return Err(format!("file {} is {}MB (per-file max {}MB{})", json!(name), data.len().div_ceil(MB), limit / MB, if text { "" } else { " for binary files, which must fit an upload request base64-encoded" })); }
            result.total += data.len();
            if result.total > 64 * MB { return Err(format!("total content is {}MB — one publish may send at most 64MB.", result.total.div_ceil(MB))); }
            let wire = if text {
                let source = std::str::from_utf8(&data).map_err(|_| format!("file {}: contentType {} is a text type but the Buffer is not valid UTF-8 — fix the encoding, or use a binary contentType", json!(name), json!(mime)))?;
                if let Some(at) = source.find('\u{fffd}') { return Err(format!("file {} has the replacement character U+FFFD at {} — replace it with the intended text", json!(name), super::position(source, at))); }
                wire_size(source)
            } else { data.len().div_ceil(3) * 4 + 2 };
            if wire > 20 * MB { return Err(format!("file {} is {}MB JSON-encoded on the wire (per-request max 20MB) — heavily escaped text (quotes, backslashes, control characters) inflates when JSON-encoded; split or shrink the file", json!(name), wire.div_ceil(MB))); }
            let staged = wire > result.inline;
            let hash = staged.then(|| format!("{:x}", Sha256::digest(&data)));
            let content = if text { String::from_utf8(data).expect("checked UTF-8") } else { base64::engine::general_purpose::STANDARD.encode(data) };
            let mut file = json!({});
            if let Some(hash) = hash {
                let mut upload = json!({"path": name, "contentType": mime});
                upload["content"] = Value::String(content);
                result.staged.push(upload);
                file["sha256"] = Value::String(hash);
            } else {
                result.inline -= wire;
                file["content"] = Value::String(content);
            }
            file["contentType"] = json!(mime);
            result.entries.insert(name, file);
            Ok(())
        };
        match files {
            Value::Object(map) => for (name, spec) in map {
                let from = if spec.is_null() { None } else { Some(spec.as_str().or_else(|| spec["from"].as_str()).ok_or_else(|| format!("In `files`, the value for {} needs to be a source path string, `{{ from, contentType? }}`, or `null` (to remove that file).", json!(name)))?) };
                add(name, from, spec["contentType"].as_str())?;
            },
            Value::Array(list) => for spec in list {
                let path = spec.as_str().or_else(|| spec["path"].as_str()).ok_or(bad)?;
                add(path, Some(path), spec["contentType"].as_str())?;
            },
            _ => unreachable!(),
        }
        Ok(Some(result))
    }

    pub(super) fn load(rt: &Runtime, input: &Value, page: &str, patch: bool) -> Result<Option<Self>, String> {
        if input.get("files").is_none() { return Ok(None); }
        if !super::multi_file_on() { return Err("Supporting files can't be published right now, so nothing was published. Publish the page as a single file instead: inline what it needs and omit `files`.".into()); }
        let root = super::super::normalize(&rt.cwd().join(input["root"].as_str().unwrap_or("")));
        let edited = input["edits"].as_array().filter(|edits| !edits.is_empty())
            .and_then(|_| input["file_path"].as_str())
            .and_then(|page| rt.cwd().join(page).canonicalize().ok());
        Self::collect(input, page, patch, |name, path, limit| {
            if edited.as_ref().is_some_and(|page| root.join(path).canonicalize().as_ref().ok() == Some(page)) {
                return Err(edited_copy_error(name));
            }
            read_source(rt, &root, path, limit)
        })
    }

    pub(super) fn has_uploads(&self) -> bool {
        !self.staged.is_empty()
    }

    fn preflight(&self, target: Option<&str>, hints: &Value) -> Value {
        let mut request = target.map_or_else(|| hints.clone(), |slug| json!({"slug":slug}));
        request["shas"] = Value::Array(self.entries.values().filter_map(|file| file.get("sha256").cloned()).collect());
        request
    }

    fn accept_preflight(&mut self, target: Option<&str>, data: &Value) -> Result<Option<String>, String> {
        let Some(slug) = data["slug"].as_str().filter(|slug| super::is_uuid(slug)) else { return Ok(None) };
        if target.is_some_and(|expected| expected != slug) {
            return Err("the server answered the upload preflight for a different artifact".into());
        }
        let Some(missing) = data["missing"].as_array() else { return Ok(None) };
        if missing.iter().any(|value| !value.is_string()) { return Ok(None); }
        self.prepared = true;
        self.staged.retain(|file| {
            let path = file["path"].as_str().expect("staged path");
            missing.contains(&self.entries[path]["sha256"])
        });
        Ok(Some(slug.to_string()))
    }

    pub(super) async fn prepare(&mut self, target: Option<&str>, hints: &Value) -> Result<Option<String>, String> {
        let request = self.preflight(target, hints);
        match frame_send(reqwest::Method::POST, "/api/frame/deploy/prepare", Some(&request), &[], Duration::from_secs(30)).await {
            Ok(answer) if answer.status == 200 => self.accept_preflight(target, &answer.data),
            _ => Ok(None),
        }
    }

    async fn upload(&mut self, slug: &str) -> Result<(), String> {
        let mut uploaded = HashSet::new();
        for file in self.staged.drain(..) {
            let mut request = json!({"slug":slug});
            request["files"] = Value::Array(vec![file]);
            let answer = frame_send(reqwest::Method::POST, "/api/frame/upload", Some(&request), &[], Duration::from_secs(300)).await?;
            if answer.status != 200 { return Err(format!("file upload {}: {}.", answer.status, answer_brief(&answer.data))); }
            if !self.prepared {
                for row in answer.data["files"].as_array().into_iter().flatten() {
                    if let Some(hash) = row["sha256"].as_str() { uploaded.insert(hash.to_string()); }
                }
            }
        }
        if !self.prepared {
            let missing = self.entries.values().filter_map(|f| f["sha256"].as_str()).filter(|sha| !uploaded.contains(*sha)).count();
            if missing > 0 { return Err(format!("file upload did not stage {missing} file(s) under the expected content hash — not publishing a manifest that would reference unstaged content.")); }
        }
        Ok(())
    }

    fn split_inline(&mut self) -> Map<String, Value> {
        let mut inline = Map::new();
        for (name, entry) in std::mem::take(&mut self.entries) {
            if entry.get("sha256").is_some() {
                self.entries.insert(name, entry);
            } else {
                inline.insert(name, entry);
            }
        }
        inline
    }

    pub(super) async fn attach(mut self, body: &mut Map<String, Value>, page: String, patch: bool, confirmed: bool) -> Result<(), String> {
        if self.has_uploads() {
            if let Some(slug) = body.get("slug").and_then(Value::as_str) {
                self.upload(slug).await?;
            }
        }
        let bootstrap = self.has_uploads();
        let inline = if bootstrap { self.split_inline() } else { std::mem::take(&mut self.entries) };
        let mut entries = Map::with_capacity(inline.len() + 1);
        let mut index = json!({});
        index["content"] = Value::String(page);
        index["contentType"] = json!("text/html");
        entries.insert("index.html".into(), index);
        entries.extend(inline);
        body.insert("manifest".into(), Value::Object(entries));
        body.insert("mode".into(), json!(if patch { "patch" } else { "replace" }));
        if bootstrap {
            // Older services need a live artifact before accepting uploads.
            let mut initial = Value::Object(std::mem::take(body));
            let created = super::deploy(&initial, confirmed).await
                .map_err(|err| super::outcome_unknown(&format!("deploy request failed: {}", super::clip(&err, 200))))?;
            if !(200..300).contains(&created.status) {
                return Err(format!("deploy {}: {}", created.status, answer_brief(&created.data)));
            }
            let slug = created.data["slug"].as_str().filter(|slug| super::is_uuid(slug));
            let version = created.data["version"].as_str().filter(|version| super::version_id(version));
            let (Some(slug), Some(version)) = (slug, version) else {
                return Err(super::outcome_unknown("deploy returned an incomplete or malformed response"));
            };
            *body = std::mem::take(initial.as_object_mut().expect("deploy body"));
            body.insert("slug".into(), json!(slug));
            body.insert("baseVersion".into(), json!(version));
            body.insert("mode".into(), json!("patch"));
            self.upload(slug).await.map_err(|error| format!("{error} (The artifact was created with its inline files: to add the remaining files, fix the problem and publish again to slug {slug}.)"))?;
            body.insert("manifest".into(), Value::Object(self.entries));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edited_page_and_supporting_files_share_the_same_patch() {
        let input = json!({"file_path":"index.html","edits":[{"old_str":"old","new_str":"new"}],"files":{"style.css":"dist/a.css","pixel.png":{"from":"p"},"gone.js":null}});
        let page = super::super::apply_edits("<p>old</p>", &super::super::edits_input(&input).unwrap()).ok().unwrap();
        let files = Files::collect(&input, &page, true, |_, path, _| Ok(if path == Path::new("p") { vec![255] } else { b"p{}".to_vec() })).unwrap().unwrap();
        let mut body = Map::new();
        files.attach(&mut body, page, true, false).await.unwrap();
        assert_eq!(Value::Object(body), json!({"mode":"patch","manifest":{"index.html":{"content":"<p>new</p>","contentType":"text/html"},"style.css":{"content":"p{}","contentType":"text/css"},"pixel.png":{"content":"/w==","contentType":"image/png"},"gone.js":null}}));
    }

    #[tokio::test]
    async fn supporting_file_list_accepts_bare_paths_and_detects_duplicates() {
        let mut input = json!({"action":"publish","file_path":"index.html","files":["style.css"],"edits":[{"old_str":"before","new_str":"after"}]});
        let read = |_: &str, path: &Path, _: usize| {
            assert_eq!(path, Path::new("style.css"));
            Ok(b"h1{color:red}".to_vec())
        };
        let files = Files::collect(&input, "<h1>after</h1>", false, read).unwrap().unwrap();
        let mut body = Map::new();
        files.attach(&mut body, "<h1>after</h1>".into(), false, false).await.unwrap();
        assert_eq!(body["mode"], "replace");
        assert_eq!(body["manifest"]["style.css"], json!({"content":"h1{color:red}","contentType":"text/css"}));
        input["files"] = json!(["style.css","style.css"]);
        assert_eq!(Files::collect(&input, "", false, read).err().unwrap(),
            "files: published path \"style.css\" appears more than once");
    }

    #[test]
    fn supporting_file_rejections_precede_source_reads() {
        let cwd = Path::new("/work");
        let input = json!({"file_path":"index.html","files":{"../x.css":"style.css"}});
        assert_eq!(check_paths(&input, cwd, &[]).unwrap_err(),
            "files: published path \"../x.css\" contains \".\" or \"..\" segments — pass the plain served path");
        let input = json!({"file_path":"index.html","files":{"bad.txt":{"from":"style.css","contentType":"custom/thing"}}});
        assert_eq!(Files::collect(&input, "", false, |_, _, _| panic!()).err().unwrap(),
            "Nothing was published because one file is of a type artifacts don't serve: supporting file \"bad.txt\" (contentType \"custom/thing\") — that extension is already served as \"text/plain\". Publish again with no contentType on that file.");
    }

    #[test]
    fn supporting_file_schema_reports_nested_paths() {
        let mut issues = Vec::new();
        file_issues(&json!([{"path":"theme.css","from":"style.css"}]), &mut issues);
        assert_eq!(issues[0]["keys"], json!(["files[0].from"]));
        issues.clear();
        file_issues(&json!({"x.txt":false}), &mut issues);
        assert_eq!(issues[0]["path"], json!(["files"]));
        assert_eq!(issues[0]["errors"][1][0]["path"], json!(["x.txt"]));
        assert_eq!(issues[0]["errors"][1][0]["errors"][1][0]["message"],
            "Invalid input: expected object, received boolean");
    }

    #[test]
    fn staged_publish_uses_missing_hashes_or_splits_the_initial_manifest() {
        let slug = "9054b6dd-8211-42ed-83fd-1a861a9a1068";
        let sha = "7353953d0397fc1e98714a3992e00ac89748897d31894ee7d6d19a8de007da28";
        let staged = || Files {
            entries: Map::from_iter([
                ("style.css".into(), json!({"contentType":"text/css","sha256":sha})),
                ("small.txt".into(), json!({"contentType":"text/plain","content":"x"})),
            ]),
            staged: vec![json!({"path":"style.css","contentType":"text/css","content":"x"})],
            ..Files::default()
        };
        let hints = json!({"entrypoint":"sdk-cli"});
        let mut files = staged();
        assert_eq!(files.preflight(None, &hints), json!({"shas":[sha],"entrypoint":"sdk-cli"}));
        assert_eq!(files.preflight(Some(slug), &hints), json!({"shas":[sha],"slug":slug}));
        assert_eq!(files.accept_preflight(None, &json!({"slug":slug,"missing":[]})).unwrap().as_deref(), Some(slug));
        assert!(!files.has_uploads());
        assert_eq!(files.entries["style.css"]["sha256"], sha);

        let mut files = staged();
        assert_eq!(files.accept_preflight(None, &json!({"slug":slug})).unwrap(), None);
        let inline = files.split_inline();
        assert_eq!(Value::Object(inline), json!({"small.txt":{"contentType":"text/plain","content":"x"}}));
        assert_eq!(Value::Object(files.entries), json!({"style.css":{"sha256":sha,"contentType":"text/css"}}));
    }

    #[test]
    fn manifest_refuses_reserved_paths_and_unversioned_deletes() {
        for name in ["index.html", "../secret", "_runtime/a", "a/%2f/b", "a/constructor"] {
            assert!(published(name, false).is_err());
        }
        let files = Files::collect(&json!({"files":{"old.js":null}}), "", false, |_, _, _| panic!());
        assert_eq!(files.err().unwrap(), "A `null` entry in `files` removes a file from an existing artifact, and a first publish has nothing to remove, so nothing was published. Drop the `null` entries.");
    }
}
