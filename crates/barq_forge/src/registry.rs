//! The bundled ForgeKit command registry (`src/commands.js`), read at runtime so a new command in
//! a future bundle shows up in Barq with no Barq code change.

use crate::error::ForgeError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Prints the registry as JSON. `path` is passed as an argument, never interpolated into code.
pub const REGISTRY_DUMP_SCRIPT: &str = "import { pathToFileURL } from 'node:url';\n\
const m = await import(pathToFileURL(process.argv[1]).href);\n\
console.log(JSON.stringify({ commands: m.COMMANDS, groups: Object.entries(m.GROUPS), hidden: m.HIDDEN_COMMANDS ?? [] }));";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeFlag {
    pub flag: String,
    pub desc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeCommandSpec {
    pub name: String,
    pub group: String,
    pub summary: String,
    pub usage: String,
    /// Strict commands reject unknown flags, so Barq prompts for flags instead of guessing.
    pub strict: bool,
    pub subcommands: Vec<String>,
    pub flags: Vec<ForgeFlag>,
}

impl ForgeCommandSpec {
    /// Labs commands are experimental and hidden unless the user opts in.
    pub fn is_labs(&self) -> bool {
        self.group.starts_with("Labs")
    }
}

/// Commands that only list or detect and leave a folder without `.forge/` untouched (checked by
/// hand against bundle 2.7.0). Everything else waits for the user's consent to initialise.
const READ_ONLY_BEFORE_INIT: &[&str] = &["catalog", "guides", "stack"];

pub fn runs_without_forge_dir(name: &str, args: &[String]) -> bool {
    args.is_empty() && READ_ONLY_BEFORE_INIT.contains(&name)
}

/// The default command surface, from the owner's ForgeKit "core-10" rule (recall and remember share
/// one slot). Everything else is opt-in through `SkillProfile`.
pub const CORE_COMMANDS: &[&str] = &[
    "preflight",
    "impact",
    "verify",
    "precommit",
    "recall",
    "remember",
    "handoff",
    "decide",
    "doctor",
    "route",
    "catalog",
];

/// Which non-Labs commands the palette lists. Labs stay behind their own switch.
#[derive(Debug, Clone, Copy)]
pub enum SkillProfile<'a> {
    Core10,
    All,
    /// Core-10 plus per-command overrides: `true` lists a command, `false` hides one.
    Custom(&'a BTreeMap<String, bool>),
}

impl SkillProfile<'_> {
    fn lists(&self, name: &str) -> bool {
        let core = CORE_COMMANDS.contains(&name);
        match self {
            Self::Core10 => core,
            Self::All => true,
            Self::Custom(overrides) => overrides.get(name).copied().unwrap_or(core),
        }
    }
}

const MAX_PALETTE_MATCHES: usize = 25;

/// One generated palette row: what to run and how to show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteMatch {
    pub name: String,
    pub args: Vec<String>,
    pub label: String,
}

