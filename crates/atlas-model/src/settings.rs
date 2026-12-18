use std::path::PathBuf;
const fn default_thumbnail_cache_mb() -> usize {
    256
}

const fn default_true() -> bool {
    true
}

/// Extensions whose Windows Shell icon is embedded per file (executables,
/// shortcuts, icons, installers). Used by the mixed icon mode so icon themes
/// keep styling ordinary files while apps and shortcuts stay recognizable.
pub const DEFAULT_NATIVE_ICON_EXTENSIONS: &[&str] =
    &["exe", "lnk", "ico", "url", "msi", "scr", "cur", "cpl"];

pub fn is_native_executable_ext(ext: &str) -> bool {
    DEFAULT_NATIVE_ICON_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum CharacterKeyAction {
    #[default]
    TypeInFilter,
    SelectTypedItem,
    TriggerHotkey,
}

/// Which icon set file rows use. `Auto` keeps the historic behaviour: native
/// Windows Shell icons only under the "Atlas Windows" themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum IconStyle {
    #[default]
    Auto,
    /// Native Windows Shell icons (colored, per file type) in every theme.
    Windows,
    /// The installed icon theme (e.g. Flow Icons), or the built-in set.
    Theme,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ViewMode {
    #[default]
    Details,
    Grid,
    List,
    Miller,
    Tree,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum InspectorPlacement {
    #[default]
    Global,
    ActiveTab,
}

/// The subset of view/layout knobs that are saved *per profile* (sizes, view
/// mode, panel visibility, zoom). [`Settings`] holds the live working copy the UI
/// reads; switching profiles swaps this block in and out via
/// [`Settings::workspace`] / [`Settings::apply_workspace`], so call sites keep
/// reading `settings.*` unchanged.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub show_hidden: bool,
    pub show_sidebar: bool,
    pub sidebar_collapsed: bool,
    pub show_inspector: bool,
    pub inspector_placement: InspectorPlacement,
    pub view_mode: ViewMode,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    pub font_size: f32,
    pub font_family: String,
    pub thumbnail_size: f32,
    pub global_zoom: f32,
    #[serde(default = "default_grid_spacing")]
    pub grid_spacing: f32,
    pub vim_mode: bool,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            show_hidden: false,
            show_sidebar: true,
            sidebar_collapsed: false,
            show_inspector: false,
            inspector_placement: InspectorPlacement::Global,
            view_mode: ViewMode::Details,
            sidebar_width: 220.0,
            inspector_width: 560.0,
            font_size: 13.0,
            font_family: "Geist".to_string(),
            thumbnail_size: 128.0,
            global_zoom: 1.0,
            grid_spacing: default_grid_spacing(),
            vim_mode: false,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub single_click_folders_only: bool,
    pub scroll_overscroll: f32,
    pub character_key_action: CharacterKeyAction,
    pub filter_sticky: bool,
    #[serde(default = "default_thumbnail_cache_mb")]
    pub thumbnail_cache_mb: usize,
    pub show_hidden: bool,
    pub show_sidebar: bool,
    pub sidebar_collapsed: bool,
    pub show_inspector: bool,
    pub inspector_placement: InspectorPlacement,
    pub view_mode: ViewMode,
    /// Sort for folders without a remembered order, and for new tabs.
    /// `None` keeps the order of the folder navigated from.
    pub default_sort: Option<(crate::file_entry::SortColumn, crate::file_entry::SortDir)>,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    pub font_size: f32,
    pub font_family: String,
    pub thumbnail_size: f32,
    /// Legacy global recent folders. Migrated into per-profile prefs at startup.
    pub recent_folders: Vec<PathBuf>,
    pub global_zoom: f32,
    pub language: Option<String>,
    /// When true, all with_animation calls are bypassed: elements render at their
    /// final state immediately. Eliminates the per-frame repaint cost of running
    /// animations across multiple panes.
    pub disable_animations: bool,
    /// Mouse-wheel scroll smoothness, 0.0 (instant, no easing) … 1.0 (long silky
    /// glide). Maps to the gpui scroll handle's ease + per-notch boost. Global, like
    /// `disable_animations`. Trackpad (pixel-precise) input is unaffected.
    pub scroll_smoothness: f32,
    /// Show Atlas' custom top window bar. Turn off when the platform/window manager
    /// already provides chrome and the extra in-app strip is unwanted.
    pub show_titlebar: bool,
    /// When true, evicts thumbnails and shrinks collections when the window is inactive.
    pub eco_mode: bool,
    /// When true, the pane/tab layout is persisted to `session.json` when the
    /// window closes, so the next launch restores it. Off = the last explicit
    /// save (theme change, manual "Save Session" command) still applies.
    pub autosave_session: bool,
    /// Visually de-emphasize panes other than the focused pane.
    pub dim_inactive_panes: bool,
    /// Background opacity for Glass themes (0.20 to 1.00, default 0.80).
    #[serde(default = "default_glass_opacity")]
    pub glass_opacity: f32,
    /// `#rrggbb` accent applied on top of whichever theme is active; `None` keeps
    /// the theme's own accent.
    pub accent_override: Option<String>,
    /// Element spacing / gap in grid view (points, default 16.0).
    #[serde(default = "default_grid_spacing")]
    pub grid_spacing: f32,
    /// True after the first-run setup has been dismissed or completed.
    pub getting_started_seen: bool,
    /// Guide topics (by id) the user has practised to the end with the coach.
    pub guide_done: Vec<String>,
    pub vim_mode: bool,
    pub icon_style: IconStyle,
    /// On Windows, keep using the active icon theme for ordinary files while
    /// showing native embedded Windows icons for executables and shortcuts
    /// (`.exe`, `.lnk`, `.ico`, `.url`, `.msi`, `.scr`, `.cur`, `.cpl`).
    #[serde(default = "default_true")]
    pub native_executable_icons: bool,
    /// Show recursive folder sizes in Details and Tree views (instant via MFT/USN
    /// when Atlas Search Service is active, with non-blocking fallback otherwise).
    #[serde(default = "default_true")]
    pub show_folder_sizes: bool,
    /// Convert / Actions radial menu preferences.
    pub ring: RingPrefs,
    /// User-assigned custom icons for specific folders (`folder_path -> icon_image_path`).
    #[serde(default)]
    pub custom_folder_icons: std::collections::BTreeMap<String, String>,
    /// Windows: keep Atlas in the system tray (notification area) so closing
    /// the last window hides the taskbar button and leaves Atlas ready to open
    /// instantly from the tray (#74).
    #[serde(default)]
    pub run_in_system_tray: bool,
}

/// Convert / Actions ring preferences. Unknown action ids (from a newer or
/// older build) are ignored by the UI, so a stale list never breaks loading.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RingPrefs {
    /// Open on the Actions side instead of Convert.
    pub open_actions: bool,
    /// Visible actions, in ring order (ids from `convert::actions::Action::id`).
    pub actions: Vec<String>,
    /// Longest edge for "Resize", in pixels.
    pub resize_edge: u32,
    /// JPEG quality for "Compress".
    pub compress_quality: u8,
}

