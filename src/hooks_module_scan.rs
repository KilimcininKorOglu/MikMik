use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(crate) const CODE_EXTENSIONS: [&str; 8] = [".ts", ".tsx", ".jsx", ".js", ".mjs", ".cjs", ".mts", ".cts"];
pub(crate) const CODE_EXTENSIONS_SPELLED: &str = ".ts, .tsx, .jsx, .js, .mjs, .cjs, .mts or .cts";
pub(crate) const MAX_MODULE_FILE: u64 = 1_048_576;
pub(crate) const MAX_MODULE_TOTAL: u64 = 8_388_608;
pub(crate) const MAX_MODULE_FILES: usize = 512;
pub(crate) const ALLOWED_PACKAGE: &str = "claude-code";

#[derive(Default, Debug)]
pub(crate) struct Scanned {
    pub files: Vec<PathBuf>,
    pub bytes: u64,
    pub specifiers: Vec<(String, String)>,
}

pub(crate) fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut prefix = None;
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    let mut rooted = false;
    for component in path.components() {
        match component {
            // A drive or UNC share (win32 `path.resolve` keeps it): the
            // root after it must not drop it.
            Component::Prefix(drive) => { prefix = Some(drive.as_os_str()); out.clear(); }
            Component::RootDir => { rooted = true; out.clear(); }
            Component::CurDir => {}
            Component::ParentDir => {
                if out.last().is_some_and(|last| last != "..") { out.pop(); }
                else if !rooted { out.push("..".into()); }
            }
            Component::Normal(name) => out.push(name.to_os_string()),
        }
    }
    let mut result = PathBuf::new();
    if let Some(prefix) = prefix { result.push(prefix); }
    if rooted { result.push(std::path::MAIN_SEPARATOR_STR); }
    for part in out { result.push(part); }
    result
}

fn display(root: &Path, path: &Path) -> String {
    let tail = path.strip_prefix(root).unwrap_or(path);
    let mut parts = Vec::new();
    for component in tail.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => parts.push("..".to_string()),
            std::path::Component::Normal(name) => parts.push(name.to_string_lossy().to_string()),
            _ => {}
        }
    }
    if parts.is_empty() { path.display().to_string() } else { parts.join("/") }
}

fn is_code(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    CODE_EXTENSIONS.iter().any(|extension| name.ends_with(extension))
}

pub(crate) fn candidates(base: PathBuf) -> Vec<PathBuf> {
    let mut out = vec![base.clone()];
    let text = base.to_string_lossy().to_string();
    if let Some(stem) = text.strip_suffix(".js") {
        out.push(PathBuf::from(format!("{stem}.ts")));
        out.push(PathBuf::from(format!("{stem}.tsx")));
    }
    if let Some(stem) = text.strip_suffix(".jsx") {
        out.push(PathBuf::from(format!("{stem}.tsx")));
    }
    if let Some(stem) = text.strip_suffix(".mjs") {
        out.push(PathBuf::from(format!("{stem}.mts")));
    }
    if let Some(stem) = text.strip_suffix(".cjs") {
        out.push(PathBuf::from(format!("{stem}.cts")));
    }
    for extension in CODE_EXTENSIONS {
        out.push(PathBuf::from(format!("{text}{extension}")));
        out.push(base.join(format!("index{extension}")));
    }
    out
}

fn is_relative(specifier: &str) -> bool {
    specifier == "." || specifier == ".." || specifier.starts_with("./") || specifier.starts_with("../")
}

fn specifier_at(source: &str, from: usize) -> Option<(usize, String)> {
    let bytes = source.as_bytes();
    let mut index = from;
    while index < bytes.len() && (bytes[index] == b' ' || bytes[index] == b'\t') {
        index += 1;
    }
    let quote = *bytes.get(index)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let start = index + 1;
    let mut end = start;
    while end < bytes.len() && bytes[end] != quote {
        if bytes[end] == b'\\' {
            end += 1;
        }
        end += 1;
    }
    (end < bytes.len()).then(|| (start, source[start..end].to_string()))
}

