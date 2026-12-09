//! Marketing captures of the real App over a demo workspace (`ATLAS_MARKETING_LAB=1`).
//!
//! Run with `--features ui-lab`, `ATLAS_PREVIEW_LAB=<output directory>`, an isolated
//! `ATLAS_CONFIG_DIR` and the demo folder as the first argument. `ATLAS_MARKETING_SCALE`
//! (default 2) is the device scale: the hidden window gets a physical surface of
//! `BASE * scale` while gpui lays out `BASE` logical pixels at that scale, i.e. a real
//! Retina-style frame on a 96-DPI display. `ATLAS_MARKETING_THEME` picks the theme.
use super::{click_control, key, type_text};
use crate::app::{App, PreviewView};
use crate::input::action::Action;
use anyhow::Context as _;
use atlas_model::settings::ViewMode;
use gpui::{point, px, size, Entity, Window};
use std::{path::Path, path::PathBuf, sync::OnceLock, time::Duration};

static SCALE: OnceLock<f32> = OnceLock::new();

/// Re-assert the HiDPI override (a platform resize event resets it to the monitor's DPI).
fn hidpi(window: &mut Window) {
    let scale = *SCALE.get().unwrap_or(&1.0);
    if (window.scale_factor() - scale).abs() > f32::EPSILON
        || window.viewport_size().width != px(BASE.0)
    {
        window.set_scale_factor(scale);
        window.set_viewport_size(size(px(BASE.0), px(BASE.1)));
    }
}

/// Sleep inside the lab's async flow (a closure would hold `cx` borrowed across updates).
macro_rules! wait {
    ($cx:expr, $ms:expr) => {
        $cx.background_executor()
            .timer(Duration::from_millis($ms))
            .await
    };
}

/// Draw a few spaced frames so async icon/thumbnail loads land, clear toasts (e.g. the
/// previous-session crash hint from killed lab runs) and re-assert the HiDPI override.
macro_rules! settle {
    ($cx:expr, $handle:expr, $view:expr) => {
        for _ in 0..6 {
            $handle.update($cx, |_, window, cx| {
                // panes are cached views: async icon/thumbnail results only show after a notify
                $view.update(cx, |app, cx| {
                    app.state.overlay.op_errors.clear();
                    app.notify_all_panes(cx);
                    cx.notify();
                });
                hidpi(window);
                present(window, cx);
            })?;
            wait!($cx, 200);
        }
    };
}

/// Logical window size at device scale 1.
const BASE: (f32, f32) = (1440., 900.);

fn present(window: &mut Window, cx: &mut gpui::App) {
    window.refresh();
    window.draw(cx).clear(cx);
}

fn shot(
    window: &mut Window,
    cx: &mut gpui::App,
    directory: &Path,
    name: &str,
) -> anyhow::Result<()> {
    hidpi(window);
    present(window, cx);
    present(window, cx);
    window
        .render_to_image()?
        .save(directory.join(format!("{name}.png")))?;
    eprintln!("[marketing-lab] {name}");
    Ok(())
}

fn act(view: &Entity<App>, cx: &mut gpui::App, f: impl FnOnce(&mut App)) {
    view.update(cx, |app, cx| {
        f(app);
        cx.notify();
    });
}

/// Select the entry called `name` in the focused tab; returns its path.
fn select(view: &Entity<App>, cx: &mut gpui::App, name: &str) -> anyhow::Result<PathBuf> {
    view.update(cx, |app, cx| {
        let tab = app.state.focused_tile;
        let state = app
            .state
            .tab_states
            .get_mut(&tab)
            .context("No focused tab state")?;
        let (index, path) = state
            .entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.name == name)
            .map(|(index, entry)| (index, entry.path()))
            .with_context(|| format!("{name} is not listed"))?;
        state.selection.selected.clear();
        state.selection.selected.insert(index);
        state.selection.keyboard_cursor = Some(index);
        state.selection.selection_anchor = Some(index);
        cx.notify();
        Ok(path)
    })
}

fn preview(view: &Entity<App>, cx: &mut gpui::App, path: PathBuf) {
    view.update(cx, |app, cx| {
        let tab = app.state.focused_tile;
        app.state.settings.show_inspector = true;
        app.preview_view.insert(tab, PreviewView::default());
        app.load_preview_gpui(tab, path);
        app.notify_pane(tab, cx);
        cx.notify();
    });
}

fn view_mode(view: &Entity<App>, cx: &mut gpui::App, mode: ViewMode) {
    act(view, cx, |app| {
        app.process_actions([Action::SetViewMode(mode)])
    });
}

fn navigate(view: &Entity<App>, cx: &mut gpui::App, path: PathBuf) {
    act(view, cx, |app| {
        let tab = app.state.focused_tile;
        app.process_actions([Action::Navigate { tab, path }]);
    });
}

