use super::*;

impl App {
    pub(in crate::ui::inspector) fn render_document_preview(&mut self, muted: Hsla) -> AnyElement {
        let tab = self.state.focused_tile;
        let Some(PreviewResult::Document {
            title,
            blocks,
            truncated,
        }) = self.state.preview.results.get(&tab)
        else {
            return div().into_any_element();
        };
        let mut page = v_flex()
            .gap_3()
            .p_4()
            .w_full()
            .max_w(px(560.))
            .min_w(px(0.))
            .min_h(px(720.))
            .bg(gpui::white())
            .text_color(gpui::black())
            .rounded(px(3.))
            .border_1()
            .border_color(muted.opacity(0.25))
            .raised_surface()
            .text_sm();
        if !title.is_empty() {
            page = page.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_lg()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title.clone()),
            );
        }
        for (i, block) in blocks.iter().take(200).enumerate() {
            let is_heading =
                i == 0 && title.is_empty() || block.len() < 80 && !block.ends_with('.');
            page = page.child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .when(is_heading, |s| {
                        s.font_weight(gpui::FontWeight::SEMIBOLD).text_lg()
                    })
                    .child(block.clone()),
            );
        }
        if *truncated {
            page = page.child(div().text_xs().text_color(muted).child("Preview truncado"));
        }
        div()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scrollbar()
            .child(v_flex().w_full().items_center().p_3().child(page))
            .into_any_element()
    }
}