fn imported_specifiers(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = source.as_bytes();
    let mut index = 0;
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    while index < bytes.len() {
        // Sources hold any text (comments, prompts, skills): only slice at
        // character boundaries.
        if !source.is_char_boundary(index) {
            index += 1;
            continue;
        }
        let rest = &source[index..];
        let mut consumed = 0;
        if rest.starts_with("from") {
            let after = index + 4;
            let boundary = bytes.get(after).is_none_or(|byte| !is_word(*byte));
            if boundary {
                if let Some((_, specifier)) = specifier_at(source, after) {
                    consumed = specifier.len() + 2;
                    out.push(specifier);
                }
            }
        } else if rest.starts_with("import") || rest.starts_with("require") {
            let keyword = if rest.starts_with("import") { 6 } else { 7 };
            let after = index + keyword;
            let boundary = bytes.get(after).is_none_or(|byte| !is_word(*byte));
            if boundary {
                let mut at = after;
                while bytes.get(at).is_some_and(|byte| byte.is_ascii_whitespace()) {
                    at += 1;
                }
                if bytes.get(at) == Some(&b'(') {
                    if let Some((_, specifier)) = specifier_at(source, at + 1) {
                        consumed = specifier.len() + 2;
                        out.push(specifier);
                    }
                } else if matches!(bytes.get(at), Some(b'"') | Some(b'\'')) {
                    if let Some((_, specifier)) = specifier_at(source, at) {
                        consumed = specifier.len() + 2;
                        out.push(specifier);
                    }
                }
            }
        }
        index += if consumed > 0 { consumed } else { 1 };
    }
    out
}

const RESERVED_NAMES: [&str; 8] = [
    ".git", ".mcpb-cache", ".claude-plugin-link", ".in_use", ".links_materialized", ".orphaned_at", ".claude-directory-proof.json", "node_modules",
];

fn fold_name(name: &str) -> String {
    let visible: String = name.chars().filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)).collect();
    visible.to_uppercase().to_lowercase().trim_end_matches(['.', ' ']).to_string()
}

fn reserved_import(relative: &str) -> bool {
    let parts: Vec<&str> = relative.split('/').collect();
    let first = fold_name(parts.first().copied().unwrap_or(""));
    let temp_of = |name: &str| first.strip_prefix(&format!("{name}.tmp.")).is_some_and(|tail| tail.len() == 8 && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    let reserved_first = first != "node_modules" && RESERVED_NAMES.iter().any(|name| first == *name || temp_of(name));
    let pending = first.is_ascii() && first.len() == 21 && first.starts_with('.') && first.ends_with(".tmp") && first[1..17].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    reserved_first || pending || parts.iter().any(|part| matches!(*part, "__pycache__" | ".git"))
}

struct Walk<'a> {
    plugin: &'a str,
    root: &'a Path,
    real_root: Option<PathBuf>,
    scanned: Scanned,
    seen: HashSet<PathBuf>,
}

