use barq_forge::{GuardMode, GuardRegistry, GuardSpec};
use gpui::{ReadGlobal, ScrollHandle, prelude::*};
use settings::{BarqGuardMode, SettingsStore};
use ui::{ContextMenu, Divider, PopoverMenu, prelude::*};

use crate::SettingsWindow;

/// One row per guard in the bundled ForgeKit, so a guard added by a newer bundle appears here
/// without a Barq change.
pub(crate) fn render_forge_guards_page(
    _settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let rows: Vec<AnyElement> = match GuardRegistry::bundled() {
        Some(registry) => {
            let modes = user_modes(cx);
            registry
                .guards
                .iter()
                .enumerate()
                .flat_map(|(index, guard)| {
                    let mode = modes.get(guard.id.as_str()).copied().unwrap_or_default();
                    let mut elements = vec![render_guard_row(guard, mode)];
                    if index + 1 < registry.guards.len() {
                        elements.push(Divider::horizontal().into_any_element());
                    }
                    elements
                })
                .collect()
        }
        None => vec![
            Label::new("The bundled ForgeKit guard list was not found, so no guard can be listed.")
                .color(Color::Muted)
                .into_any_element(),
        ],
    };

    v_flex()
        .id("forge-guards-page")
        .min_w_0()
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
        .child(Label::new("Guards"))
        .child(
            Label::new(
                "Block enforces a guard as ForgeKit ships it. Warn reports a block without stopping the agent. Off skips the guard. Turning a hard guard down shows in the status strip.",
            )
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(v_flex().mt_4().children(rows))
        .into_any_element()
}

fn user_modes(cx: &App) -> std::collections::BTreeMap<String, GuardMode> {
    SettingsStore::global(cx)
        .raw_user_settings()
        .and_then(|user| user.content.barq.as_ref())
        .and_then(|barq| barq.forgekit_guards.as_ref())
        .into_iter()
        .flatten()
        .map(|(id, mode)| (id.clone(), from_setting(*mode)))
        .collect()
}

fn from_setting(mode: BarqGuardMode) -> GuardMode {
    match mode {
        BarqGuardMode::Block => GuardMode::Block,
        BarqGuardMode::Warn => GuardMode::Warn,
        BarqGuardMode::Off => GuardMode::Off,
    }
}

fn render_guard_row(guard: &GuardSpec, mode: GuardMode) -> AnyElement {
    let scope = match &guard.matcher {
        Some(matcher) => format!("{} on {matcher}", guard.event),
        None => guard.event.clone(),
    };
    let kind = if guard.hard { "Hard guard" } else { "Guard" };
    let id: SharedString = guard.id.clone().into();

    h_flex()
        .my_3()
        .min_w_0()
        .justify_between()
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .child(Label::new(id.clone()))
                .child(
                    Label::new(format!("{kind} · {scope}"))
                        .size(LabelSize::Small)
                        .color(if guard.hard {
                            Color::Warning
                        } else {
                            Color::Muted
                        }),
                ),
        )
        .child(
            PopoverMenu::new(SharedString::from(format!("guard-mode-{id}")))
                .trigger(
                    Button::new(
                        SharedString::from(format!("guard-mode-trigger-{id}")),
                        mode.as_str(),
                    )
                    .tab_index(0_isize)
                    .style(ButtonStyle::Outlined)
                    .size(ButtonSize::Medium)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
                )
                .menu(move |window, cx| {
                    let id = id.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        [GuardMode::Block, GuardMode::Warn, GuardMode::Off]
                            .into_iter()
                            .fold(menu, |menu, mode| {
                                let id = id.clone();
                                menu.entry(mode.as_str(), None, move |_, cx| {
                                    save_mode(&id, mode, cx);
                                })
                            })
                    }))
                })
                .anchor(gpui::Anchor::TopRight),
        )
        .into_any_element()
}

/// `block` is the default, so choosing it removes the key instead of writing a no-op entry.
fn save_mode(id: &str, mode: GuardMode, cx: &mut App) {
    let id = id.to_string();
    SettingsStore::global(cx).update_settings_file(<dyn fs::Fs>::global(cx), move |settings, _| {
        let guards = settings
            .barq
            .get_or_insert_default()
            .forgekit_guards
            .get_or_insert_default();
        match mode {
            GuardMode::Block => {
                guards.remove(&id);
            }
            GuardMode::Warn => {
                guards.insert(id.clone(), BarqGuardMode::Warn);
            }
            GuardMode::Off => {
                guards.insert(id.clone(), BarqGuardMode::Off);
            }
        }
    });
}
