use super::*;

impl App {
    /// Audio: cover art (or a placeholder) plus title/artist/album/duration/bitrate.
    pub(in crate::ui::inspector) fn render_audio_preview(&mut self, muted: Hsla) -> AnyElement {
        let tab = self.state.focused_tile;
        let (title, artist, album, duration_secs, bitrate, has_cover) =
            match self.state.preview.results.get(&tab) {
                Some(PreviewResult::Audio {
                    title,
                    artist,
                    album,
                    duration_secs,
                    bitrate,
                    cover,
                }) => (
                    title.clone(),
                    artist.clone(),
                    album.clone(),
                    *duration_secs,
                    *bitrate,
                    cover.is_some(),
                ),
                _ => return div().into_any_element(),
            };
        let texture = if has_cover {
            self.focused_preview_texture()
        } else {
            None
        };

        let mut col = v_flex().flex_1().min_h(px(0.)).gap_2();
        if let Some(tex) = texture {
            col = col.child(
                img(tex)
                    .max_w(px(220.))
                    .max_h(px(220.))
                    .rounded_md()
                    .raised_surface(),
            );
        } else {
            col = col.child(
                h_flex()
                    .w(px(220.))
                    .h(px(220.))
                    .rounded_md()
                    .bg(muted)
                    .opacity(0.15)
                    .raised_surface()
                    .items_center()
                    .justify_center()
                    .child(icon(AtlasIcon::Music, 44.0, muted)),
            );
        }

        let mut meta = v_flex().gap_1();
        meta = meta.child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title.unwrap_or_else(|| rust_i18n::t!("untitled").into())),
        );
        if let Some(artist) = artist {
            meta = meta.child(div().text_sm().text_color(muted).child(artist));
        }
        if let Some(album) = album {
            meta = meta.child(div().text_sm().text_color(muted).child(album));
        }
        let (mins, secs) = (duration_secs / 60, duration_secs % 60);
        let line = match bitrate {
            Some(br) => format!("{mins}:{secs:02} · {br} kbps"),
            None => format!("{mins}:{secs:02}"),
        };
        meta = meta.child(div().text_xs().text_color(muted).child(line));
        col.child(meta).into_any_element()
    }
}
