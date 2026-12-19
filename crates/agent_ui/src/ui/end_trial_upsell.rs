use std::sync::Arc;

use ai_onboarding::{AgentPanelOnboardingCard, PlanDefinitions};
use gpui::{AnyElement, App, IntoElement, RenderOnce, Window};
use ui::{Tooltip, prelude::*};

#[derive(IntoElement, RegisterComponent)]
pub struct EndTrialUpsell {
    dismiss_upsell: Arc<dyn Fn(&mut Window, &mut App)>,
}

impl EndTrialUpsell {
    pub fn new(dismiss_upsell: Arc<dyn Fn(&mut Window, &mut App)>) -> Self {
        Self { dismiss_upsell }
    }
}

impl RenderOnce for EndTrialUpsell {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        AgentPanelOnboardingCard::new()
            .child(Headline::new("Mizan AI (Local-First)"))
            .child(
                Label::new(
                    "Barq runs on Mizan AI and BYO-key providers with no subscription required.",
                )
                .color(Color::Muted)
                .mb_2(),
            )
            .child(PlanDefinitions.free_plan())
            .child(
                Button::new("cta-button", "Open Settings")
                    .full_width()
                    .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(Box::new(zed_actions::OpenSettings), cx);
                    }),
            )
            .child(
                h_flex().absolute().top_4().right_4().child(
                    IconButton::new("dismiss_onboarding", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Dismiss"))
                        .on_click({
                            let callback = self.dismiss_upsell.clone();
                            move |_, window, cx| callback(window, cx)
                        }),
                ),
            )
    }
}

impl Component for EndTrialUpsell {
    fn scope() -> ComponentScope {
        ComponentScope::Onboarding
    }

    fn name() -> &'static str {
        "End of Trial Upsell Banner"
    }

    fn sort_name() -> &'static str {
        "End of Trial Upsell Banner"
    }

    fn description() -> &'static str {
        "A banner shown in the agent panel when a user's trial has ended, \
        inviting them to upgrade to a paid plan to continue using the agent."
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        v_flex()
            .child(EndTrialUpsell {
                dismiss_upsell: Arc::new(|_, _| {}),
            })
            .into_any_element()
    }
}
