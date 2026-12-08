use super::*;

impl App {
    /// Ask for the thumbnails of the folder's image/video files (the ring cards).
    pub(in crate::ui::inspector) fn request_dir_ring_thumbnails(&mut self, paths: &[PathBuf]) {
        if let Some(mut wanted) = self
            .thumb_wanted
            .lock()
            .or_else(atlas_model::sync::recover)
            .ok()
        {
            wanted.extend(paths.iter().cloned());
        }
        for path in paths {
            if self.thumb_textures.contains_key(path) {
                continue;
            }
            let is_image = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| atlas_model::preview_cache::is_image_ext(&e.to_ascii_lowercase()));
            #[cfg(target_os = "windows")]
            if !is_image {
                self.request_shell_thumbnail(path);
                continue;
            }
            let _ = is_image;
            self.request_thumbnail(path);
        }
    }

    pub(in crate::ui::inspector) fn render_dir_preview(
        &mut self,
        muted: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let view = cx.entity();
        let in_archive = self
            .shown_preview_path(tab)
            .as_deref()
            .is_some_and(atlas_core::fs::archive::is_archive_path);
        let media: Vec<PathBuf> = match self.state.preview.results.get(&tab) {
            Some(PreviewResult::Dir { entries, .. }) if !in_archive => entries
                .iter()
                .filter(|e| !e.is_dir && is_ring_media(e.extension.as_deref()))
                .map(|e| e.path.clone())
                .collect(),
            _ => Vec::new(),
        };
        let Some(PreviewResult::Dir {
            entries,
            total_count,
            total_size,
        }) = self.state.preview.results.get(&tab)
        else {
            return div().into_any_element();
        };
        let container = self.shown_preview_path(tab);
        let archive = container
            .as_deref()
            .is_some_and(atlas_core::fs::archive::is_archive_path);
        let (dirs, files) =
            entries.iter().fold(
                (0, 0),
                |(d, f), e| {
                    if e.is_dir {
                        (d + 1, f)
                    } else {
                        (d, f + 1)
                    }
                },
            );
        let (total_count, total_size) = (*total_count, *total_size);
        let key = container.clone().unwrap_or_default();
        let hero = Self::media_ring(&mut self.dir_ring, key, media, cx);
        let stats = self.stat_row(
            [
                (AtlasIcon::Folder, dirs, "inspector_kind_folders"),
                (AtlasIcon::File, files, "inspector_kind_files"),
                (AtlasIcon::Grid, total_count, "inspector_kind_items"),
            ],
            Some(total_size),
            muted,
            cx,
        );
        let mut list = v_flex().gap_1().text_xs();
        for e in entries {
            let row_kind = if e.is_dir {
                FileKind::Dir
            } else {
                FileKind::File
            };
            let path = e.path.clone();
            let is_dir = e.is_dir;
            let size = e.size.map(format_size).unwrap_or_default();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "inspector-dir-row-{}",
                        path.display()
                    )))
                    .gap_2()
                    .items_center()
                    .rounded(px(6.))
                    .px_1()
                    .py(px(2.))
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.82))
                    .child(
                        div().w(px(16.)).child(
                            match self.icon_tex_for_entry(&row_kind, e.extension.as_deref()) {
                                Some(tex) => gpui::img(tex)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_none()
                                    .into_any_element(),
                                // Cache variant follows light/dark surfaces.
                                None => gpui::img(
                                    self.liquid_glass_icon(&row_kind, e.extension.as_deref())
                                        .for_size(14.0),
                                )
                                .w(px(14.))
                                .h(px(14.))
                                .flex_none()
                                .into_any_element(),
                            },
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(e.name.clone()),
                    )
                    .child(div().text_color(muted).child(size))
                    .on_click({
                        let view = view.clone();
                        let path = path.clone();
                        move |ev, _window, cx| {
                            if ev.click_count() < 2 || archive {
                                return;
                            }
                            view.update(cx, |this, cx| {
                                let tile = this.state.focused_tile;
                                if is_dir {
                                    this.navigate_entry(tile, path.clone());
                                } else {
                                    this.process_actions(vec![Action::Open(vec![path.clone()])]);
                                }
                                cx.notify();
                            });
                        }
                    })
                    .when(!archive, |row| {
                        row.on_file_drag_anchor(view.clone(), path.clone())
                    })
                    .when(is_dir && !archive, {
                        let nav_path = path.clone();
                        let dest = match self.folder_drop_command(tab, &path) {
                            crate::ui::drag_hover::DragHoverDropCommand::TransferTo(dest) => dest,
                            _ => path.clone(),
                        };
                        let dest_move = dest.clone();
                        let dest_copy = dest;
                        let mv = view.clone();
                        let cpv = view.clone();
                        move |row| {
                            use crate::ui::drag_hover::{
                                drag_hover_recorder_with_drop, DragHoverCommand,
                                DragHoverDropCommand, DragHoverId, DragHoverKind,
                            };
                            row.on_prepaint_child(drag_hover_recorder_with_drop(
                                DragHoverId::Inspector(dest_move.clone()),
                                DragHoverKind::Folder,
                                DragHoverCommand::NavigatePathIn(tab, nav_path),
                                DragHoverDropCommand::TransferTo(dest_move.clone()),
                                &mv,
                            ))
                            .on_drop::<DraggedFiles>(move |d, _window, cx| {
                                let (paths, dest) = (d.paths.clone(), dest_move.clone());
                                mv.update(cx, |this, cx| {
                                    this.execute_drag_hover_drop_command(
                                        DragHoverDropCommand::TransferTo(dest),
                                        paths,
                                        true,
                                    );
                                    cx.notify();
                                });
                            })
                            .on_drop::<gpui::ExternalPaths>(move |paths, _window, cx| {
                                let (paths, dest) = (paths.paths().to_vec(), dest_copy.clone());
                                cpv.update(cx, |this, cx| {
                                    this.execute_drag_hover_drop_command(
                                        DragHoverDropCommand::TransferTo(dest),
                                        paths,
                                        false,
                                    );
                                    cx.notify();
                                });
                            })
                        }
                    }),
            );
        }
        if entries.len() < total_count && entries.len() >= DIR_PREVIEW_LIMIT {
            list = list.child(
                div().text_color(muted).child(
                    rust_i18n::t!(
                        "inspector_and_more",
                        count = total_count - DIR_PREVIEW_LIMIT
                    )
                    .to_string(),
                ),
            );
        }
        let border = cx.theme().border;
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
                    .id("inspector-dir")
                    .flex_1()
                    .min_h(px(0.))
                    .pt_2()
                    .border_t_1()
                    .border_color(border.opacity(0.25))
                    .overflow_y_scroll()
                    .child(list),
            )
            .into_any_element()
    }

    pub(in crate::ui::inspector) fn media_ring(
        slot: &mut Option<Entity<crate::ui::dir_ring::DirRing>>,
        key: PathBuf,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if paths.is_empty() {
            return None;
        }

        let source = DirRingSource {
            paths,
            app: cx.entity().downgrade(),
        };

        let ring = crate::ui::dir_ring::ensure(slot, cx);
        ring.update(cx, |ring, _| ring.set_source(&key, source));

        Some(ring.into_any_element())
    }
}

