use super::*;

impl App {
    /// Ensure `self.preview_editor` exists and matches `path`/`lang`. If the path or
    /// language changed (new file selected), the old editor is dropped and a fresh
    /// `InputState` is created. Returns `true` when the editor is ready.
    pub(in crate::ui::inspector) fn ensure_preview_editor(
        &mut self,
        path: PathBuf,
        text: &str,
        lang: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let same = self.preview_editor.as_ref().is_some_and(|e| e.path == path);
        if same {
            return true;
        }
        let display_path = preview_source_name(&path);
        let ext = display_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                path.file_name()
                    .and_then(|f| f.to_str())
                    .unwrap_or("")
                    .to_string()
            });
        let show_ln = self
            .state
            .profiles
            .active()
            .scoped::<atlas_model::profiles::PreviewFeature>()
            .show_line_numbers;
        // New file — build a fresh code editor with syntax highlighting.
        let state_entity = crate::ui::text_input::code_editor(
            window,
            cx,
            gpui::SharedString::from(lang.to_string()),
            text,
            show_ln,
        );
        let syntax_provider = std::rc::Rc::new(
            crate::ui::syntax_provider::AtlasSyntaxTokensProvider::new(&ext),
        );
        state_entity.update(cx, |state, _cx| {
            state.lsp.semantic_tokens_provider = Some(syntax_provider);
        });
        let text_str = text.to_string();
        let sub = cx.subscribe_in(
            &state_entity,
            window,
            |this, st, ev: &InputEvent, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    let new_text = st.read(cx).value().to_string();
                    if let Some(editor) = &mut this.preview_editor {
                        editor.cached_text = new_text;
                        editor.dirty = true;
                    }
                    cx.notify();
                }
            },
        );
        self.preview_editor = Some(crate::app::PreviewEditor {
            state: state_entity,
            path,
            cached_text: text_str,
            dirty: false,
            editing: true,
            line_numbers: show_ln,
            ln_needs_sync: false,
            _sub: sub,
        });
        true
    }

    /// Code/text preview with real syntax highlighting via gpui-component's code editor.
    pub(in crate::ui::inspector) fn render_text_preview(
        &mut self,
        _muted: Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.state.focused_tile;
        let Some(PreviewResult::Text { text, .. }) = self.state.preview.results.get(&tab) else {
            return div().into_any_element();
        };
        let raw = text.clone();
        let path = self
            .shown_preview_path(tab)
            .unwrap_or_else(|| PathBuf::from("<preview>"));
        let lang = preview_language_for_path(&path);

        // Ensure the editor entity exists (creates lazily or on file change).
        self.ensure_preview_editor(path, &raw, lang, window, cx);

        let Some(editor) = self.preview_editor.as_ref() else {
            return div().into_any_element();
        };

        let state_ref = editor.state.clone();
        let (smooth_ease, smooth_boost) =
            crate::app::scroll_smooth_params(self.state.settings.scroll_smoothness);
        state_ref.update(cx, |state, _| {
            state.set_scroll_smooth(smooth_ease, smooth_boost);
        });
        let raw_for_copy = raw.clone();

        let (surface, border) = {
            let t = cx.theme();
            (t.secondary, t.border)
        };

        v_flex()
            .id("inspector-text")
            .group("preview-surface")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .gap_0()
            .bg(layer_color(surface, -0.02, 0.30))
            .border_1()
            .border_color(border.opacity(0.18))
            .rounded(px(10.))
            .overflow_hidden()
            .child(
                gpui_component::input::Input::new(&state_ref)
                    .disabled(editor.path.to_string_lossy().starts_with("remote-preview:"))
                    .h_full()
                    .appearance(false),
            )
            .child(self.render_floating_preview_controls(PreviewKind::Text, Some(raw_for_copy), cx))
            .into_any_element()
    }
}

pub(in crate::ui::inspector) fn preview_source_name(path: &Path) -> PathBuf {
    #[cfg(feature = "provider-host")]
    if path.to_string_lossy().starts_with("remote-preview:") {
        return atlas_model::remote_path::file_name(&path.to_string_lossy()).into();
    }
    path.to_path_buf()
}

pub(in crate::ui::inspector) fn preview_language_for_path(path: &Path) -> &'static str {
    let display_path = preview_source_name(path);
    let path = display_path.as_path();
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|f| f.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
        });
    match ext.as_str() {
        "rs" => "rust",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "py" | "pyw" => "python",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "cs" | "csx" => "c_sharp",
        "rb" | "rake" => "ruby",
        "php" => "php",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "sh" | "bash" | "zsh" => "bash",
        "ps1" => "powershell",
        "html" | "htm" | "xhtml" => "html",
        "css" | "scss" | "sass" | "less" => "css",
        "json" | "jsonc" | "json5" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "xml" | "svg" => "xml",
        "md" | "markdown" | "mdx" => "markdown",
        "sql" => "sql",
        "zig" => "zig",
        "lua" => "lua",
        "dart" => "dart",
        "vue" => "vue",
        "svelte" => "svelte",
        "astro" => "astro",
        "dockerfile" | "containerfile" => "dockerfile",
        "makefile" => "makefile",
        _ => "text",
    }
}
