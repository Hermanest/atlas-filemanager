use super::*;

impl App {
    /// Flexible image stage; transparent pixels use the quiet theme surface.
    pub(in crate::ui::inspector) fn render_image_preview(
        &mut self,
        muted: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let source = match self.state.preview.results.get(&tab) {
            Some(PreviewResult::Image {
                original_width,
                original_height,
                ..
            }) => (*original_width, *original_height),
            Some(PreviewResult::Pdf { width, height, .. }) => (*width, *height),
            _ => return div().into_any_element(),
        };
        let Some(texture) = self.focused_preview_texture() else {
            return div()
                .flex_1()
                .text_color(muted)
                .child(rust_i18n::t!("inspector_loading").to_string())
                .into_any_element();
        };
        let state = self.preview_view_for_focused();
        let geometry = state
            .viewport
            .map(|viewport| crate::ui::preview_image::ImageGeometry::new(viewport, source, state));
        let percent = geometry.map_or(100., |g| g.scale * 100.);
        let fg = cx.theme().foreground;
        let well = layer_color(cx.theme().background, -0.015, 1.0);
        let fit = gpui_component::button::Button::new("preview-zoom-fit")
            .small()
            .compact()
            .ghost()
            .tooltip(rust_i18n::t!("inspector_preview_zoom_fit").to_string())
            .child(
                gpui_component::Icon::new(gpui_component::IconName::Frame)
                    .with_size(gpui_component::Size::Small)
                    .text_color(fg),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.process_actions(vec![Action::PreviewZoomFit]);
                cx.notify();
            }))
            .map(|button| {
                accessible_button(
                    "preview-zoom-fit",
                    rust_i18n::t!("inspector_preview_zoom_fit").to_string(),
                    button,
                )
            });
        let actual = gpui_component::button::Button::new("preview-zoom-actual")
            .small()
            .compact()
            .ghost()
            .label("1:1")
            .tooltip(rust_i18n::t!("inspector_actual_size").to_string())
            .on_click(cx.listener(move |this, _, _, cx| {
                let state = this
                    .preview_view
                    .entry(this.state.focused_tile)
                    .or_default();
                if let Some(viewport) = state.viewport {
                    let geometry =
                        crate::ui::preview_image::ImageGeometry::new(viewport, source, *state);
                    state.zoom = (1. / geometry.fit_scale).clamp(0.1, 48.);
                    state.pan_x = 0.;
                    state.pan_y = 0.;
                }
                cx.notify();
            }));
        let actual = accessible_button(
            "preview-zoom-actual",
            rust_i18n::t!("inspector_actual_size").to_string(),
            actual,
        );
        let zoomed = (state.zoom - 1.0).abs() > 0.001;
        let (surface, border) = (cx.theme().popover, cx.theme().border);
        // Floating glass pill (Quick Look): appears on hover, stays while zoomed.
        let pill = div()
            .absolute()
            .bottom(px(12.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .px_1()
                    .py(px(2.))
                    .rounded(px(999.))
                    .bg(layer_color(surface, 0.0, 0.86))
                    .border_1()
                    .border_color(border.opacity(0.30))
                    .raised_surface()
                    .child(
                        preview_button(
                            "preview-zoom-out",
                            AtlasIcon::Minus,
                            rust_i18n::t!("inspector_preview_zoom_out").to_string(),
                            fg,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.process_actions(vec![Action::PreviewZoomOut]);
                            cx.notify();
                        })),
                    )
                    .child(
                        div()
                            .min_w(crate::ui::rem_px(40.))
                            .text_center()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("{percent:.0}%")),
                    )
                    .child(
                        preview_button(
                            "preview-zoom-in",
                            AtlasIcon::Plus,
                            rust_i18n::t!("inspector_preview_zoom_in").to_string(),
                            fg,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.process_actions(vec![Action::PreviewZoomIn]);
                            cx.notify();
                        })),
                    )
                    .child(div().w(px(1.)).h(px(14.)).mx_0p5().bg(border.opacity(0.5)))
                    .child(fit)
                    .child(actual)
                    .cursor(gpui::CursorStyle::Arrow)
                    .when(!zoomed, |pill| {
                        pill.invisible()
                            .group_hover("preview-image-stage", gpui::Styled::visible)
                    }),
            );
        div()
            .id("preview-image")
            .group("preview-image-stage")
            .relative()
            .size_full()
            .min_h(px(0.))
            .min_w(px(0.))
            .overflow_hidden()
            .rounded(px(10.))
            .bg(well)
            .child(crate::ui::preview_image::image_canvas(
                cx.entity(),
                tab,
                texture,
                source,
                state,
                cx,
            ))
            .child(pill)
            .into_any_element()
    }
}

pub(in crate::ui::inspector) fn preview_button(
    id: &'static str,
    glyph: AtlasIcon,
    label: String,
    color: Hsla,
) -> PreviewButton {
    PreviewButton {
        id,
        label: label.clone(),
        button: gpui_component::button::Button::new(id)
            .small()
            .compact()
            .ghost()
            .tooltip(label)
            .child(icon(glyph, 14., color)),
    }
}