pub const RING_ACTION_IDS: [&str; 6] = [
    "resize",
    "rotate-right",
    "rotate-left",
    "strip-metadata",
    "compress",
    "compress-pdf",
];

impl Default for RingPrefs {
    fn default() -> Self {
        Self {
            open_actions: false,
            actions: RING_ACTION_IDS.iter().map(|id| (*id).to_string()).collect(),
            resize_edge: 1920,
            compress_quality: 80,
        }
    }
}

impl RingPrefs {
    pub fn shows(&self, id: &str) -> bool {
        self.actions.iter().any(|action| action == id)
    }
    /// Show/hide `id`, keeping the canonical order for re-added actions.
    pub fn set_shown(&mut self, id: &str, shown: bool) {
        self.actions.retain(|action| action != id);
        if shown {
            let rank = |a: &str| {
                RING_ACTION_IDS
                    .iter()
                    .position(|x| *x == a)
                    .unwrap_or(usize::MAX)
            };
            let at = self
                .actions
                .iter()
                .position(|action| rank(action) > rank(id))
                .unwrap_or(self.actions.len());
            self.actions.insert(at, id.to_string());
        }
    }
}

pub fn default_glass_opacity() -> f32 {
    0.80
}

pub fn default_grid_spacing() -> f32 {
    16.0
}

