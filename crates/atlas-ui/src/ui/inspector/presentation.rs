use super::*;

impl App {
    pub(in crate::ui::inspector) fn render_presentation_preview(
        &mut self,
        muted: Hsla,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let Some(PreviewResult::Presentation { slides, truncated }) =
            self.state.preview.results.get(&tab)
        else {
            return div().into_any_element();
        };
        let mut col = v_flex()
            .flex_1()
            .min_h(px(0.))
            .gap_3()
            .overflow_y_scrollbar()
            .items_center()
            .p_2()
            .text_sm();
        for (i, slide) in slides.iter().enumerate() {
            let title = if slide.title.is_empty() {
                format!("Slide {}", i + 1)
            } else {
                slide.title.clone()
            };
            let mut card = v_flex()
                .gap_2()
                .w_full()
                .max_w(px(520.))
                .min_w(px(0.))
                .min_h(px(220.))
                .p_4()
                .bg(gpui::white())
                .text_color(gpui::black())
                .rounded(px(4.))
                .border_1()
                .border_color(muted.opacity(0.25))
                .raised_surface();
            card = card.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_color(muted)
                    .text_xs()
                    .child(format!("Slide {}", i + 1)),
            );
            card = card.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title),
            );
            for line in &slide.body {
                card = card.child(
                    h_flex()
                        .w_full()
                        .min_w(px(0.))
                        .gap_2()
                        .child("•")
                        .child(div().min_w(px(0.)).child(line.clone())),
                );
            }
            col = col.child(card);
        }
        if *truncated {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(rust_i18n::t!("preview_truncated")),
            );
        }
        col.into_any_element()
    }
}
