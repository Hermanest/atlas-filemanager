//! Add Cloud Drive modal — service picker, form fields, rclone download progress.
//!
//! Keyboard: name input gets focus via `overlay_focus_target` → `cloud_add_focus`.
//! On submit, input values are synced into `AddRemoteForm` then handed to the cloud
//! worker through `CloudAction::SubmitAddRemote`. On Windows, SMB skips the worker
//! and connects through the OS (`App::connect_network_share`).

use crate::app::cloud::CloudAction;
use crate::app::App;
use atlas_core::cloud::AccessKind;
use atlas_model::cloud_state::AddRemoteKind;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{
    div, px, AnyElement, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    SharedString, Window,
};
use gpui_component::input::InputState;
use gpui_component::tooltip::Tooltip;
use gpui_component::{h_flex, v_flex, ActiveTheme};

/// Native text inputs owned by the add-remote dialog for the lifetime of its open state.
pub(crate) struct CloudAddInputs {
    pub name: Entity<InputState>,
    pub host: Entity<InputState>,
    pub port: Entity<InputState>,
    pub user: Entity<InputState>,
    pub password: Entity<InputState>,
    pub oauth_client_id: Entity<InputState>,
    pub oauth_client_secret: Entity<InputState>,
    /// Service whose example values the placeholders currently show.
    placeholders_for: Option<AddRemoteKind>,
}

/// On Windows, SMB goes through the OS like File Explorer's "Map network
/// drive" instead of rclone, so it takes a share path and needs no WinFsp.
const fn native_smb(kind: AddRemoteKind) -> bool {
    cfg!(windows) && matches!(kind, AddRemoteKind::Smb)
}

/// Browse/Mount explanation, wrapped so it stays near its button.
fn access_tooltip(text: String, window: &mut Window, cx: &mut gpui::App) -> gpui::AnyView {
    Tooltip::element(move |_, _| div().max_w(px(260.)).child(text.clone())).build(window, cx)
}

/// Example host, port and username for each service.
fn placeholders(kind: AddRemoteKind) -> (String, &'static str, String) {
    let host = rust_i18n::t!("cloud_field_host").to_string();
    let user = rust_i18n::t!("cloud_field_user").to_string();
    match kind {
        AddRemoteKind::Smb if native_smb(kind) => (
            r"\\nas\media".to_string(),
            "",
            rust_i18n::t!("cloud_field_user_optional").to_string(),
        ),
        AddRemoteKind::Smb => (host, "445", user),
        AddRemoteKind::Ftp => (host, "21", user),
        AddRemoteKind::WebDav => (host, "80", user),
        _ => (host, "22", user),
    }
}