impl Walk<'_> {
    fn refuse(&self, message: String) -> String {
        format!("{}: {message}", self.plugin)
    }

    fn resolve(&self, importer: &Path, specifier: &str) -> std::result::Result<(PathBuf, String), String> {
        let base = lexical(&importer.parent().unwrap_or(self.root).join(specifier));
        let relative = base.strip_prefix(self.root).map(|tail| tail.to_string_lossy().to_string()).unwrap_or_default();
        if relative.is_empty() || relative == ".." || relative.starts_with("../") || (base.is_absolute() && !base.starts_with(self.root)) {
            return Err(self.refuse(format!(
                "cannot import \"{specifier}\" (from {}): it is outside the plugin's folder ({})",
                display(self.root, importer),
                self.root.display()
            )));
        }
        let mut misses = Vec::new();
        for candidate in candidates(base.clone()) {
            let spelled = candidate.strip_prefix(self.root).map(|tail| tail.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")).unwrap_or_default();
            if reserved_import(&spelled) && crate::config::growthbook_feature("tengu_harmonic_puddle") != Some(serde_json::Value::Bool(false)) {
                return Err(self.refuse(format!(
                    "cannot import \"{specifier}\" (from {}): Claude Code cannot load {spelled}: it is a link, is not UTF-8, is not named like code, is over a size limit, or its path uses a name Claude Code reserves. Ask the plugin's author to fix this file or import a different one.",
                    display(self.root, importer)
                )));
            }
            let Ok(real) = crate::platform::canonicalize(&candidate) else {
                misses.push(format!(
                    "{}: {}: no such file",
                    display(self.root, &candidate),
                    candidate.file_name().and_then(|name| name.to_str()).unwrap_or_default()
                ));
                continue;
            };
            if let Some(real_root) = &self.real_root {
                if !real.starts_with(real_root) {
                    return Err(self.refuse(format!(
                        "{}: {}: {} resolves outside the plugin's folder",
                        display(self.root, &candidate),
                        candidate.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
                        real.display()
                    )));
                }
            }
            if !real.is_file() {
                return Err(self.refuse(format!(
                    "{}: {}: not a regular file",
                    display(self.root, &candidate),
                    candidate.file_name().and_then(|name| name.to_str()).unwrap_or_default()
                )));
            }
            if !is_code(&candidate) || !is_code(&real) {
                let named = if is_code(&candidate) { &real } else { &candidate };
                return Err(self.refuse(format!(
                    "{} is not named like code and was not loaded: a hooks module and the files it imports end in {}",
                    display(self.root, named),
                    CODE_EXTENSIONS_SPELLED
                )));
            }
            let meta = std::fs::metadata(&real).map_err(|error| self.refuse(format!("{}: not readable ({error})", candidate.display())))?;
            if meta.len() > MAX_MODULE_FILE {
                return Err(self.refuse(format!(
                    "{} is over {MAX_MODULE_FILE} bytes and was not read",
                    display(self.root, &candidate)
                )));
            }
            let source = std::fs::read_to_string(&real)
                .map_err(|error| self.refuse(format!("{}: not readable ({error})", candidate.display())))?;
            return Ok((candidate, source));
        }
        Err(self.refuse(format!(
            "cannot import \"{specifier}\" (from {}): no such file under {}",
            display(self.root, importer),
            self.root.display()
        )))
    }

    fn visit(&mut self, path: PathBuf, source: String) -> std::result::Result<(), String> {
        if !self.seen.insert(path.clone()) {
            return Ok(());
        }
        if self.seen.len() > MAX_MODULE_FILES {
            return Err(self.refuse(format!(
                "{} takes the module over {MAX_MODULE_FILES} files and was not read",
                display(self.root, &path)
            )));
        }
        self.scanned.bytes += source.len() as u64;
        if self.scanned.bytes > MAX_MODULE_TOTAL {
            return Err(self.refuse(format!(
                "{} takes the module over {MAX_MODULE_TOTAL} bytes in total and was not read",
                display(self.root, &path)
            )));
        }
        self.scanned.files.push(path.clone());
        for specifier in imported_specifiers(&source) {
            if !is_relative(&specifier) && specifier != ALLOWED_PACKAGE {
                return Err(self.refuse(format!(
                    "cannot import \"{specifier}\" (from {}): a hooks module imports its own files by relative path and \"{ALLOWED_PACKAGE}\", nothing else",
                    display(self.root, &path)
                )));
            }
            if specifier == ALLOWED_PACKAGE {
                self.scanned.specifiers.push((specifier, display(self.root, &path)));
                continue;
            }
            let (file, nested) = self.resolve(&path, &specifier)?;
            self.scanned.specifiers.push((specifier, display(self.root, &path)));
            self.visit(file, nested)?;
        }
        Ok(())
    }
}