struct DirRingSource {
    paths: Vec<PathBuf>,
    app: WeakEntity<App>,
}

impl crate::ui::dir_ring::RingSource for DirRingSource {
    fn len(&self) -> usize {
        self.paths.len()
    }

    fn card(&self, index: usize, cx: &mut gpui::App) -> crate::ui::dir_ring::RingCardContent {
        use crate::ui::dir_ring::RingCardContent;
        use crate::ui::thumbs::ThumbState;

        let path = &self.paths[index];
        let state = self
            .app
            .update(cx, |app, _| {
                let state = app.thumb_textures.get(path);
                if !matches!(state, Some(ThumbState::Ready(_) | ThumbState::Missing)) {
                    app.request_dir_ring_thumbnails(std::slice::from_ref(path));
                }
                state
            })
            .ok()
            .flatten();

        match state {
            Some(ThumbState::Ready(texture)) => RingCardContent::Ready(texture),
            Some(ThumbState::Missing) => RingCardContent::Missing,
            _ => RingCardContent::Loading,
        }
    }
}

pub(in crate::ui::inspector) fn is_ring_media(extension: Option<&str>) -> bool {
    extension.is_some_and(|ext| {
        let ext = ext.to_ascii_lowercase();
        atlas_model::preview_cache::is_image_ext(&ext)
            || atlas_model::preview_cache::is_video_ext(&ext)
    })
}
