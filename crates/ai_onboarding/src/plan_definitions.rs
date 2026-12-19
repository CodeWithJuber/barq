use gpui::{IntoElement, ParentElement};
use ui::{List, ListBulletItem};

/// Centralized definitions for Barq AI capabilities
pub struct PlanDefinitions;

impl PlanDefinitions {
    pub fn free_plan(&self) -> impl IntoElement {
        List::new()
            .child(ListBulletItem::new(
                "Mizan AI agent (auto, auto_edits, ask, plan)",
            ))
            .child(ListBulletItem::new(
                "Bundled ForgeKit v2.7.0 guards & cortex MCP",
            ))
            .child(ListBulletItem::new("BYO-key providers & local models"))
    }

    pub fn sign_in_upsell(&self) -> impl IntoElement {
        self.free_plan()
    }

    pub fn pro_trial(&self, _period: bool) -> impl IntoElement {
        self.free_plan()
    }

    pub fn pro_plan(&self) -> impl IntoElement {
        self.free_plan()
    }

    pub fn business_plan(&self) -> impl IntoElement {
        self.free_plan()
    }

    pub fn vip_plan(&self) -> impl IntoElement {
        self.free_plan()
    }

    pub fn student_plan(&self) -> impl IntoElement {
        self.free_plan()
    }
}