impl Settings {
    pub fn scroll_overscroll_fraction(&self) -> f32 {
        if self.scroll_overscroll.is_finite() {
            self.scroll_overscroll.clamp(0.0, 0.9)
        } else {
            0.0
        }
    }
    pub fn single_click_opens_folder(&self, is_dir: bool, clicks: usize, modified: bool) -> bool {
        self.single_click_folders_only && is_dir && clicks == 1 && !modified
    }

    /// Normalize a folder path key for `custom_folder_icons` lookup.
    fn folder_icon_key(folder: &std::path::Path) -> String {
        let s = folder.to_string_lossy();
        let trimmed = s.trim_end_matches(['/', '\\']);
        #[cfg(windows)]
        {
            trimmed.to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            trimmed.to_string()
        }
    }

    pub fn custom_folder_icon(&self, folder: &std::path::Path) -> Option<std::path::PathBuf> {
        let key = Self::folder_icon_key(folder);
        self.custom_folder_icons
            .get(&key)
            .map(std::path::PathBuf::from)
    }

    pub fn set_custom_folder_icon(
        &mut self,
        folder: &std::path::Path,
        icon: Option<std::path::PathBuf>,
    ) {
        let key = Self::folder_icon_key(folder);
        if let Some(icon_path) = icon {
            self.custom_folder_icons
                .insert(key, icon_path.to_string_lossy().into_owned());
        } else {
            self.custom_folder_icons.remove(&key);
        }
    }
    /// Snapshot the per-profile view/layout knobs out of the live settings.
    pub fn workspace(&self) -> Workspace {
        Workspace {
            show_hidden: self.show_hidden,
            show_sidebar: self.show_sidebar,
            sidebar_collapsed: self.sidebar_collapsed,
            show_inspector: self.show_inspector,
            inspector_placement: self.inspector_placement.clone(),
            view_mode: self.view_mode.clone(),
            sidebar_width: self.sidebar_width,
            inspector_width: self.inspector_width,
            font_size: self.font_size,
            font_family: self.font_family.clone(),
            thumbnail_size: self.thumbnail_size,
            global_zoom: self.global_zoom,
            grid_spacing: self.grid_spacing,
            vim_mode: self.vim_mode,
        }
    }

