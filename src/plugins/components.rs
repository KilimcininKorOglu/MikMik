use super::*;
use crate::plugin_containment::{Anchor, named_path};
use indexmap::IndexMap;

impl InstallCatalogs {
    pub(crate) fn declarations<'a>(&'a mut self, id: &str, record: &'a Value) -> Option<&'a Value> {
        let (_, market) = id.rsplit_once('@')?;
        match approved_declarations(market, record, || self.lookup(id).map(|(_, live)| live))? {
            Approved::Live(entry) | Approved::Pinned(entry) => Some(entry),
        }
    }
}

pub(crate) fn conflicts(entry: &Value) -> bool {
    entry.get("strict") == Some(&Value::Bool(false)) && ["commands", "agents", "skills", "hooks", "outputStyles", "themes", "syntaxHighlighting"]
        .iter().any(|key| entry.get(*key).is_some_and(|v| !v.is_null()))
}

pub(crate) struct Components<'a> {
    pub name: &'a str,
    pub id: &'a str,
    pub root: &'a Path,
    pub manifest: Option<&'a Value>,
    pub entry: Option<&'a Value>,
}

fn paths(value: &Value) -> impl Iterator<Item = &str> {
    value.as_str().into_iter().chain(value.as_array().into_iter().flatten().filter_map(Value::as_str))
}

impl Components<'_> {
    fn declared<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.manifest.into_iter().chain(self.entry).filter_map(move |doc| doc.get(kind))
    }

    pub(crate) fn skill_paths(&self) -> impl Iterator<Item = &str> {
        self.declared("skills").flat_map(paths)
    }

    // A marketplace at the plugin root partitions one copy among its entries.
    // Its list narrows discovery; it cannot grant access to another folder.
    pub(crate) fn selected_skills(&self, folders: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let declaration = self.entry?;
        let source = declaration.get("relativeSource").or_else(|| declaration.get("source"))?.as_str()?;
        if !matches!(source, "." | "./") { return None; }
        let file = self.root.join(".claude-plugin/marketplace.json");
        if !file.is_file() { return None; }
        let anchor = Anchor::plugin(self.root);
        named_path(&anchor, self.root, &file).ok()?;
        let catalog = config::read_json_cached(&file)?;
        let entry = catalog["plugins"].as_array()?.iter().find(|item| item["name"] == self.name)?;
        let default = self.root.join("skills");
        let mut selected = indexmap::IndexSet::new();
        for relative in paths(&entry["skills"]) {
            let Some((path, _)) = crate::plugin_hooks::contained(self.root, relative) else { continue };
            if (folders.contains(&path) || (path.parent() == Some(default.as_path()) && folders.contains(&default)))
                && named_path(&anchor, self.root, &path).is_ok() && path.is_dir()
            {
                selected.insert(path);
            }
        }
        (!selected.is_empty()).then(|| selected.into_iter().collect())
    }

    pub(crate) fn markdown(&self, kind: &str) -> IndexMap<PathBuf, String> {
        let anchor = Anchor::plugin(self.root);
        let mut files = IndexMap::new();
        let mut add = |path: PathBuf, alias: Option<&str>| {
            if named_path(&anchor, self.root, &path).is_err() { return; }
            let mut file = |path: PathBuf| {
                let agent_dir = kind == "agents" && path.is_dir();
                let candidate = if agent_dir { path.join("AGENT.md") } else { path };
                if candidate.extension().is_none_or(|ext| ext != "md") || named_path(&anchor, self.root, &candidate).is_err() || !candidate.is_file() { return; }
                let base = if agent_dir { candidate.parent().unwrap() } else { &candidate };
                let Some(name) = alias.or_else(|| base.file_stem()?.to_str()) else { return };
                let name = name.to_string();
                files.entry(candidate).or_insert(name);
            };
            if path.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(path).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
                entries.sort_unstable();
                for entry in entries { file(entry); }
            } else {
                file(path);
            }
        };
        // Only plugin.json shadows the conventional commands/ and agents/.
        // The marketplace adds paths after those from the plugin itself.
        if self.manifest.and_then(|doc| doc.get(kind)).is_none() {
            add(self.root.join(kind), None);
        }
        for value in self.declared(kind) {
            for relative in paths(value) {
                if let Some((path, _)) = crate::plugin_hooks::contained(self.root, relative) { add(path, None); }
            }
            if kind == "commands" {
                for (name, command) in value.as_object().into_iter().flatten() {
                    if let Some((path, _)) = command["source"].as_str().and_then(|rel| crate::plugin_hooks::contained(self.root, rel)) {
                        add(path, Some(name));
                    }
                }
            }
        }
        files
    }
}
