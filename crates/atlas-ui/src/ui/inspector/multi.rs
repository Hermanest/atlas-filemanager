use super::dir::is_ring_media;
use super::*;

impl App {
    pub(in crate::ui::inspector) fn render_multi(
        &mut self,
        summary: &SelectionSummary,
        muted: Hsla,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (fg, border) = (cx.theme().foreground, cx.theme().border);
        // The selected images and videos in the ring
        let paths: Vec<PathBuf> = self
            .selected_paths()
            .into_iter()
            .filter(|path| is_ring_media(path.extension().and_then(|e| e.to_str())))
            .collect();

        let key = paths
            .first()
            .map(|first| PathBuf::from(format!("multi:{}:{}", summary.count, first.display())));
        let hero = Self::media_ring(&mut self.dir_ring, key.unwrap_or_default(), paths, cx);
        let others = summary
            .count
            .saturating_sub(summary.dir_count + summary.image_count);
        let stats = self.stat_row(
            [
                (
                    AtlasIcon::Folder,
                    summary.dir_count,
                    "inspector_kind_folders",
                ),
                (
                    AtlasIcon::Image,
                    summary.image_count,
                    "inspector_kind_images",
                ),
                (AtlasIcon::File, others, "inspector_kind_files"),
            ],
            None,
            muted,
            cx,
        );
        let rows = summary.items.iter().map(|item| {
            h_flex()
                .h(crate::ui::rem_px(26.))
                .flex_shrink_0()
                .gap_2()
                .px_2()
                .rounded(px(6.))
                .min_w(px(0.))
                .child(
                    self.file_icon_for_entry(&item.path, &item.kind, item.extension.as_deref())
                        .element(16., muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .text_xs()
                        .text_color(fg)
                        .child(item.name.clone()),
                )
                .when_some(item.size, |row, size| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(muted)
                            .child(format_size(size)),
                    )
                })
        });
        let hidden = summary.count.saturating_sub(summary.items.len());
        v_flex()
            .size_full()
            .min_h(px(0.))
            .gap_3()
            .child(
                v_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_3()
                    .pt_3()
                    .children(hero)
                    .child(stats),
            )
            .child(
                div()
                    .id("preview-multi-list")
                    .flex_1()
                    .min_h(px(0.))
                    .pt_2()
                    .border_t_1()
                    .border_color(border.opacity(0.25))
                    .overflow_y_scroll()
                    .child(v_flex().children(rows).when(hidden > 0, |list| {
                        list.child(div().px_2().pt_1().text_xs().text_color(muted).child(
                            rust_i18n::t!("inspector_more_items", count = hidden).to_string(),
                        ))
                    })),
            )
            .into_any_element()
    }

    /// Icon + number chips (labels live in tooltips) and an optional size chip.
    pub(in crate::ui::inspector) fn stat_row<const N: usize>(
        &self,
        counts: [(AtlasIcon, usize, &'static str); N],
        size: Option<u64>,
        muted: Hsla,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (fg, surface) = (cx.theme().foreground, cx.theme().secondary);
        let chip = |id: SharedString, glyph: AtlasIcon, text: String, tip: String| {
            h_flex()
                .id(id)
                .gap_1()
                .items_center()
                .px_2()
                .py(px(2.))
                .rounded(px(999.))
                .bg(layer_color(surface, 0.02, 0.70))
                .text_xs()
                .text_color(fg)
                .child(icon(glyph, 12., muted))
                .child(text)
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
        };
        let mut row = h_flex().flex_wrap().justify_center().gap_1();
        for (glyph, count, key) in counts {
            if count > 0 {
                row = row.child(chip(
                    SharedString::from(format!("preview-stat-{key}")),
                    glyph,
                    count.to_string(),
                    format!("{count} {}", rust_i18n::t!(key)),
                ));
            }
        }
        if let Some(size) = size {
            row = row.child(chip(
                "preview-stat-size".into(),
                AtlasIcon::HardDrive,
                format_size(size),
                rust_i18n::t!("inspector_total_size").to_string(),
            ));
        }
        row.into_any_element()
    }
}
