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
///
/// Skills live in `global/tools/<name>/SKILL.md`; each command ships a `global/commands/skills/<name>`
/// folder. The top-level `skills/` folder only holds 3 internal skills, so counting it understated
/// the catalog.
pub fn discover_forge_catalog(bundle_root: &Path) -> ForgeCatalog {
    let mut hidden = hidden_command_names(bundle_root);
    // `help` ships a skill folder but is the registry's own listing, not one of its 106 commands.
    hidden.push("help".to_string());
    let mut commands = scan_entries(bundle_root, "global/commands/skills", "command");
    commands.retain(|entry| !hidden.contains(&entry.name));
    ForgeCatalog {
        skills: scan_entries(bundle_root, "global/tools", "skill"),
        crew: scan_entries(bundle_root, "global/crew", "crew"),
        guards: scan_entries(bundle_root, "global/guards", "guard"),
        commands,
    }
}

/// Reads `export const HIDDEN_COMMANDS = ["a", "b"]` from the registry source. Hidden commands
/// have a skill folder but are not user commands; if the declaration moves, the real-bundle test
/// below fails instead of the count silently drifting.
fn hidden_command_names(bundle_root: &Path) -> Vec<String> {
    let Ok(source) = std::fs::read_to_string(bundle_root.join("src").join("commands.js")) else {
        return Vec::new();
    };
    let Some(start) = source.find("export const HIDDEN_COMMANDS") else {
        return Vec::new();
    };
    let rest = &source[start..];
    let (Some(open), Some(close)) = (rest.find('['), rest.find(']')) else {
        return Vec::new();
    };
    rest[open + 1..close]
        .split(',')
        .map(|name| name.trim().trim_matches(['"', '\'']).to_string())
        .filter(|name| !name.is_empty())
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_bundle_catalog_counts_the_full_inventory() {
        let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/forgekit");
        let catalog = discover_forge_catalog(&bundle);
        assert_eq!(catalog.skills.len(), 57);
        assert_eq!(catalog.crew.len(), 8);
        assert_eq!(catalog.guards.len(), 22);
        assert_eq!(catalog.commands.len(), 106);
        assert!(
            catalog
                .commands
                .iter()
                .all(|entry| entry.name != "cortex-mcp")
        );
    }
}