impl App {
    /// Ensure the dialog inputs exist and return the name input (primary focus target).
    pub(crate) fn cloud_add_name_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if self.cloud_add_inputs.is_none() {
            let init_name = self.state.cloud.add_form.name.clone();
            let init_host = self.state.cloud.add_form.host.clone();
            let init_port = self.state.cloud.add_form.port.clone();
            let init_user = self.state.cloud.add_form.user.clone();
            let init_client_id = self.state.cloud.add_form.oauth_client_id.clone();
            self.cloud_add_inputs = Some(CloudAddInputs {
                name: crate::ui::text_input::single_line(
                    window,
                    cx,
                    rust_i18n::t!("cloud_field_name").as_ref(),
                    &init_name,
                ),
                host: crate::ui::text_input::single_line(
                    window,
                    cx,
                    rust_i18n::t!("cloud_field_host").as_ref(),
                    &init_host,
                ),
                port: crate::ui::text_input::single_line(window, cx, "22", &init_port),
                user: crate::ui::text_input::single_line(
                    window,
                    cx,
                    rust_i18n::t!("cloud_field_user").as_ref(),
                    &init_user,
                ),
                password: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(rust_i18n::t!("cloud_field_password").to_string())
                        .masked(true)
                }),
                oauth_client_id: crate::ui::text_input::single_line(
                    window,
                    cx,
                    rust_i18n::t!("cloud_field_client_id").as_ref(),
                    &init_client_id,
                ),
                oauth_client_secret: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(rust_i18n::t!("cloud_field_client_secret").to_string())
                        .masked(true)
                }),
                placeholders_for: None,
            });
        }
        let kind = self.state.cloud.add_form.kind;
        let inputs = self.cloud_add_inputs.as_mut().unwrap();
        if inputs.placeholders_for != Some(kind) {
            inputs.placeholders_for = Some(kind);
            let (host, port, user) = placeholders(kind);
            inputs
                .host
                .update(cx, |input, cx| input.set_placeholder(host, window, cx));
            inputs
                .port
                .update(cx, |input, cx| input.set_placeholder(port, window, cx));
            inputs
                .user
                .update(cx, |input, cx| input.set_placeholder(user, window, cx));
        }
        inputs.name.clone()
    }

    /// Focus handle for `overlay_focus_target` — focuses the name field.
    pub(crate) fn cloud_add_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        let name = self.cloud_add_name_input(window, cx);
        // Keep whichever field the user clicked: sync_overlay_focus runs every
        // frame, so always answering "name" would steal focus from the others.
        if let Some(inputs) = &self.cloud_add_inputs {
            for input in [
                &inputs.host,
                &inputs.port,
                &inputs.user,
                &inputs.password,
                &inputs.oauth_client_id,
                &inputs.oauth_client_secret,
            ] {
                let handle = input.read(cx).focus_handle(cx);
                if handle.is_focused(window) {
                    return handle;
                }
            }
        }
        name.read(cx).focus_handle(cx)
    }

    pub(crate) fn close_add_cloud(&mut self) {
        self.state.cloud.show_add_dialog = false;
        // A share connection still in flight is dropped when it answers.
        self.state.cloud.share_connecting = false;
        self.cloud_add_inputs = None;
        self.state.cloud.last_error = None;
    }

    fn submit_add_cloud(&mut self, cx: &mut Context<Self>) {
        if self.state.cloud.share_connecting {
            return;
        }
        if let Some(ref inputs) = self.cloud_add_inputs {
            self.state.cloud.add_form.name = inputs.name.read(cx).value().to_string();
            self.state.cloud.add_form.host = inputs.host.read(cx).value().to_string();
            self.state.cloud.add_form.port = inputs.port.read(cx).value().to_string();
            self.state.cloud.add_form.user = inputs.user.read(cx).value().to_string();
            self.state.cloud.add_form.password = inputs.password.read(cx).value().to_string();
            self.state.cloud.add_form.oauth_client_id =
                inputs.oauth_client_id.read(cx).value().to_string();
            self.state.cloud.add_form.oauth_client_secret =
                inputs.oauth_client_secret.read(cx).value().to_string();
        }
        #[cfg(windows)]
        if native_smb(self.state.cloud.add_form.kind) {
            self.connect_network_share(cx);
            return;
        }
        self.handle_cloud_action(CloudAction::SubmitAddRemote);
        // Keep what the user typed while a validation error is shown.
        if !self.state.cloud.show_add_dialog {
            self.cloud_add_inputs = None;
        }
    }

    pub(crate) fn render_add_cloud(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = cx.theme();
        let (popover, fg, muted, border, accent, accent_fg, danger) = (
            t.popover,
            t.popover_foreground,
            t.muted_foreground,
            t.border,
            t.accent,
            t.accent_foreground,
            t.danger,
        );
        let view = cx.entity();
        let focus = self.overlay_focus(cx);

        let name_input = self.cloud_add_name_input(window, cx);
        let inputs = self
            .cloud_add_inputs
            .as_ref()
            .expect("initialized by cloud_add_name_input");
        let host_input = inputs.host.clone();
        let port_input = inputs.port.clone();
        let user_input = inputs.user.clone();
        let pass_input = inputs.password.clone();
        let oauth_client_id_input = inputs.oauth_client_id.clone();
        let oauth_client_secret_input = inputs.oauth_client_secret.clone();
        let show_oauth_advanced = self.state.cloud.add_form.show_oauth_advanced;

        let kind = self.state.cloud.add_form.kind;
        let is_oauth = kind.is_oauth();
        let native_smb = native_smb(kind);
        let access = self.state.cloud.add_form.access;
        // Shares opened through Windows never wait for rclone.
        let rclone_progress = self.state.cloud.rclone_progress.filter(|_| !native_smb);
        let connecting = self.state.cloud.share_connecting;
        let last_error = self.state.cloud.last_error.clone();

        // ── Service picker ─────────────────────────────────────────────────────
        let kinds: &[(&str, AddRemoteKind)] = &[
            ("Google Drive", AddRemoteKind::GoogleDrive),
            ("OneDrive", AddRemoteKind::OneDrive),
            ("Dropbox", AddRemoteKind::Dropbox),
            ("SFTP", AddRemoteKind::Sftp),
            ("FTP", AddRemoteKind::Ftp),
            ("WebDAV", AddRemoteKind::WebDav),
            ("SMB", AddRemoteKind::Smb),
        ];
        let service_picker = {
            let mut row = h_flex().w_full().gap_1().flex_wrap();
            for &(label, k) in kinds {
                let selected = kind == k;
                let view2 = view.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("cloud-kind-{label}")))
                        .px_2()
                        .py_0p5()
                        .rounded(px(crate::ui::RADIUS))
                        .border_1()
                        .text_xs()
                        .cursor_pointer()
                        .when(selected, |d| {
                            d.border_color(accent).bg(accent).text_color(accent_fg)
                        })
                        .when(!selected, |d| {
                            d.border_color(border)
                                .text_color(muted)
                                .hover(|h| h.border_color(accent.opacity(0.5)).text_color(fg))
                        })
                        .child(label)
                        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                            view2.update(cx, |this, cx| {
                                this.state.cloud.add_form.kind = k;
                                cx.notify();
                            });
                        }),
                );
            }
            row
        };

        // ── Download progress (shown while rclone binary is being fetched) ─────
        let progress_bar: Option<AnyElement> = rclone_progress.map(|(done, total)| {
            let frac = if total == 0 {
                0.0_f32
            } else {
                (done as f32 / total as f32).clamp(0.0, 1.0)
            };
            let pct = (frac * 100.0) as u32;
            v_flex()
                .gap_1()
                .child(div().text_xs().text_color(muted).child(format!(
                    "{} ({}%)",
                    rust_i18n::t!("cloud_downloading_rclone"),
                    pct
                )))
                .child(
                    div().w_full().h(px(4.)).rounded(px(2.)).bg(border).child(
                        div()
                            .h_full()
                            .w(gpui::relative(frac))
                            .rounded(px(2.))
                            .bg(accent),
                    ),
                )
                .into_any_element()
        });

        let native_hint = div()
            .px_3()
            .py_2()
            .rounded(px(crate::ui::RADIUS))
            .bg(border.opacity(0.18))
            .border_1()
            .border_color(border)
            .text_xs()
            .text_color(muted)
            .child(rust_i18n::t!("cloud_native_hint").to_string());

        // ── Error banner ───────────────────────────────────────────────────────
        let error_banner: Option<AnyElement> = last_error.as_deref().map(|msg| {
            div()
                .px_3()
                .py_2()
                .rounded(px(crate::ui::RADIUS))
                .bg(danger.opacity(0.1))
                .border_1()
                .border_color(danger.opacity(0.4))
                .text_xs()
                .text_color(danger)
                .child(msg.to_string())
                .into_any_element()
        });

        // ── Form fields (hidden for OAuth) ─────────────────────────────────────
        let fields: Option<AnyElement> = if is_oauth {
            let mut oauth_col = v_flex().gap_2().child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .px_1()
                    .child(rust_i18n::t!("cloud_oauth_hint").to_string()),
            );
            if matches!(kind, AddRemoteKind::GoogleDrive) {
                let toggle_view = view.clone();
                let chevron = if show_oauth_advanced { "▾" } else { "▸" };
                oauth_col = oauth_col.child(
                    div()
                        .id("cloud-oauth-advanced-toggle")
                        .px_1()
                        .py_0p5()
                        .text_xs()
                        .text_color(muted)
                        .cursor_pointer()
                        .hover(|h| h.text_color(fg))
                        .child(format!(
                            "{chevron} {}",
                            rust_i18n::t!("cloud_oauth_advanced")
                        ))
                        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                            toggle_view.update(cx, |this, cx| {
                                this.state.cloud.add_form.show_oauth_advanced =
                                    !this.state.cloud.add_form.show_oauth_advanced;
                                cx.notify();
                            });
                        }),
                );
                if show_oauth_advanced {
                    oauth_col = oauth_col.child(
                        v_flex()
                            .gap_2()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(rust_i18n::t!("cloud_oauth_custom_hint").to_string()),
                            )
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div().text_xs().text_color(muted).child(
                                            rust_i18n::t!("cloud_field_client_id").to_string(),
                                        ),
                                    )
                                    .child(crate::ui::text_input::bordered(&oauth_client_id_input)),
                            )
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(div().text_xs().text_color(muted).child(
                                        rust_i18n::t!("cloud_field_client_secret").to_string(),
                                    ))
                                    .child(crate::ui::text_input::bordered(
                                        &oauth_client_secret_input,
                                    )),
                            ),
                    );
                }
            }
            Some(oauth_col.into_any_element())
        } else {
            // Field row helper — label above bordered input
            let field = |label: String, input: &Entity<InputState>| {
                v_flex()
                    .gap_0p5()
                    .child(div().text_xs().text_color(muted).child(label))
                    .child(crate::ui::text_input::bordered(input))
            };
            let host_label = if native_smb {
                rust_i18n::t!("cloud_field_share")
            } else {
                rust_i18n::t!("cloud_field_host")
            };
            // Host + Port side by side, then user, then password
            Some(
                v_flex()
                    .gap_2()
                    .child(field(
                        rust_i18n::t!("cloud_field_name").to_string(),
                        &name_input,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(host_label.to_string()),
                                    )
                                    .child(crate::ui::text_input::bordered(&host_input)),
                            )
                            .when(!native_smb, |row| {
                                row.child(
                                    v_flex()
                                        .w(px(72.))
                                        .gap_0p5()
                                        .child(
                                            div().text_xs().text_color(muted).child(
                                                rust_i18n::t!("cloud_field_port").to_string(),
                                            ),
                                        )
                                        .child(crate::ui::text_input::bordered(&port_input)),
                                )
                            }),
                    )
                    .when(native_smb, |col| {
                        let current_host = host_input.read(cx).value().to_string();
                        let server_key = atlas_model::network_share::server_of(&current_host)
                            .trim()
                            .to_ascii_lowercase();
                        let shares = self
                            .network_host_shares
                            .get(&server_key)
                            .cloned()
                            .unwrap_or_default();
                        col.when(!shares.is_empty(), |col| {
                            let mut pills = h_flex().w_full().gap_1().flex_wrap();
                            for share_path in shares {
                                let label =
                                    atlas_model::network_share::default_share_name(&share_path)
                                        .to_string();
                                let host_entity = host_input.clone();
                                let name_entity = name_input.clone();
                                let full_share = share_path.clone();
                                let share_label = label.clone();
                                pills = pills.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "share-pill-{}",
                                            share_path
                                        )))
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(border)
                                        .text_xs()
                                        .text_color(fg)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(accent.opacity(0.18)).border_color(accent))
                                        .child(label)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            move |_ev, window, cx| {
                                                let full = full_share.clone();
                                                let nm = share_label.clone();
                                                host_entity.update(cx, |input, cx| {
                                                    input.set_value(full, window, cx);
                                                });
                                                name_entity.update(cx, |input, cx| {
                                                    input.set_value(nm, window, cx);
                                                });
                                            },
                                        ),
                                );
                            }
                            col.child(pills)
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(rust_i18n::t!("cloud_share_hint").to_string()),
                        )
                    })
                    .child(field(
                        rust_i18n::t!("cloud_field_user").to_string(),
                        &user_input,
                    ))
                    .child(field(
                        rust_i18n::t!("cloud_field_password").to_string(),
                        &pass_input,
                    ))
                    .into_any_element(),
            )
        };

        // ── For OAuth, still show a name field at the top ──────────────────────
        let oauth_name: Option<AnyElement> = if is_oauth {
            Some(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(rust_i18n::t!("cloud_field_name").to_string()),
                    )
                    .child(crate::ui::text_input::bordered(&name_input))
                    .into_any_element(),
            )
        } else {
            None
        };

        // ── Access mode toggle (only for non-OAuth) ────────────────────────────
        let access_toggle: Option<AnyElement> = if !is_oauth && !native_smb {
            let view_br = view.clone();
            let view_mt = view.clone();
            let browse_sel = access == AccessKind::Access;
            Some(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(rust_i18n::t!("cloud_access_label").to_string()),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                div()
                                    .id("cloud-access-browse")
                                    .px_3()
                                    .py_0p5()
                                    .rounded(px(crate::ui::RADIUS))
                                    .border_1()
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(browse_sel, |d| {
                                        d.border_color(accent).bg(accent).text_color(accent_fg)
                                    })
                                    .when(!browse_sel, |d| {
                                        d.border_color(border)
                                            .text_color(muted)
                                            .hover(|h| h.border_color(accent.opacity(0.5)))
                                    })
                                    .child(rust_i18n::t!("cloud_access_browse").to_string())
                                    .tooltip(|window, cx| {
                                        access_tooltip(
                                            rust_i18n::t!("cloud_access_browse_tip").to_string(),
                                            window,
                                            cx,
                                        )
                                    })
                                    .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                        view_br.update(cx, |this, cx| {
                                            this.state.cloud.add_form.access = AccessKind::Access;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                div()
                                    .id("cloud-access-mount")
                                    .px_3()
                                    .py_0p5()
                                    .rounded(px(crate::ui::RADIUS))
                                    .border_1()
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(!browse_sel, |d| {
                                        d.border_color(accent).bg(accent).text_color(accent_fg)
                                    })
                                    .when(browse_sel, |d| {
                                        d.border_color(border)
                                            .text_color(muted)
                                            .hover(|h| h.border_color(accent.opacity(0.5)))
                                    })
                                    .child(rust_i18n::t!("cloud_access_mount").to_string())
                                    .tooltip(|window, cx| {
                                        access_tooltip(
                                            rust_i18n::t!("cloud_access_mount_tip").to_string(),
                                            window,
                                            cx,
                                        )
                                    })
                                    .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                                        view_mt.update(cx, |this, cx| {
                                            this.state.cloud.add_form.access = AccessKind::Mount;
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .into_any_element(),
            )
        } else {
            None
        };

        // ── Buttons ────────────────────────────────────────────────────────────
        let cancel_view = view.clone();
        let submit_view = view.clone();
        let busy = rclone_progress.is_some() || connecting;
        let connect_label = if connecting {
            rust_i18n::t!("cloud_connecting")
        } else {
            rust_i18n::t!("cloud_connect")
        };
        let buttons = h_flex()
            .justify_end()
            .gap_2()
            .child(
                div()
                    .id("cloud-add-cancel")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .text_sm()
                    .hover(|h| h.bg(border))
                    .child(rust_i18n::t!("cloud_cancel").to_string())
                    .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                        cancel_view.update(cx, |this, cx| {
                            this.close_add_cloud();
                            cx.notify();
                        });
                    }),
            )
            .child(
                div()
                    .id("cloud-add-connect")
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(accent)
                    .bg(accent)
                    .text_color(accent_fg)
                    .cursor_pointer()
                    .text_sm()
                    .when(busy, |d| d.opacity(0.5))
                    .when(!busy, |d| d.hover(|h| h.opacity(0.85)))
                    .child(connect_label.to_string())
                    .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                        if !busy {
                            submit_view.update(cx, |this, cx| {
                                this.submit_add_cloud(cx);
                                cx.notify();
                            });
                        }
                    }),
            );

        // ── Panel ──────────────────────────────────────────────────────────────
        let panel = v_flex()
            .w(px(420.))
            .bg(popover)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .p_4()
            .gap_3()
            .track_focus(&focus)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                match ev.keystroke.key.as_str() {
                    "escape" => {
                        this.close_add_cloud();
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "enter" => {
                        this.submit_add_cloud(cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(rust_i18n::t!("cloud_add_title").to_string()),
            )
            .child(service_picker)
            // The desktop-app tip is about cloud services, not network shares.
            .when(!native_smb, |panel| panel.child(native_hint))
            .children(oauth_name)
            .children(fields)
            .children(access_toggle)
            .children(progress_bar)
            .children(error_banner)
            .child(buttons);

        self.overlay_scrim_custom(
            "scrim-add-cloud",
            view,
            |this| this.close_add_cloud(),
            focus,
            panel.into_any_element(),
            cx,
        )
    }
}
