//! `TrafficBadge.tsx`: "↓ 1.2 KB/s", with the total received as its tooltip, or a loading
//! connection's "↓ …" with none. Its own view, so a rate change re-renders only the badge.

use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, SharedString, Window, div, px};
use treeterm_core::traffic::{format_bytes, format_rate};
use treeterm_model::traffic::{Reading, TrafficMeter};

use crate::theme::colors;

pub struct TrafficBadge {
    meter: Entity<TrafficMeter>,
    id: SharedString,
}

impl TrafficBadge {
    pub fn new(
        meter: Entity<TrafficMeter>,
        id: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&meter, |_, _, cx| cx.notify()).detach();
        Self {
            meter,
            id: id.into(),
        }
    }
}

impl Render for TrafficBadge {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let badge = div()
            .id(self.id.clone())
            .flex_shrink_0()
            .text_size(px(crate::ui::SMALL))
            .font_weight(gpui_kit::FontWeight::NORMAL)
            // `font-variant-numeric: tabular-nums`: the rate does not jitter as it changes.
            .font_features(gpui_kit::FontFeatures(std::sync::Arc::new(vec![(
                "tnum".into(),
                1,
            )])))
            .whitespace_nowrap()
            .text_color(colors(cx).text_secondary);
        match self.meter.read(cx).reading() {
            Reading::Loading => badge.child("↓ …"),
            Reading::Ready(rate) => {
                let total = format_bytes(rate.total_bytes);
                badge
                    .child(format!("↓ {}", format_rate(rate.bytes_per_sec)))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(total.clone()).build(window, cx)
                    })
            }
        }
    }
}