fn palette_label(spec: &ForgeCommandSpec, args: &[String]) -> String {
    let typed = if args.is_empty() {
        String::new()
    } else {
        format!(" {}", args.join(" "))
    };
    let summary: String = spec.summary.chars().take(80).collect();
    format!("ForgeKit: forge {}{typed} — {summary}", spec.name)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeRegistry {
    /// Group names in the registry's own order.
    pub groups: Vec<String>,
    /// Visible commands only; hidden ones are dropped at parse time.
    pub commands: Vec<ForgeCommandSpec>,
}

impl ForgeRegistry {
    pub fn parse_json(raw: &str) -> Result<Self, ForgeError> {
        let root: Value = serde_json::from_str(raw)
            .map_err(|error| ForgeError::Registry(format!("registry JSON is invalid: {error}")))?;
        let commands = root
            .get("commands")
            .and_then(Value::as_object)
            .ok_or_else(|| ForgeError::Registry("registry has no `commands` object".into()))?;
        // Array of [name, members] pairs: a JSON object would lose the registry's group order.
        let groups = root
            .get("groups")
            .and_then(Value::as_array)
            .ok_or_else(|| ForgeError::Registry("registry has no `groups` array".into()))?;
        let hidden: Vec<&str> = root
            .get("hidden")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        let mut specs = Vec::new();
        let mut group_names = Vec::new();
        for pair in groups {
            let (Some(group), Some(members)) = (
                pair.get(0).and_then(Value::as_str),
                pair.get(1).and_then(Value::as_array),
            ) else {
                return Err(ForgeError::Registry("malformed group entry".into()));
            };
            group_names.push(group.to_string());
            for name in members.iter().filter_map(Value::as_str) {
                if hidden.contains(&name) {
                    continue;
                }
                let Some(entry) = commands.get(name) else {
                    return Err(ForgeError::Registry(format!(
                        "group `{group}` lists `{name}` but the registry has no such command"
                    )));
                };
                specs.push(spec_from_entry(name, group, entry));
            }
        }
        Ok(Self {
            groups: group_names,
            commands: specs,
        })
    }

    pub fn get(&self, name: &str) -> Option<&ForgeCommandSpec> {
        self.commands.iter().find(|spec| spec.name == name)
    }

    /// Palette entries for `query`. Typing `forge ledger query --json` matches `ledger` and passes
    /// `query --json` through as arguments, which is how flags are supplied for strict commands.
    /// Labs commands only match when `labs_enabled`; `groups` (when non-empty) limits the groups;
    /// `profile` hides commands from search, but a command typed in full still matches so a hidden
    /// one is never a dead end.
    pub fn palette_matches(
        &self,
        query: &str,
        labs_enabled: bool,
        groups: &[String],
        profile: SkillProfile<'_>,
    ) -> Vec<PaletteMatch> {
        let lowered = query.trim().to_lowercase();
        let lowered = lowered
            .strip_prefix("forge")
            .map_or(lowered.as_str(), str::trim_start);
        let mut words = lowered.split_whitespace();
        let Some(needle) = words.next().filter(|word| word.len() >= 2) else {
            return Vec::new();
        };
        let args: Vec<String> = words.map(str::to_string).collect();

        let mut scored: Vec<(u8, &ForgeCommandSpec)> = self
            .commands
            .iter()
            .filter(|spec| labs_enabled || !spec.is_labs())
            .filter(|spec| groups.is_empty() || groups.contains(&spec.group))
            .filter(|spec| spec.name == needle || profile.lists(&spec.name))
            .filter_map(|spec| {
                let name = spec.name.as_str();
                let rank = if name == needle {
                    0
                } else if name.starts_with(needle) {
                    1
                } else if name.contains(needle) {
                    2
                } else if args.is_empty() && spec.summary.to_lowercase().contains(needle) {
                    3
                } else {
                    return None;
                };
                Some((rank, spec))
            })
            .collect();
        scored.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
        scored
            .into_iter()
            .take(MAX_PALETTE_MATCHES)
            .map(|(_, spec)| PaletteMatch {
                name: spec.name.clone(),
                args: args.clone(),
                label: palette_label(spec, &args),
            })
            .collect()
    }
}

fn spec_from_entry(name: &str, group: &str, entry: &Value) -> ForgeCommandSpec {
    // A bare string is a summary-only entry.
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let summary = entry
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| text("summary"));
    let subcommands = entry
        .get("subcommands")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let flags = entry
        .get("flags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(ForgeFlag {
                        flag: item.get("flag")?.as_str()?.to_string(),
                        desc: item
                            .get("desc")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    ForgeCommandSpec {
        name: name.to_string(),
        group: group.to_string(),
        summary,
        usage: text("usage"),
        strict: entry
            .get("strict")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        subcommands,
        flags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "commands": {
        "doctor": {"summary":"health-check","usage":"forge doctor [--fix]","strict":true,
                   "flags":[{"flag":"--fix","desc":"repair"}],"defaultSub":null},
        "catalog": "Start Here",
        "ledger": {"summary":"claims","subcommands":["query","add"]},
        "cortex-mcp": {"summary":"internal"},
        "dream": {"summary":"labs thing"}
      },
      "groups": [["Core",["doctor","catalog","cortex-mcp"]],["Memory",["ledger"]],["Labs (experimental)",["dream"]]],
      "hidden": ["cortex-mcp"]
    }"#;

    #[test]
    fn parses_objects_and_bare_string_entries_and_drops_hidden() {
        let registry = ForgeRegistry::parse_json(SAMPLE).expect("sample parses");
        let names: Vec<_> = registry.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["doctor", "catalog", "ledger", "dream"]);
        assert_eq!(registry.get("catalog").unwrap().summary, "Start Here");
        let doctor = registry.get("doctor").unwrap();
        assert!(doctor.strict);
        assert_eq!(doctor.flags[0].flag, "--fix");
        assert_eq!(
            registry.get("ledger").unwrap().subcommands,
            ["query", "add"]
        );
        assert!(registry.get("dream").unwrap().is_labs());
        assert!(!doctor.is_labs());
    }

    #[test]
    fn a_group_member_missing_from_commands_is_an_error_not_a_silent_gap() {
        let raw = r#"{"commands":{},"groups":[["Core",["ghost"]]],"hidden":[]}"#;
        assert!(matches!(
            ForgeRegistry::parse_json(raw),
            Err(ForgeError::Registry(_))
        ));
    }

    #[test]
    fn malformed_json_is_a_typed_error() {
        assert!(matches!(
            ForgeRegistry::parse_json("not json"),
            Err(ForgeError::Registry(_))
        ));
    }

    #[test]
    fn palette_ranks_exact_then_prefix_then_contains_and_passes_args_through() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        let hits =
            registry.palette_matches("forge ledger query --json", false, &[], SkillProfile::All);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (hits[0].name.as_str(), hits[0].args.clone()),
            ("ledger", vec!["query".to_string(), "--json".to_string()])
        );
        assert!(hits[0].label.contains("forge ledger query --json"));

        let names = |query: &str| -> Vec<String> {
            registry
                .palette_matches(query, false, &[], SkillProfile::All)
                .into_iter()
                .map(|m| m.name)
                .collect()
        };
        assert_eq!(names("doc"), ["doctor"]);
        assert_eq!(
            names("claims"),
            ["ledger"],
            "matches the summary when no args are typed"
        );
        assert!(names("d").is_empty(), "one character is too broad");
        assert!(names("").is_empty());
    }

    #[test]
    fn labs_and_group_filters_apply_to_palette_matches() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        assert!(
            registry
                .palette_matches("dream", false, &[], SkillProfile::All)
                .is_empty()
        );
        assert_eq!(
            registry
                .palette_matches("dream", true, &[], SkillProfile::All)
                .len(),
            1
        );
        let only_core = vec!["Core".to_string()];
        assert!(
            registry
                .palette_matches("ledger", false, &only_core, SkillProfile::All)
                .is_empty()
        );
        assert_eq!(
            registry
                .palette_matches("doctor", false, &only_core, SkillProfile::All)
                .len(),
            1
        );
    }

    fn names(registry: &ForgeRegistry, query: &str, profile: SkillProfile<'_>) -> Vec<String> {
        registry
            .palette_matches(query, true, &[], profile)
            .into_iter()
            .map(|hit| hit.name)
            .collect()
    }

    #[test]
    fn core_profile_lists_only_core_commands_and_all_lists_the_rest() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        let core = names(&registry, "doctor", SkillProfile::Core10);
        assert_eq!(core, ["doctor"]);
        assert!(names(&registry, "claims", SkillProfile::Core10).is_empty());
        assert_eq!(names(&registry, "claims", SkillProfile::All), ["ledger"]);
    }

    #[test]
    fn a_command_typed_in_full_still_matches_when_the_profile_hides_it() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        assert!(names(&registry, "ledg", SkillProfile::Core10).is_empty());
        assert_eq!(names(&registry, "ledger", SkillProfile::Core10), ["ledger"]);
        assert_eq!(
            names(&registry, "forge ledger query", SkillProfile::Core10),
            ["ledger"]
        );
    }

    #[test]
    fn custom_profile_starts_from_core_and_applies_overrides_both_ways() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        let none = BTreeMap::new();
        assert_eq!(
            names(&registry, "doctor", SkillProfile::Custom(&none)),
            ["doctor"]
        );
        assert!(names(&registry, "ledg", SkillProfile::Custom(&none)).is_empty());

        let overrides =
            BTreeMap::from([("ledger".to_string(), true), ("doctor".to_string(), false)]);
        let custom = SkillProfile::Custom(&overrides);
        assert_eq!(names(&registry, "ledg", custom), ["ledger"]);
        assert!(names(&registry, "doct", custom).is_empty());
    }

    #[test]
    fn labs_stay_hidden_under_the_all_profile_without_the_labs_switch() {
        let registry = ForgeRegistry::parse_json(SAMPLE).unwrap();
        assert!(
            registry
                .palette_matches("dream", false, &[], SkillProfile::All)
                .is_empty()
        );
    }

    #[test]
    fn only_listing_commands_run_before_forge_is_initialised() {
        assert!(runs_without_forge_dir("catalog", &[]));
        assert!(runs_without_forge_dir("guides", &[]));
        assert!(!runs_without_forge_dir("catalog", &["--write".to_string()]));
        for writer in ["doctor", "init", "sync", "ledger", "verify"] {
            assert!(
                !runs_without_forge_dir(writer, &[]),
                "{writer} must wait for consent"
            );
        }
    }

    #[tokio::test]
    async fn real_bundle_registry_has_106_visible_commands_in_seven_groups() {
        let Some(bundle) = crate::resolve_bundled_forgekit_dir(Some(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/forgekit"),
        )) else {
            panic!("bundled ForgeKit missing from the repo");
        };
        let options = crate::ForgeDiscoveryOptions {
            explicit_resource_dir: Some(bundle),
            ..Default::default()
        };
        let Ok(client) = crate::ForgeClient::discover_with_options(options) else {
            eprintln!("skipped: Node.js >=22 not available");
            return;
        };
        let registry = client.load_registry().await.expect("registry loads");
        assert_eq!(registry.commands.len(), 106);
        assert_eq!(registry.groups.len(), 7);
        assert_eq!(registry.groups[0], "Core");
        assert_eq!(registry.commands.iter().filter(|c| c.is_labs()).count(), 24);
        assert_eq!(registry.commands.iter().filter(|c| c.strict).count(), 32);
        assert!(
            registry.get("cortex-mcp").is_none(),
            "hidden command must not be listed"
        );
        assert!(registry.get("doctor").is_some());
    }
}