pub(crate) fn scan(plugin: &str, root: &Path, entry: &str) -> std::result::Result<Scanned, String> {
    let real_root = crate::platform::canonicalize(root).ok();
    let mut walk = Walk {
        plugin,
        root,
        real_root,
        scanned: Scanned::default(),
        seen: HashSet::new(),
    };
    let importer = root.join("hooks").join("hooks.json");
    if !is_relative(entry) {
        return Err(walk.refuse(format!(
            "cannot import \"{entry}\" (from hooks/hooks.json): a hooks module imports its own files by relative path and \"{ALLOWED_PACKAGE}\", nothing else"
        )));
    }
    let (file, source) = walk.resolve(&importer, entry)?;
    walk.visit(file, source)?;
    Ok(walk.scanned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn plugin() -> PathBuf {
        let root = std::env::temp_dir().join(format!("hooks-scan-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(root.join("hooks")).unwrap();
        root
    }

    #[test]
    fn a_relative_module_and_its_imports_scan() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import { on } from \"claude-code\";\nimport { x } from \"./lib/helper\";\nexport function register(on: unknown) {}\n").unwrap();
        fs::create_dir_all(root.join("hooks/lib")).unwrap();
        fs::write(root.join("hooks/lib/helper.ts"), "export const x = 1;\n").unwrap();
        let scanned = scan("mod", &root, "./register.ts").expect("scan");
        assert_eq!(scanned.files.len(), 2);
        assert_eq!(scanned.specifiers.len(), 2);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_bare_specifier_is_refused() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import { z } from \"zod\";\n").unwrap();
        let error = scan("mod", &root, "./register.ts").expect_err("refused");
        assert_eq!(
            error,
            format!("mod: cannot import \"zod\" (from hooks/register.ts): a hooks module imports its own files by relative path and \"claude-code\", nothing else")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_import_through_a_reserved_name_is_refused() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import \"../.mcpb-cache/x.ts\";\n").unwrap();
        fs::create_dir_all(root.join(".mcpb-cache")).unwrap();
        fs::write(root.join(".mcpb-cache/x.ts"), "export {};\n").unwrap();
        let error = scan("mod", &root, "./register.ts").expect_err("refused");
        assert_eq!(
            error,
            "mod: cannot import \"../.mcpb-cache/x.ts\" (from hooks/register.ts): Claude Code cannot load .mcpb-cache/x.ts: it is a link, is not UTF-8, is not named like code, is over a size limit, or its path uses a name Claude Code reserves. Ask the plugin's author to fix this file or import a different one."
        );
        assert!(reserved_import("lib/__pycache__/m.js"));
        assert!(reserved_import(".0123456789abcdef.tmp"));
        assert!(!reserved_import("node_modules/x.js"));
        assert!(!reserved_import("hooks/lib.ts"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_non_code_import_is_refused() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import \"./data.json\";\n").unwrap();
        fs::write(root.join("hooks/data.json"), "{}").unwrap();
        let error = scan("mod", &root, "./register.ts").expect_err("refused");
        assert!(error.contains("is not named like code and was not loaded"), "{error}");
        assert!(error.contains(".ts, .tsx, .jsx, .js, .mjs, .cjs, .mts or .cts"), "{error}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_missing_import_names_the_root() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import \"./gone\";\n").unwrap();
        let error = scan("mod", &root, "./register.ts").expect_err("refused");
        assert!(error.contains("no such file under"), "{error}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_oversized_file_is_not_read() {
        let root = plugin();
        fs::write(root.join("hooks/big.ts"), vec![b'a'; (MAX_MODULE_FILE + 1) as usize]).unwrap();
        let error = scan("mod", &root, "./big.ts").expect_err("refused");
        assert_eq!(error, format!("mod: hooks/big.ts is over {MAX_MODULE_FILE} bytes and was not read"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_leaving_import_is_refused() {
        let root = plugin();
        fs::write(root.join("hooks/register.ts"), "import \"../../outside\";\n").unwrap();
        let error = scan("mod", &root, "./register.ts").expect_err("refused");
        assert!(error.contains("it is outside the plugin's folder"), "{error}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_js_specifier_finds_its_typescript_source() {
        let root = plugin();
        fs::write(root.join("hooks/register.js"), "import \"./helper.js\";\n").unwrap();
        fs::write(root.join("hooks/helper.ts"), "export const ok = true;\n").unwrap();
        let scanned = scan("mod", &root, "./register.js").expect("scan");
        assert!(scanned.files.iter().any(|file| file.ends_with("helper.ts")));
        fs::remove_dir_all(&root).ok();
    }
}