    /// Overlay a profile's saved knobs onto the live settings. Truly global
    /// fields (`language`, `disable_animations`) are left intact.
    pub fn apply_workspace(&mut self, ws: &Workspace) {
        self.show_hidden = ws.show_hidden;
        self.show_sidebar = ws.show_sidebar;
        self.sidebar_collapsed = ws.sidebar_collapsed;
        self.show_inspector = ws.show_inspector;
        self.inspector_placement = ws.inspector_placement.clone();
        self.view_mode = ws.view_mode.clone();
        self.sidebar_width = ws.sidebar_width;
        self.inspector_width = ws.inspector_width;
        self.font_size = ws.font_size;
        self.font_family.clone_from(&ws.font_family);
        self.thumbnail_size = ws.thumbnail_size;
        self.global_zoom = ws.global_zoom;
        self.grid_spacing = ws.grid_spacing;
        self.vim_mode = ws.vim_mode;
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            single_click_folders_only: false,
            scroll_overscroll: 0.0,
            character_key_action: CharacterKeyAction::TypeInFilter,
            icon_style: IconStyle::Auto,
            native_executable_icons: true,
            show_folder_sizes: true,
            filter_sticky: false,
            thumbnail_cache_mb: default_thumbnail_cache_mb(),
            show_hidden: false,
            show_sidebar: true,
            sidebar_collapsed: false,
            show_inspector: false,
            inspector_placement: InspectorPlacement::Global,
            view_mode: ViewMode::Details,
            default_sort: None,
            sidebar_width: 220.0,
            inspector_width: 560.0,
            font_size: 13.0,
            font_family: "Geist".to_string(),
            thumbnail_size: 128.0,
            recent_folders: Vec::new(),
            global_zoom: 1.0,
            language: None,
            disable_animations: false,
            scroll_smoothness: 0.6,
            show_titlebar: true,
            eco_mode: true,
            autosave_session: true,
            dim_inactive_panes: false,
            glass_opacity: default_glass_opacity(),
            accent_override: None,
            grid_spacing: default_grid_spacing(),
            getting_started_seen: false,
            guide_done: Vec::new(),
            vim_mode: false,
            ring: RingPrefs::default(),
            custom_folder_icons: std::collections::BTreeMap::new(),
            run_in_system_tray: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scroll_margin_defaults_to_zero_and_rejects_invalid_extents() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.scroll_overscroll_fraction(), 0.0);
        for (value, expected) in [
            (-1.0, 0.0),
            (0.0, 0.0),
            (0.4, 0.4),
            (5.0, 0.9),
            (f32::NAN, 0.0),
        ] {
            settings.scroll_overscroll = value;
            assert_eq!(settings.scroll_overscroll_fraction(), expected);
        }
    }

    #[test]
    fn single_click_never_launches_files_or_modified_folder_clicks() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.single_click_opens_folder(true, 1, false));
        settings.single_click_folders_only = true;
        assert!(settings.single_click_opens_folder(true, 1, false));
        assert!(!settings.single_click_opens_folder(false, 1, false));
        assert!(!settings.single_click_opens_folder(true, 1, true));
        assert!(!settings.single_click_opens_folder(true, 2, false));
        let saved = serde_json::to_string(&settings).unwrap();
        assert!(
            serde_json::from_str::<Settings>(&saved)
                .unwrap()
                .single_click_folders_only
        );
    }

    #[test]
    fn ring_prefs_load_from_old_and_partial_settings() {
        let old: Settings = serde_json::from_str(r#"{"font_size": 13.0}"#).unwrap();
        assert_eq!(old.ring, RingPrefs::default());
        let partial: Settings =
            serde_json::from_str(r#"{"ring": {"actions": ["compress", "future-action"]}}"#)
                .unwrap();
        assert_eq!(partial.ring.actions, ["compress", "future-action"]);
        assert_eq!(partial.ring.resize_edge, 1920);
        let mut ring = partial.ring;
        ring.set_shown("resize", true);
        ring.set_shown("compress", false);
        assert!(ring.shows("resize") && !ring.shows("compress"));
        assert_eq!(ring.actions[0], "resize");
    }

    #[test]
    fn settings_defaults_glass_opacity_when_absent() {
        let json = r#"{"font_size": 13.0}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!((s.glass_opacity - 0.80).abs() < 1e-4);
    }

    #[test]
    fn settings_preserves_custom_glass_opacity() {
        let json = r#"{"glass_opacity": 0.55}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!((s.glass_opacity - 0.55).abs() < 1e-4);
    }

    #[test]
    fn settings_defaults_grid_spacing_when_absent() {
        let json = r#"{"font_size": 13.0}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!((s.grid_spacing - 16.0).abs() < 1e-4);
    }

    #[test]
    fn settings_preserves_custom_grid_spacing() {
        let json = r#"{"grid_spacing": 24.0}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!((s.grid_spacing - 24.0).abs() < 1e-4);
    }

    #[test]
    fn custom_folder_icons_round_trip_and_reset() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        let folder = std::path::Path::new("/tmp/projects");
        let icon = std::path::PathBuf::from("/tmp/star.png");
        assert!(settings.custom_folder_icon(folder).is_none());
        settings.set_custom_folder_icon(folder, Some(icon.clone()));
        assert_eq!(settings.custom_folder_icon(folder), Some(icon));
        let json = serde_json::to_string(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(
            loaded.custom_folder_icon(folder),
            Some(std::path::PathBuf::from("/tmp/star.png"))
        );
        settings.set_custom_folder_icon(folder, None);
        assert!(settings.custom_folder_icon(folder).is_none());
    }

    #[test]
    fn settings_defaults_vim_mode_to_false() {
        let json = r#"{"font_size": 13.0}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!(!s.vim_mode);

        let ws: Workspace = serde_json::from_str(json).unwrap();
        assert!(!ws.vim_mode);
    }

    #[test]
    fn settings_preserves_vim_mode() {
        let json = r#"{"vim_mode": true}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert!(s.vim_mode);

        let ws: Workspace = serde_json::from_str(json).unwrap();
        assert!(ws.vim_mode);
    }

    #[test]
    fn workspace_roundtrip_vim_mode() {
        let mut s = Settings::default();
        assert!(!s.vim_mode);
        s.vim_mode = true;
        let ws = s.workspace();
        assert!(ws.vim_mode);

        let mut s2 = Settings::default();
        s2.apply_workspace(&ws);
        assert!(s2.vim_mode);
    }
}
