use super::*;

impl App {
    pub(in crate::ui::inspector) fn render_markdown_preview(
        &mut self,
        _muted: Hsla,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let source = match self.state.preview.results.get(&tab) {
            Some(PreviewResult::Markdown { source, .. }) => source.clone(),
            _ => return div().into_any_element(),
        };
        let (smooth_ease, smooth_boost) =
            crate::app::scroll_smooth_params(self.state.settings.scroll_smoothness);

        v_flex()
            .flex_1()
            .min_h(px(0.))
            .child(
                div()
                    .id("inspector-md")
                    .group("preview-surface")
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        gpui_component::text::TextView::markdown(
                            gpui::SharedString::from(format!("preview-md-{:?}", tab)),
                            source.clone(),
                        )
                        .selectable(true)
                        .scrollable(true)
                        .scroll_smooth(smooth_ease, smooth_boost)
                        .h_full()
                        .p_0(),
                    )
                    .child(self.render_floating_preview_controls(
                        PreviewKind::Markdown,
                        Some(source),
                        cx,
                    )),
            )
            .into_any_element()
    }
}
