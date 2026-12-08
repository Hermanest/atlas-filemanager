use super::*;

impl App {
    pub(in crate::ui::inspector) fn render_table_preview(
        &mut self,
        muted: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let Some(PreviewResult::Table {
            headers,
            rows,
            truncated,
        }) = self.state.preview.results.get(&tab)
        else {
            return div().into_any_element();
        };
        let is_glass = self.state.profiles.active().theme.ends_with(" Glass");
        let (border, stripe, header_bg, fg, surface) = {
            let t = cx.theme();
            (
                t.border,
                if is_glass {
                    t.list_even
                } else {
                    backdrop_tint(t.list_even, 0.08)
                },
                if is_glass {
                    t.list_head
                } else {
                    layer_color(t.secondary, 0.04, 0.88)
                },
                t.foreground,
                t.secondary,
            )
        };
        let cols = headers
            .len()
            .max(rows.iter().map(Vec::len).max().unwrap_or(0))
            .min(50);
        let shown = rows.len().min(200);
        let widths = table_column_widths(headers, &rows[..shown], cols);
        let index_w = 24. + 7. * (shown.max(1).to_string().len() as f32);
        let total_w = index_w + widths.iter().sum::<f32>();
        let cell = |width: f32, text: String, color: Hsla| {
            div()
                .w(px(width))
                .flex_shrink_0()
                .px_2()
                .truncate()
                .text_color(color)
                .child(text)
        };
        let mut table = v_flex().w(px(total_w)).text_xs();
        if !headers.is_empty() {
            let mut row = h_flex()
                .h(px(28.))
                .bg(header_bg)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(cell(index_w, String::new(), muted));
            for (col, width) in widths.iter().enumerate() {
                row = row.child(cell(
                    *width,
                    headers.get(col).cloned().unwrap_or_default(),
                    fg,
                ));
            }
            table = table.child(row);
        }
        for (i, cells) in rows.iter().take(shown).enumerate() {
            let mut row = h_flex()
                .h(px(24.))
                .border_t_1()
                .border_color(border.opacity(0.22))
                .when(i % 2 == 1, |s| s.bg(stripe))
                .child(cell(index_w, (i + 1).to_string(), muted));
            for (col, width) in widths.iter().enumerate() {
                row = row.child(cell(
                    *width,
                    cells.get(col).cloned().unwrap_or_default(),
                    fg,
                ));
            }
            table = table.child(row);
        }
        let shape = rust_i18n::t!(
            "inspector_table_shape",
            rows = if *truncated {
                format!("{shown}+")
            } else {
                shown.to_string()
            },
            cols = cols
        )
        .to_string();
        v_flex()
            .size_full()
            .min_h(px(0.))
            .gap_2()
            .child(
                div()
                    .id("preview-table")
                    .flex_1()
                    .min_h(px(0.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(border.opacity(0.22))
                    .bg(layer_color(surface, -0.02, 0.30))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("preview-table-scroll")
                            .size_full()
                            .overflow_scroll()
                            .child(table),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(muted)
                    .child(if *truncated {
                        format!("{shape} · {}", rust_i18n::t!("preview_truncated"))
                    } else {
                        shape
                    }),
            )
            .into_any_element()
    }
}

/// Content-sized column widths (approximate glyph width), clamped so one long
/// cell cannot push every other column out of view.
pub(in crate::ui::inspector) fn table_column_widths(
    headers: &[String],
    rows: &[Vec<String>],
    cols: usize,
) -> Vec<f32> {
    (0..cols)
        .map(|col| {
            let longest = std::iter::once(headers.get(col))
                .chain(rows.iter().take(60).map(|row| row.get(col)))
                .flatten()
                .map(|text| text.chars().count())
                .max()
                .unwrap_or(0);
            (longest as f32 * 6.6 + 18.).clamp(48., 240.)
        })
        .collect()
}
