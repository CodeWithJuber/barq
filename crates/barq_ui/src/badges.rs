use gpui::{IntoElement, ParentElement as _, RenderOnce, Styled, Window, div, px, rgb};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum BadgeVerifyVerdict {
    Pass,
    Fail,
    Incomplete,
    NotConfigured,
}

impl BadgeVerifyVerdict {
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_uppercase().as_str() {
            "PASS" => Self::Pass,
            "FAIL" => Self::Fail,
            "INCOMPLETE" => Self::Incomplete,
            _ => Self::NotConfigured,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::Incomplete => "INCOMPLETE",
            Self::NotConfigured => "NOT_CONFIGURED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, gpui::IntoElement)]
pub struct GovernanceBadgeView {
    pub verdict: BadgeVerifyVerdict,
    pub lean_warning: bool,
    pub detail: Option<String>,
}

impl GovernanceBadgeView {
    pub fn new(verdict: BadgeVerifyVerdict, lean_warning: bool, detail: Option<String>) -> Self {
        Self {
            verdict,
            lean_warning,
            detail,
        }
    }

    pub fn verdict_color_hex(&self) -> u32 {
        match self.verdict {
            BadgeVerifyVerdict::Pass => 0x2ea043,
            BadgeVerifyVerdict::Fail => 0xf85149,
            BadgeVerifyVerdict::Incomplete => 0xd29922,
            BadgeVerifyVerdict::NotConfigured => 0x8b949e,
        }
    }

    pub fn summary_text(&self) -> String {
        let mut summary = format!("verify={}", self.verdict.label());
        if self.lean_warning {
            summary.push_str(" | LEAN: scope creep");
        }
        if let Some(detail) = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
        {
            summary.push_str(" | ");
            summary.push_str(detail);
        }
        summary
    }
}

impl RenderOnce for GovernanceBadgeView {
    fn render(self, _window: &mut Window, _cx: &mut gpui::App) -> impl IntoElement {
        let verdict_color = self.verdict_color_hex();
        let verdict_label = format!("verify={}", self.verdict.label());

        let mut row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(999.0))
                .bg(rgb(verdict_color))
                .text_color(rgb(0xffffff))
                .child(verdict_label),
        );

        if self.lean_warning {
            row = row.child(
                div()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(999.0))
                    .bg(rgb(0xd29922))
                    .text_color(rgb(0x16181d))
                    .child("LEAN: scope creep"),
            );
        }

        if let Some(detail) = self
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
        {
            row = row.child(div().text_color(rgb(0x8b949e)).child(detail.to_string()));
        }

        row
    }
}
