//! Command-palette entries generated from the bundled ForgeKit registry.
//!
//! Typing `forge`, a command name or part of its summary lists matching commands; text after the
//! name is passed to the command as arguments (that is how flags are given to strict commands).

use barq_forge::{ForgeRegistry, GuardMode, GuardPolicy, GuardRegistry, SkillProfile};
use command_palette_hooks::{CommandInterceptItem, GlobalCommandPaletteExtras};
use gpui::{Action, App, Global};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Run a bundled ForgeKit command by name; arguments are passed through unchanged.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = barq)]
#[serde(deny_unknown_fields)]
pub struct RunForgeCommand {
    pub name: String,
    #[serde(default)]
    pub args: Vec<String>,
}

struct LoadedRegistry(Arc<ForgeRegistry>);

impl Global for LoadedRegistry {}

/// Commands with a dedicated Barq action that also updates the Cockpit; the palette dispatches
/// that action instead of the generic runner when no arguments were typed.
fn native_action(name: &str) -> Option<Box<dyn Action>> {
    Some(match name {
        "doctor" => Box::new(barq_ui::ForgeDoctor),
        "verify" => Box::new(barq_ui::ForgeVerify),
        "preflight" => Box::new(barq_ui::ForgePreflight),
        "substrate" => Box::new(barq_ui::ForgeSubstrate),
        "impact" => Box::new(barq_ui::ForgeImpact),
        _ => return None,
    })
}

pub fn install_forge_palette(registry: ForgeRegistry, cx: &mut App) {
    cx.set_global(LoadedRegistry(Arc::new(registry)));
    GlobalCommandPaletteExtras::set(cx, |query, _workspace, cx| {
        let Some(loaded) = cx.try_global::<LoadedRegistry>() else {
            return Vec::new();
        };
        let registry = loaded.0.clone();
        let PaletteSettings {
            labs_enabled,
            groups,
            profile,
            overrides,
        } = palette_settings(cx);
        let profile = match profile {
            settings::BarqSkillProfile::Core10 => SkillProfile::Core10,
            settings::BarqSkillProfile::All => SkillProfile::All,
            settings::BarqSkillProfile::Custom => SkillProfile::Custom(&overrides),
        };
        registry
            .palette_matches(query, labs_enabled, &groups, profile)
            .into_iter()
            .map(|hit| {
                let action = if hit.args.is_empty() {
                    native_action(&hit.name)
                } else {
                    None
                }
                .unwrap_or_else(|| {
                    Box::new(RunForgeCommand {
                        name: hit.name.clone(),
                        args: hit.args.clone(),
                    })
                });
                CommandInterceptItem {
                    action,
                    string: hit.label,
                    positions: Vec::new(),
                }
            })
            .collect()
    });
}

/// The user's per-guard modes over the bundled guard list. Without a bundle or a settings store
/// every guard stays on `block`, the safe default.
pub fn guard_policy(cx: &App) -> GuardPolicy {
    let (Some(registry), Some(store)) = (
        GuardRegistry::bundled(),
        cx.try_global::<settings::SettingsStore>(),
    ) else {
        return GuardPolicy::default();
    };
    let user = store
        .raw_user_settings()
        .and_then(|user| user.content.barq.as_ref())
        .and_then(|barq| barq.forgekit_guards.as_ref());
    let modes = user
        .into_iter()
        .flatten()
        .map(|(id, mode)| {
            let mode = match mode {
                settings::BarqGuardMode::Block => GuardMode::Block,
                settings::BarqGuardMode::Warn => GuardMode::Warn,
                settings::BarqGuardMode::Off => GuardMode::Off,
            };
            (id.clone(), mode)
        })
        .collect();
    GuardPolicy::resolve(registry, &modes, None)
}

/// Keeps the Cockpit's guard policy equal to the settings, now and on every change.
pub fn sync_guard_policy(cx: &mut App) {
    barq_ui::update_cockpit_guard_policy(cx, guard_policy(cx));
    cx.observe_global::<settings::SettingsStore>(|cx| {
        barq_ui::update_cockpit_guard_policy(cx, guard_policy(cx));
    })
    .detach();
}

#[derive(Default)]
struct PaletteSettings {
    labs_enabled: bool,
    groups: Vec<String>,
    profile: settings::BarqSkillProfile,
    overrides: BTreeMap<String, bool>,
}

fn palette_settings(cx: &App) -> PaletteSettings {
    let Some(store) = cx.try_global::<settings::SettingsStore>() else {
        return PaletteSettings::default();
    };
    let user = store
        .raw_user_settings()
        .and_then(|user| user.content.barq.as_ref());
    let defaults = store.raw_default_settings().barq.as_ref();
    PaletteSettings {
        labs_enabled: user
            .and_then(|barq| barq.forgekit_labs_enabled)
            .or_else(|| defaults.and_then(|barq| barq.forgekit_labs_enabled))
            .unwrap_or(false),
        groups: user
            .and_then(|barq| barq.forgekit_palette_groups.clone())
            .or_else(|| defaults.and_then(|barq| barq.forgekit_palette_groups.clone()))
            .unwrap_or_default(),
        profile: user
            .and_then(|barq| barq.forgekit_skill_profile)
            .or_else(|| defaults.and_then(|barq| barq.forgekit_skill_profile))
            .unwrap_or_default(),
        overrides: user
            .and_then(|barq| barq.forgekit_skills_enabled.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_commands_keep_their_cockpit_actions() {
        for name in ["doctor", "verify", "preflight", "substrate", "impact"] {
            assert!(native_action(name).is_some(), "{name}");
        }
        assert!(native_action("ledger").is_none());
    }
}
