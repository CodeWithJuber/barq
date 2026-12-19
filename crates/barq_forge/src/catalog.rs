use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeCatalogEntry {
    pub name: String,
    pub category: String,
    pub relative_path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeCatalog {
    pub skills: Vec<ForgeCatalogEntry>,
    pub crew: Vec<ForgeCatalogEntry>,
    pub guards: Vec<ForgeCatalogEntry>,
    pub commands: Vec<ForgeCatalogEntry>,
}

/// Discovers bundled ForgeKit skills, crew definitions, native guards, and commands read-only.
pub fn discover_forge_catalog(bundle_root: &Path) -> ForgeCatalog {
    ForgeCatalog {
        skills: scan_entries(bundle_root, "skills", "skill"),
        crew: scan_entries(bundle_root, "global/crew", "crew"),
        guards: scan_entries(bundle_root, "global/guards", "guard"),
        commands: scan_entries(bundle_root, "global/commands", "command"),
    }
}

fn scan_entries(bundle_root: &Path, subdir: &str, category: &str) -> Vec<ForgeCatalogEntry> {
    let target = bundle_root.join(subdir);
    let Ok(entries) = std::fs::read_dir(&target) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let clean_name = name
            .strip_suffix(".md")
            .or_else(|| name.strip_suffix(".sh"))
            .or_else(|| name.strip_suffix(".js"))
            .unwrap_or(&name)
            .to_string();
        items.push(ForgeCatalogEntry {
            name: clean_name,
            category: category.to_string(),
            relative_path: format!("{subdir}/{name}"),
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    items
}