pub(super) fn install(
    view: &Entity<App>,
    window: &mut Window,
    cx: &mut gpui::App,
    directory: PathBuf,
) {
    rust_i18n::set_locale("en");
    window.set_a11y_forced(true);
    let scale: f32 = std::env::var("ATLAS_MARKETING_SCALE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2.0);
    let _ = SCALE.set(scale);
    let theme = std::env::var("ATLAS_MARKETING_THEME").unwrap_or_else(|_| "Atlas Graphite".into());
    let handle = window.window_handle();
    let view = view.clone();
    cx.spawn(async move |cx| {
        let result: anyhow::Result<()> = async {
            let root = handle.update(cx, |_, window, cx| {
                // physical surface at device scale; hidpi() then lays out BASE logical pixels
                window.resize(size(px(BASE.0 * scale), px(BASE.1 * scale)));
                hidpi(window);
                act(&view, cx, |app| {
                    app.state.settings.disable_animations = true;
                    app.state.overlay.show_getting_started = false;
                    app.state.settings.show_inspector = false;
                    app.state.settings.inspector_width = 380.;
                    app.state.profiles.active_mut().name = "Elena Marsh".into();
                    app.state.tag_cache.defs = vec![
                        atlas_model::tag_cache::TagDef {
                            id: atlas_model::tag_cache::TagId(-1),
                            name: "Client".into(),
                            color: [236, 171, 72],
                            profile: None,
                        },
                        atlas_model::tag_cache::TagDef {
                            id: atlas_model::tag_cache::TagId(-2),
                            name: "Approved".into(),
                            color: [76, 183, 130],
                            profile: None,
                        },
                    ];
                });
                view.update(cx, |app, cx| {
                    app.set_theme(theme.clone());
                    app.apply_active_theme(window, cx);
                    cx.notify();
                });
                present(window, cx);
                view.read(cx)
                    .tab_data_for(view.read(cx).state.focused_tile)
                    .and_then(|tab| tab.location.fs_dir().map(Path::to_path_buf))
                    .context("Demo folder did not open")
            })??;
            wait!(cx, 3000);
            // icons requested before the icon provider was up stay as placeholders until
            // the listing is requested again
            handle.update(cx, |_, _, cx| {
                act(&view, cx, |app| {
                    let tab = app.state.focused_tile;
                    app.process_actions([Action::Refresh(tab)]);
                })
            })?;
            wait!(cx, 3000);
            settle!(cx, handle, view);

            // 01 — details view, the proposal selected and tagged
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                let proposal = select(&view, cx, "Proposal — Northwind.pdf")?;
                act(&view, cx, |app| {
                    app.state
                        .tag_cache
                        .assign_local(atlas_model::tag_cache::TagId(-1), &[proposal.clone()]);
                    app.state
                        .tag_cache
                        .assign_local(atlas_model::tag_cache::TagId(-2), &[proposal]);
                });
                let focus = view.read(cx).focus_handle.clone();
                focus.focus(window, cx);
                shot(window, cx, &directory, "01-details")
            })??;

            // 02 — Atlas' own context menu (native shell entries arrive asynchronously)
            handle.update(cx, |_, window, cx| {
                let paths = view.read(cx).selected_paths();
                let anchor = point(px(BASE.0 * 0.52), px(BASE.1 * 0.30));
                // Atlas' own entries only: the native shell section lists whatever this machine
                // has installed (WinRAR, MEGA, Defender...), which is not part of the product.
                view.update(cx, |app, cx| {
                    let shell = app.shell_menu.take();
                    app.open_ctx_menu(paths, anchor, window, cx);
                    app.shell_menu = shell;
                });
            })?;
            wait!(cx, 2000);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "02-context-menu")?;
                type_text("co", window, cx)?;
                shot(window, cx, &directory, "02b-context-menu-filtered")?;
                key("escape", window, cx)?;
                key("escape", window, cx)?;
                Ok(())
            })??;

            // 03 — search; a long name only the demo workspace contains keeps the index's
            // other (personal) matches out and the field free of a path prefix
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                let focus = view.read(cx).focus_handle.clone();
                focus.focus(window, cx);
                if !view.read(cx).state.overlay.show_goto_bar {
                    act(&view, cx, |app| app.process_actions([Action::OpenGotoBar]));
                    present(window, cx);
                }
                type_text("lysefjord", window, cx)?;
                Ok(())
            })??;
            wait!(cx, 1500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "03-search")?;
                act(&view, cx, |app| {
                    app.state.overlay.show_goto_bar = false;
                    app.state.overlay.goto_state.query.clear();
                });
                Ok(())
            })??;

            // 04 — every view mode over the workspace root
            for (mode, name) in [
                (ViewMode::List, "04-view-list"),
                (ViewMode::Grid, "04-view-grid"),
                (ViewMode::Miller, "04-view-miller"),
                (ViewMode::Tree, "04-view-tree"),
                (ViewMode::Details, "04-view-details"),
            ] {
                handle.update(cx, |_, _, cx| view_mode(&view, cx, mode))?;
                wait!(cx, 1800);
                settle!(cx, handle, view);
                handle.update(cx, |_, window, cx| shot(window, cx, &directory, name))??;
            }

            // 05 — photography as a grid of real thumbnails
            handle.update(cx, |_, _, cx| {
                navigate(&view, cx, root.join("Photography"));
                view_mode(&view, cx, ViewMode::Grid);
            })?;
            wait!(cx, 3500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                select(&view, cx, "Dune at Dusk.jpg")?;
                shot(window, cx, &directory, "05-photos-grid")
            })??;

            // 06 — image preview in the inspector
            handle.update(cx, |_, _, cx| -> anyhow::Result<()> {
                view_mode(&view, cx, ViewMode::Details);
                let path = select(&view, cx, "Dune at Dusk.jpg")?;
                preview(&view, cx, path);
                Ok(())
            })??;
            wait!(cx, 2500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| {
                shot(window, cx, &directory, "06-preview-image")
            })??;

            // 07 — PDF preview, docked then expanded
            handle.update(cx, |_, _, cx| navigate(&view, cx, root.clone()))?;
            wait!(cx, 1500);
            settle!(cx, handle, view);
            handle.update(cx, |_, _, cx| -> anyhow::Result<()> {
                let path = select(&view, cx, "Proposal — Northwind.pdf")?;
                preview(&view, cx, path);
                Ok(())
            })??;
            wait!(cx, 3500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "07-preview-pdf")?;
                if click_control("preview-expand", window, cx).is_ok() {
                    present(window, cx);
                }
                Ok(())
            })??;
            wait!(cx, 2000);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "07b-preview-pdf-expanded")?;
                key("escape", window, cx)?;
                Ok(())
            })??;

            // 08 — tags on the previewed file
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                if click_control("preview-add-tag", window, cx).is_ok() {
                    present(window, cx);
                }
                Ok(())
            })??;
            wait!(cx, 800);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "08-tags")?;
                key("escape", window, cx)?;
                act(&view, cx, |app| app.state.settings.show_inspector = false);
                Ok(())
            })??;

            // 09 — browsing inside the ZIP
            handle.update(cx, |_, _, cx| {
                act(&view, cx, |app| {
                    let tab = app.state.focused_tile;
                    app.process_actions([Action::NavigateIntoArchive {
                        tab,
                        archive: root.join("FinalCut-Assets.zip"),
                        inner: PathBuf::from("textures").join("albedo"),
                    }]);
                })
            })?;
            wait!(cx, 2500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| {
                shot(window, cx, &directory, "09-archive")
            })??;

            // 10 — split: workspace on the left, photography on the right
            handle.update(cx, |_, _, cx| {
                navigate(&view, cx, root.clone());
                act(&view, cx, |app| {
                    let pane = app.state.focused_tile;
                    app.process_actions([Action::OpenDirInRightSplit {
                        pane,
                        path: root.join("Photography"),
                    }]);
                });
            })?;
            wait!(cx, 3000);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| shot(window, cx, &directory, "10-split"))??;

            // 11 — command palette
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                let focus = view.read(cx).focus_handle.clone();
                focus.focus(window, cx);
                key("ctrl-shift-p", window, cx)?;
                Ok(())
            })??;
            wait!(cx, 800);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                shot(window, cx, &directory, "11-commands")?;
                key("escape", window, cx)?;
                Ok(())
            })??;

            // 12 — glass theme over the same split
            handle.update(cx, |_, _, cx| {
                act(&view, cx, |app| {
                    let glass = std::env::var("ATLAS_MARKETING_GLASS_THEME")
                        .unwrap_or_else(|_| format!("{theme} Glass"));
                    app.process_actions([Action::SetTheme(glass)]);
                    app.state.settings.glass_opacity = 0.6;
                    app.theme_dirty = true;
                })
            })?;
            wait!(cx, 1500);
            settle!(cx, handle, view);
            handle.update(cx, |_, window, cx| shot(window, cx, &directory, "12-glass"))??;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                let _ = std::fs::write(directory.join("passed.txt"), "ok");
            }
            Err(error) => {
                eprintln!("[marketing-lab] failed: {error:#}");
                let _ = std::fs::write(directory.join("failed.txt"), format!("{error:#}"));
            }
        }
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}
