//! File Pilot–style right-click menu: a searchable overlay combining Atlas's own
//! commands (top) with the native Windows shell context menu (Open with, Send to,
//! 7-Zip, Properties, …) enumerated by the [`crate::shell_menu`] worker.
//!
//! The Atlas section is cross-platform; native items only appear on Windows.
//! Atlas rows dispatch the same boxed gpui actions the old `PopupMenu` used, so
//! all existing wiring is reused. Native rows are invoked through the worker.

use atlas_model::clamp::ClampLenient;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use atlas_model::ext_model::CommandRef;
use atlas_model::file_entry::{SortColumn, SortDir};
use atlas_model::settings::ViewMode;

use crate::ui::dg::{motion::RetainedSpring, DgTextInputState};
use gpui::{
    div, px, AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Pixels, Point, RenderImage, ScrollWheelEvent, Styled, Window,
};
use gpui_component::{kbd::Kbd, ActiveTheme};

use crate::app::App;
use crate::input::action::Action;
use crate::ui::icons::AtlasIcon;

#[cfg(feature = "ui-lab")]
pub mod diagnostic;

/// One native shell entry, ready for rendering (icon already a GPU texture).
#[derive(Clone)]
pub(crate) struct UiNativeItem {
    pub id: u32,
    pub title: String,
    pub verb: Option<String>,
    pub icon: Option<Arc<RenderImage>>,
    pub kind: UiItemKind,
    pub disabled: bool,
    pub is_default: bool,
}

// Shell command ids are bounded; reserve local ids for combined groups.
const OPEN_WITH_GROUP: u32 = u32::MAX;
const VIEW_GROUP: u32 = u32::MAX - 1;
#[cfg(windows)]
const NEW_GROUP: u32 = u32::MAX - 2;
const PASTE_LINK_GROUP: u32 = u32::MAX - 3;
const TAGS_GROUP: u32 = u32::MAX - 4;
/// "Sort by" in the background menu, for every view (#88).
const SORT_GROUP: u32 = u32::MAX - 5;

/// One open cascading flyout submenu panel anchored beside its parent item.
#[derive(Clone, Debug)]
pub(crate) struct FlyoutLevel {
    pub id: u32,
    /// Window-logical Y coordinate of the parent row that opened this flyout.
    pub anchor_y: f32,
    /// Selected selectable-row ordinal within this flyout (`None` until hovered/focused).
    pub selected: Option<usize>,
    /// Scroll offset for tall flyout menus (e.g., long Send To / New lists).
    pub scroll_top: f32,
    /// Keyboard navigation requested that the selected row be scrolled into view.
    pub scroll_to_selected: bool,
}

fn native_open_with(item: &UiNativeItem) -> bool {
    if item
        .verb
        .as_deref()
        .is_some_and(|verb| verb.eq_ignore_ascii_case("openwith"))
    {
        return true;
    }
    let label = item
        .title
        .replace('&', "")
        .trim()
        .trim_end_matches(['.', '…'])
        .to_lowercase();
    ["open with", "abrir con"]
        .iter()
        .any(|prefix| label == *prefix || label.starts_with(&format!("{prefix} ")))
}

#[derive(Clone)]
pub(crate) enum UiItemKind {
    Normal,
    Separator,
    Submenu { children: Option<Vec<UiNativeItem>> },
}

/// Last-known native items per selection kind, so the menu opens instantly with
/// the previous result while the real (slow) shell build refreshes it.
#[cfg(windows)]
#[derive(Default)]
pub(crate) struct NativeMenuCache {
    items: HashMap<String, Vec<UiNativeItem>>,
    /// Leaf clicked while the list was still a cached guess: `(menu_id, title,
    /// screen_pt)`. Invoked by title once the real `Built` arrives.
    pending: Option<(u64, String, (i32, i32))>,
}

#[cfg(windows)]
const NATIVE_CACHE_MAX: usize = 64;

fn is_unc_network_path(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    (s.starts_with(r"\\") && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\"))
        || s.starts_with(r"\\?\UNC\")
        || s.starts_with("//")
}

/// UNC/NAS directory classification that does not guess from the local file-extension
/// rule: UNC names are share-relative and may contain dots without being files (e.g.
/// `Build.v2`). Only targets whose final component has no file-name portion are decided
/// without metadata; anything else awaits the off-UI-thread resolution.
fn unc_network_path_is_dir(path: &std::path::Path) -> bool {
    path.file_name()
        .map(|name| !name.to_string_lossy().contains('.'))
        .unwrap_or(true)
}

/// Cache key for a selection: one token per path (`dir` or `.ext`), sorted.
/// `None` for huge selections or network paths (avoids blocking UI-thread stats).
#[cfg(windows)]
fn native_cache_key(
    paths: &[PathBuf],
    background: bool,
    is_dir_fn: impl Fn(&std::path::Path) -> bool,
) -> Option<String> {
    if background {
        return Some("bg".into());
    }
    if paths.is_empty() || paths.len() > 16 {
        return None;
    }
    let mut kinds: Vec<String> = paths
        .iter()
        .map(|p| {
            if is_dir_fn(p) {
                "dir".to_string()
            } else {
                p.extension()
                    .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                    .unwrap_or_default()
            }
        })
        .collect();
    kinds.sort();
    kinds.dedup();
    Some(format!("sel|{}", kinds.join(",")))
}

/// State for the open right-click menu. `None` on `App` when closed.
pub(crate) struct CtxMenuState {
    /// Monotonic id; stale `Built` events from a prior open are ignored.
    pub menu_id: u64,
    pub focus: FocusHandle,
    pub input: DgTextInputState,
    pub scroll_top: f32,
    pub scroll_motion: RetainedSpring,
    pub input_bounds: Option<gpui::Bounds<Pixels>>,
    pub input_line: Option<gpui::ShapedLine>,
    pub input_scroll_x: f32,
    pub input_drag: bool,
    pub scroll_drag: Option<f32>,
    pub blink_visible: bool,
    /// One timeline per opening; search, hover and native results never replay it.
    pub opened_at: Instant,
    /// Top-left of the panel, in window-logical pixels.
    pub anchor: Point<Pixels>,
    /// Physical screen pixels for the native `InvokeCommand` (`ptInvoke`).
    pub screen_pt: (i32, i32),
    // reason: retained for a future "rebuild menu" path; not read yet.
    #[allow(dead_code)]
    pub paths: Vec<PathBuf>,
    pub native: Vec<UiNativeItem>,
    /// True until the worker's `Built` event arrives (shows a skeleton row).
    pub loading: bool,
    /// `native` is a cached guess from a previous open: command ids are not valid
    /// until the real `Built` replaces it.
    pub stale: bool,
    /// Key under which the real result is cached (Windows).
    pub cache_key: Option<String>,
    /// Keyboard cursor into the flattened list of selectable rows.
    pub selected: usize,
    /// Keyboard navigation requested that the selected row be scrolled into view.
    pub scroll_to_selected: bool,
    /// Inline-expanded submenu ids (retained for title-preservation across stale refresh).
    pub expanded: HashSet<u32>,
    /// Open cascading flyout submenu panels (level 0 = child of root, level 1 = nested, ...).
    pub flyouts: Vec<FlyoutLevel>,
    /// Active keyboard focus level: `0` = root panel, `1..=flyouts.len()` = flyout panel.
    pub active_level: usize,
    /// True when opened on empty space (background), not on a file selection.
    pub background: bool,
    /// Extension commands that apply to the current selection (prefix `ext.`).
    pub ext_cmds: Vec<CommandRef>,
    /// Associated system desktop applications for "Open with..."
    pub desktop_apps: Vec<atlas_core::fs::desktop_apps::DesktopApp>,
    /// Cached Windows `ShellNew` templates for the background "New" submenu.
    #[cfg(windows)]
    pub shell_new_templates: Vec<atlas_win_space::shell_new::ShellNewTemplate>,
}

/// Atlas's own commands. Each maps to a label, icon and a boxed gpui action that
/// the root `Atlas` key context handles against the current selection.
#[derive(Clone, Copy, PartialEq)]
enum AtlasCmd {
    DiskCleanup,
    #[cfg(windows)]
    EjectDrive,
    #[cfg(windows)]
    FormatDrive,
    ProtectFolder,
    UnlockFolder,
    SetFolderIcon,
    ResetFolderIcon,
    ExtractHere,
    ExtractToFolder,
    ExtractTo,
    Convert,
    Compress,
    Open,
    Rename,
    Copy,
    Cut,
    Paste,
    #[cfg(any(windows, target_os = "linux"))]
    PasteShortcut,
    PasteSymlink,
    Trash,
    DeletePerm,
    Restore,
    Properties,
    NewFolder,
    NewFile,
    OpenTerminal,
    Refresh,
    SelectAll,
}

impl AtlasCmd {
    fn label(self) -> String {
        match self {
            Self::DiskCleanup => rust_i18n::t!("cleanup_open").to_string(),
            #[cfg(windows)]
            Self::EjectDrive => rust_i18n::t!("ctx_eject_drive").to_string(),
            #[cfg(windows)]
            Self::FormatDrive => rust_i18n::t!("ctx_format_drive").to_string(),
            Self::ProtectFolder => rust_i18n::t!("vault_context_protect").to_string(),
            Self::UnlockFolder => rust_i18n::t!("vault_context_unlock").to_string(),
            Self::SetFolderIcon => "Change folder icon...".to_string(),
            Self::ResetFolderIcon => "Reset folder icon".to_string(),
            Self::ExtractHere => rust_i18n::t!("ctx_extract_here").to_string(),
            Self::ExtractToFolder => rust_i18n::t!("ctx_extract_to_folders").to_string(),
            Self::ExtractTo => rust_i18n::t!("ctx_extract_to").to_string(),
            Self::Convert => rust_i18n::t!("convert_title").to_string(),
            Self::Compress => rust_i18n::t!("cmd_files_compress_title").to_string(),
            Self::Open => rust_i18n::t!("root_open").to_string(),
            Self::Rename => rust_i18n::t!("root_rename").to_string(),
            Self::Copy => rust_i18n::t!("root_copy").to_string(),
            Self::NewFolder => rust_i18n::t!("root_new_folder").to_string(),
            Self::NewFile => rust_i18n::t!("cmd_files_create_file_title").to_string(),
            Self::OpenTerminal => rust_i18n::t!("cmd_files_open_terminal_title").to_string(),
            Self::Refresh => rust_i18n::t!("cmd_nav_refresh_title").to_string(),
            Self::SelectAll => rust_i18n::t!("root_select_all").to_string(),
            Self::Cut => rust_i18n::t!("root_cut").to_string(),
            Self::Paste => rust_i18n::t!("root_paste").to_string(),
            #[cfg(any(windows, target_os = "linux"))]
            Self::PasteShortcut => rust_i18n::t!("cmd_paste_shortcut_title").to_string(),
            Self::PasteSymlink => rust_i18n::t!("cmd_paste_symlink_title").to_string(),
            Self::Trash => rust_i18n::t!("root_move_to_trash").to_string(),
            Self::DeletePerm => rust_i18n::t!("root_delete_permanently").to_string(),
            Self::Restore => rust_i18n::t!("root_restore").to_string(),
            Self::Properties => rust_i18n::t!("root_properties").to_string(),
        }
    }
    fn icon(self) -> Option<AtlasIcon> {
        match self {
            Self::DiskCleanup => Some(AtlasIcon::HardDrive),
            #[cfg(windows)]
            Self::EjectDrive => Some(AtlasIcon::Usb),
            #[cfg(windows)]
            Self::FormatDrive => Some(AtlasIcon::HardDrive),
            Self::ProtectFolder | Self::UnlockFolder => Some(AtlasIcon::Lock),
            Self::SetFolderIcon => Some(AtlasIcon::Image),
            Self::ResetFolderIcon => Some(AtlasIcon::ArrowCounterClockwise),
            Self::ExtractHere => Some(AtlasIcon::TrayArrowDown),
            Self::ExtractToFolder | Self::ExtractTo => Some(AtlasIcon::FolderOpen),
            Self::Convert => Some(AtlasIcon::ArrowClockwise),
            Self::Compress => Some(AtlasIcon::FileZip),
            Self::Open => Some(AtlasIcon::Eye),
            Self::Rename => Some(AtlasIcon::PencilSimple),
            Self::Copy => Some(AtlasIcon::Copy),
            Self::Cut => Some(AtlasIcon::Scissors),
            Self::Paste => Some(AtlasIcon::Clipboard),
            #[cfg(any(windows, target_os = "linux"))]
            Self::PasteShortcut => Some(AtlasIcon::Copy),
            Self::PasteSymlink => Some(AtlasIcon::Copy),
            Self::Trash => Some(AtlasIcon::Trash),
            Self::DeletePerm => Some(AtlasIcon::X),
            Self::Restore => Some(AtlasIcon::ArrowCounterClockwise),
            Self::Properties => Some(AtlasIcon::Gear),
            Self::NewFolder => Some(AtlasIcon::Folder),
            Self::NewFile => Some(AtlasIcon::File),
            Self::OpenTerminal => Some(AtlasIcon::Lightning),
            Self::Refresh => Some(AtlasIcon::ArrowClockwise),
            Self::SelectAll => Some(AtlasIcon::SelectionAll),
        }
    }

    fn command_id(self) -> &'static str {
        match self {
            Self::DiskCleanup => "disk.cleanup",
            #[cfg(windows)]
            Self::EjectDrive => "drive.eject",
            #[cfg(windows)]
            Self::FormatDrive => "drive.format",
            Self::ProtectFolder => "vault.protect",
            Self::UnlockFolder => "vault.unlock",
            Self::SetFolderIcon => "folder.set-icon",
            Self::ResetFolderIcon => "folder.reset-icon",
            Self::ExtractHere => "files.extract-here",
            Self::ExtractToFolder => "files.extract-to-folder",
            Self::ExtractTo => "files.extract-to",
            Self::Convert => "files.convert",
            Self::Compress => "files.compress",
            Self::Open => "selection.open",
            Self::Rename => "files.rename",
            Self::Copy => "files.copy",
            Self::Cut => "files.cut",
            Self::Paste => "files.paste",
            #[cfg(any(windows, target_os = "linux"))]
            Self::PasteShortcut => "files.paste-shortcut",
            Self::PasteSymlink => "files.paste-symlink",
            Self::Trash => "files.trash",
            Self::DeletePerm => "files.delete",
            Self::Refresh => "nav.refresh",
            Self::SelectAll => "edit.select-all",
            Self::Restore => "recycle.restore",
            Self::Properties => "files.properties",
            Self::NewFolder => "files.create-folder",
            Self::NewFile => "files.create-file",
            Self::OpenTerminal => "files.open-terminal",
        }
    }

    fn label_for(self, paths: &[PathBuf]) -> String {
        if self == Self::ExtractToFolder && paths.len() == 1 {
            let name = atlas_core::fs::archive::archive_stem(&paths[0]);
            return rust_i18n::t!("ctx_extract_to_named", name = name).to_string();
        }
        self.label()
    }
}

/// Explorer-style "View" submenu entries on the background menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewPreset {
    IconsXl,
    IconsLarge,
    IconsMedium,
    IconsSmall,
    List,
    Details,
    Tree,
    Columns,
}

const VIEW_PRESETS: &[ViewPreset] = &[
    ViewPreset::IconsXl,
    ViewPreset::IconsLarge,
    ViewPreset::IconsMedium,
    ViewPreset::IconsSmall,
    ViewPreset::List,
    ViewPreset::Details,
    ViewPreset::Tree,
    ViewPreset::Columns,
];

impl ViewPreset {
    fn label(self) -> String {
        match self {
            Self::IconsXl => rust_i18n::t!("view_icons_xl").to_string(),
            Self::IconsLarge => rust_i18n::t!("view_icons_large").to_string(),
            Self::IconsMedium => rust_i18n::t!("view_icons_medium").to_string(),
            Self::IconsSmall => rust_i18n::t!("view_icons_small").to_string(),
            Self::List => rust_i18n::t!("view_list").to_string(),
            Self::Details => rust_i18n::t!("view_details").to_string(),
            Self::Tree => rust_i18n::t!("view_tree").to_string(),
            Self::Columns => rust_i18n::t!("view_columns").to_string(),
        }
    }
    fn icon(self) -> AtlasIcon {
        match self {
            Self::IconsXl | Self::IconsLarge | Self::IconsMedium | Self::IconsSmall => {
                AtlasIcon::Grid
            }
            Self::List => AtlasIcon::List,
            Self::Details => AtlasIcon::Details,
            Self::Tree => AtlasIcon::TreeStructure,
            Self::Columns => AtlasIcon::Columns,
        }
    }
    /// Grid thumbnail size; these land on the toolbar slider's 16px steps.
    fn thumbnail_size(self) -> Option<f32> {
        match self {
            Self::IconsXl => Some(256.0),
            Self::IconsLarge => Some(160.0),
            Self::IconsMedium => Some(96.0),
            Self::IconsSmall => Some(64.0),
            _ => None,
        }
    }
    fn view_mode(self) -> ViewMode {
        match self {
            Self::List => ViewMode::List,
            Self::Details => ViewMode::Details,
            Self::Tree => ViewMode::Tree,
            Self::Columns => ViewMode::Miller,
            _ => ViewMode::Grid,
        }
    }
    /// The preset that best describes a pane's current view.
    fn current(mode: &ViewMode, thumbnail_size: f32) -> Self {
        match mode {
            ViewMode::List => Self::List,
            ViewMode::Details => Self::Details,
            ViewMode::Tree => Self::Tree,
            ViewMode::Miller => Self::Columns,
            ViewMode::Grid => VIEW_PRESETS
                .iter()
                .copied()
                .filter_map(|preset| {
                    preset
                        .thumbnail_size()
                        .map(|size| (preset, (size - thumbnail_size).abs()))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map_or(Self::IconsMedium, |(preset, _)| preset),
        }
    }
}

/// Atlas items for normal directory views. `true` = separator follows the item.
const ATLAS_ITEMS: &[(AtlasCmd, bool)] = &[
    (AtlasCmd::Open, false),
    (AtlasCmd::Convert, false),
    (AtlasCmd::Compress, false),
    (AtlasCmd::Rename, true),
    (AtlasCmd::Copy, false),
    (AtlasCmd::Cut, false),
    (AtlasCmd::Paste, true),
    (AtlasCmd::Trash, false),
    (AtlasCmd::DeletePerm, true),
    (AtlasCmd::Properties, false),
];

/// Atlas items shown when the current tab is the Recycle Bin.
const ATLAS_ITEMS_RECYCLE: &[(AtlasCmd, bool)] = &[
    (AtlasCmd::Restore, false),
    (AtlasCmd::Cut, false),
    (AtlasCmd::DeletePerm, true),
    (AtlasCmd::Properties, false),
];

/// Atlas items shown on right-click on empty background (no file selection).
const ATLAS_ITEMS_BACKGROUND: &[(AtlasCmd, bool)] = &[
    (AtlasCmd::NewFile, false),
    (AtlasCmd::NewFolder, false),
    (AtlasCmd::OpenTerminal, true),
    (AtlasCmd::Paste, true),
    (AtlasCmd::Refresh, false),
    (AtlasCmd::SelectAll, false),
];

/// One entry of the "Sort by" group: a column, or a direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortChoice {
    Column(SortColumn),
    Dir(SortDir),
}

const SORT_CHOICES: [SortChoice; 6] = [
    SortChoice::Column(SortColumn::Name),
    SortChoice::Column(SortColumn::Modified),
    SortChoice::Column(SortColumn::Size),
    SortChoice::Column(SortColumn::Extension),
    SortChoice::Dir(SortDir::Asc),
    SortChoice::Dir(SortDir::Desc),
];

impl SortChoice {
    fn label(self) -> String {
        match self {
            Self::Column(SortColumn::Name) => rust_i18n::t!("column_name"),
            Self::Column(SortColumn::Modified) => rust_i18n::t!("column_modified"),
            Self::Column(SortColumn::Size) => rust_i18n::t!("column_size"),
            Self::Column(SortColumn::Extension | SortColumn::Kind) => rust_i18n::t!("column_type"),
            Self::Dir(SortDir::Asc) => rust_i18n::t!("ctx_sort_ascending"),
            Self::Dir(SortDir::Desc) => rust_i18n::t!("ctx_sort_descending"),
        }
        .to_string()
    }

    fn is_active(self, (col, dir): &(SortColumn, SortDir)) -> bool {
        match self {
            Self::Column(choice) => choice == *col,
            Self::Dir(choice) => choice == *dir,
        }
    }
}

/// A logical (non-element) row, recomputed each frame and shared by the renderer
/// and the keyboard handler so selection indices always agree.
#[derive(Clone)]
enum CtxRow {
    Separator,
    Loading,
    Atlas {
        cmd: AtlasCmd,
    },
    Ext {
        ext_id: String,
        cmd_id: String,
        title: String,
    },
    Native {
        id: u32,
        title: String,
        icon: Option<Arc<RenderImage>>,
        depth: u8,
        submenu: bool,
        expanded: bool,
        disabled: bool,
        is_default: bool,
    },
    DesktopApp {
        app: atlas_core::fs::desktop_apps::DesktopApp,
        depth: u8,
        set_default: bool,
    },
    View {
        preset: ViewPreset,
        active: bool,
        depth: u8,
    },
    Sort {
        choice: SortChoice,
        active: bool,
        depth: u8,
    },
    Tag {
        id: atlas_model::tag_cache::TagId,
        name: String,
        color: [u8; 3],
        assigned: bool,
        depth: u8,
    },
    TagCreate {
        depth: u8,
    },
    #[cfg(windows)]
    ShellNewTemplate {
        index: usize,
        label: String,
        ext: String,
        depth: u8,
    },
}

impl CtxRow {
    fn selectable(&self) -> bool {
        matches!(
            self,
            CtxRow::Atlas { .. }
                | CtxRow::Ext { .. }
                | CtxRow::Native { .. }
                | CtxRow::DesktopApp { .. }
                | CtxRow::View { .. }
                | CtxRow::Sort { .. }
                | CtxRow::Tag { .. }
                | CtxRow::TagCreate { .. }
        ) || {
            #[cfg(windows)]
            {
                matches!(self, CtxRow::ShellNewTemplate { .. })
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

impl App {
    /// Determine whether `path` is a directory without running synchronous disk
    /// `stat()` on UNC/NAS paths or already-listed entries during UI rendering.
    /// `known_dir` carries directory knowledge gathered without a disk round-trip
    /// (sidebar bookmarks are folders by definition), so UNC targets such as
    /// `\\nas\share\Build.v2` keep directory actions.
    fn path_is_dir_nonblocking(&self, path: &std::path::Path, known_dir: Option<bool>) -> bool {
        if let Some(ts) = self.state.tab_states.get(&self.state.focused_tile) {
            if let Some(entry) = ts.entries.iter().find(|e| e.path() == path) {
                return entry.kind() == atlas_model::file_entry::FileKind::Dir;
            }
            for children in ts.tree.children.values() {
                if let Some(entry) = children.iter().find(|e| e.path() == path) {
                    return entry.kind() == atlas_model::file_entry::FileKind::Dir;
                }
            }
            for col in &ts.miller.columns {
                if let Some(entry) = col.entries.iter().find(|e| e.path() == path) {
                    return entry.kind() == atlas_model::file_entry::FileKind::Dir;
                }
            }
        }
        if let Some(known) = known_dir {
            // Known from context (e.g. a sidebar bookmark, which is a folder by
            // definition) without a disk stat.
            return known;
        }
        if is_unc_network_path(path) {
            // UNC/NAS directory membership is resolved by the network provider and
            // the UI thread must not run a blocking stat here, so the file extension
            // must not stand in for real metadata (e.g. `\\nas\share\Build.v2` is a
            // folder). Sidebar bookmarks pass their known directory type through
            // `known_dir`; unknown UNC targets are resolved off the UI thread instead
            // of being guessed from the extension here.
            return unc_network_path_is_dir(path);
        }
        path.is_dir()
    }

    /// Context-menu directory classification: sidebar bookmarks are folders by
    /// definition, so bookmark targets (including UNC network shares such as
    /// `\\nas\share\Build.v2`) keep directory actions without a disk probe.
    fn ctx_path_is_dir(&self, path: &std::path::Path) -> bool {
        self.path_is_dir_nonblocking(path, self.known_bookmark_dir(path))
    }

    /// Known directory type for a path gathered outside a disk round-trip; `None`
    /// when the surrounding context does not establish it (e.g. regular files).
    fn known_bookmark_dir(&self, path: &std::path::Path) -> Option<bool> {
        self.state
            .profiles
            .active()
            .bookmarks
            .iter()
            .any(|b| b.path.as_path() == path)
            .then_some(true)
    }

    /// Open the right-click menu for `paths` anchored at `anchor` (window-logical
    /// px). Sends a `Build` request to the shell worker (Windows).
    pub(crate) fn open_ctx_menu(
        &mut self,
        paths: Vec<PathBuf>,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.suppress_next_shell_ctx_menu {
            self.suppress_next_shell_ctx_menu = false;
            self.close_ctx_menu(cx);
            return;
        }
        if paths.is_empty() {
            return;
        }
        self.close_type_filter_menu(cx);
        self.close_breadcrumb_menu(cx);
        // Ensure tag associations for the right-clicked paths are loaded so the
        // hover "Tags >" submenu shows accurate checkmarks immediately.
        let unknown_tag_paths: Vec<PathBuf> = paths
            .iter()
            .filter(|p| !self.state.tag_cache.knows(p))
            .cloned()
            .collect();
        if !unknown_tag_paths.is_empty() {
            for p in &unknown_tag_paths {
                self.state.tag_cache.for_path.entry(p.clone()).or_default();
            }
            let _ = self
                .tag_db_tx
                .send(atlas_core::fs::tag_db::TagDbCmd::QueryTagsForPaths(
                    unknown_tag_paths,
                ));
        }
        self.ctx_menu_seq += 1;
        let menu_id = self.ctx_menu_seq;

        // Physical screen pixels for the eventual native invoke.
        let screen_pt = cursor_screen_pos();

        // Same-parent grouping: the native shell menu needs one parent folder,
        // except a single Windows drive root (e.g. `E:\`) which binds via
        // `SHBindToParent` (`This PC`) in the shell-menu worker.
        let same_parent = paths
            .first()
            .and_then(|p| p.parent())
            .map(|p0| paths.iter().all(|p| p.parent() == Some(p0)))
            .unwrap_or(false)
            || (cfg!(windows) && paths.len() == 1 && atlas_core::cleanup::is_drive_root(&paths[0]));

        let is_recycle_bin = self
            .state
            .active_tab_data()
            .is_some_and(|t| matches!(t.location, atlas_model::location::Location::RecycleBin));

        #[cfg(windows)]
        let loading = {
            // Skip the native shell Build for RecycleBin items: the $R paths are not
            // valid shell namespace objects and the native menu would duplicate Restore.
            if same_parent
                && !is_recycle_bin
                && !paths.iter().any(|p| atlas_core::vault::is_private_path(p))
            {
                if let Some(handle) = &self.shell_menu {
                    handle.send(crate::shell_menu::ShellMenuRequest::Build {
                        id: menu_id,
                        paths: paths.clone(),
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        #[cfg(not(windows))]
        let loading = {
            let _ = (same_parent, is_recycle_bin);
            false
        };

        #[cfg(windows)]
        let cache_key = if loading {
            native_cache_key(&paths, false, |p| self.ctx_path_is_dir(p))
        } else {
            None
        };
        #[cfg(not(windows))]
        let cache_key: Option<String> = None;
        #[cfg(windows)]
        let (native, loading, stale) = match cache_key
            .as_ref()
            .and_then(|k| self.ctx_native.items.get(k))
        {
            Some(cached) if loading => (cached.clone(), false, true),
            _ => (Vec::new(), loading, false),
        };
        #[cfg(not(windows))]
        let (native, stale): (Vec<UiNativeItem>, bool) = (Vec::new(), false);

        let selection: Vec<(Option<String>, bool)> = paths
            .iter()
            .map(|p| {
                (
                    p.extension().map(|e| e.to_string_lossy().to_lowercase()),
                    false,
                )
            })
            .collect();
        let ext_cmds = if paths.iter().any(|p| atlas_core::vault::is_private_path(p)) {
            Vec::new()
        } else {
            self.ext_registry.context_commands_for(&selection)
        };
        let desktop_apps = if paths.is_empty()
            || is_recycle_bin
            || paths.iter().any(|p| atlas_core::vault::is_private_path(p))
        {
            Vec::new()
        } else {
            paths
                .first()
                .map(|p| atlas_core::fs::desktop_apps::apps_for_file(p))
                .unwrap_or_default()
        };

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.ctx_menu = Some(CtxMenuState {
            menu_id,
            focus,
            input: DgTextInputState::new(""),
            scroll_top: 0.0,
            scroll_motion: RetainedSpring::new(0.0, Instant::now()),
            input_bounds: None,
            input_line: None,
            input_scroll_x: 0.0,
            input_drag: false,
            scroll_drag: None,
            blink_visible: true,
            opened_at: Instant::now(),
            anchor,
            screen_pt,
            paths,
            native,
            loading,
            stale,
            cache_key,
            selected: 0,
            scroll_to_selected: true,
            expanded: HashSet::new(),
            flyouts: Vec::new(),
            active_level: 0,
            background: false,
            ext_cmds,
            desktop_apps,
            #[cfg(windows)]
            shell_new_templates: Vec::new(),
        });
        // Cached pane content must drop its tooltip builder even if the pointer
        // has not moved (including a menu opened from the keyboard).
        self.notify_all_panes(cx);
        cx.notify();
    }

    /// Close the menu, dismissing the worker's COM objects (Windows).
    pub(crate) fn close_ctx_menu(&mut self, cx: &mut Context<Self>) {
        if self.ctx_menu.is_some() {
            self.cancel_command_shortcut_capture();
        }
        if let Some(state) = self.ctx_menu.take() {
            #[cfg(windows)]
            if let Some(handle) = &self.shell_menu {
                handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id: state.menu_id });
            }
            let _ = state;
        }

        cx.notify();
    }

    /// The existing foreground drain drives only blink edges, not continuous frames.
    pub(crate) fn tick_ctx_input_blink(&mut self) -> bool {
        let Some(menu) = self.ctx_menu.as_mut() else {
            return false;
        };
        let visible = self.command_shortcut_capture.is_none()
            && (menu.input.blink_epoch.elapsed().as_millis() / 530) % 2 == 0;
        let changed = visible != menu.blink_visible;
        menu.blink_visible = visible;
        changed
    }

    /// Drain shell-worker events into the open menu. Returns whether anything
    /// changed (so the event-driven drain repaints). Windows-only.
    #[cfg(windows)]
    pub(crate) fn drain_shell_menu_events(&mut self, cx: &mut Context<Self>) -> bool {
        use crate::shell_menu::ShellMenuEvent;
        let Some(handle) = self.shell_menu.clone() else {
            return false;
        };
        let events = handle.drain_events();
        if events.is_empty() {
            return false;
        }
        let mut dirty = false;
        for ev in events {
            match ev {
                ShellMenuEvent::Built { id, mut items } => {
                    // A leaf clicked on the cached guess: run it now by title.
                    if self.ctx_native.pending.as_ref().is_some_and(|p| p.0 == id) {
                        if let Some((_, title, screen_pt)) = self.ctx_native.pending.take() {
                            let hit = items.iter().find(|i| {
                                matches!(i.kind, crate::shell_menu::NativeItemKind::Normal)
                                    && !i.disabled
                                    && i.title == title
                            });
                            match hit {
                                Some(item) => {
                                    handle.send(crate::shell_menu::ShellMenuRequest::Invoke {
                                        id,
                                        item_id: item.id,
                                        screen_pt,
                                    })
                                }
                                None => {
                                    handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id })
                                }
                            }
                        }
                        continue;
                    }
                    let stale = self.ctx_menu.as_ref().map(|m| m.menu_id) != Some(id);
                    if stale {
                        handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id });
                        continue;
                    }
                    if self.ctx_menu.as_ref().is_some_and(|menu| !menu.background) {
                        // Only the selection menu provides Atlas Properties.
                        // Keep the native action in background menus and submenus.
                        items.retain(|item| !native_properties_item(item));
                    }
                    let ui = native_items_to_ui(items, cx);
                    let key = self.ctx_menu.as_ref().and_then(|m| m.cache_key.clone());
                    if let (Some(key), false) = (key, ui.is_empty()) {
                        if self.ctx_native.items.len() >= NATIVE_CACHE_MAX {
                            self.ctx_native.items.clear();
                        }
                        self.ctx_native.items.insert(key, ui.clone());
                    }
                    if let Some(m) = self.ctx_menu.as_mut() {
                        // Command ids changed: carry open flyout submenus over by title.
                        let mut reopen_flyouts: Vec<(Option<u32>, Option<String>, f32)> =
                            Vec::new();
                        let open_with_open = m.flyouts.iter().any(|f| f.id == OPEN_WITH_GROUP);
                        if m.stale {
                            for f in &m.flyouts {
                                let special = f.id == OPEN_WITH_GROUP
                                    || f.id == VIEW_GROUP
                                    || f.id == SORT_GROUP
                                    || f.id == NEW_GROUP
                                    || f.id == PASTE_LINK_GROUP
                                    || f.id == TAGS_GROUP;
                                if special {
                                    reopen_flyouts.push((Some(f.id), None, f.anchor_y));
                                } else if let Some(title) = submenu_title_by_id(&m.native, f.id) {
                                    reopen_flyouts.push((None, Some(title), f.anchor_y));
                                }
                            }
                            m.expanded.clear();
                            m.flyouts.clear();
                            m.active_level = 0;
                        }
                        m.native = ui;
                        m.loading = false;
                        m.stale = false;
                        if open_with_open {
                            for item in m.native.iter().filter(|item| {
                                native_open_with(item)
                                    && submenu_children_missing(std::slice::from_ref(item), item.id)
                            }) {
                                handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                                    id: m.menu_id,
                                    item_id: item.id,
                                });
                            }
                        }
                        for (special_id, title, anchor_y) in reopen_flyouts {
                            let resolved = special_id.or_else(|| {
                                title
                                    .as_deref()
                                    .and_then(|t| submenu_id_by_title(&m.native, t))
                            });
                            if let Some(sub) = resolved {
                                m.flyouts.push(FlyoutLevel {
                                    id: sub,
                                    anchor_y,
                                    selected: None,
                                    scroll_top: 0.0,
                                    scroll_to_selected: false,
                                });
                                if sub != OPEN_WITH_GROUP
                                    && sub != VIEW_GROUP
                                    && sub != SORT_GROUP
                                    && sub != NEW_GROUP
                                    && sub != PASTE_LINK_GROUP
                                    && sub != TAGS_GROUP
                                    && submenu_children_missing(&m.native, sub)
                                {
                                    handle.send(
                                        crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                                            id: m.menu_id,
                                            item_id: sub,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    dirty = true;
                }
                ShellMenuEvent::Prewarmed { key, items } => {
                    let selection: Vec<_> = items
                        .iter()
                        .filter(|item| !native_properties_item(item))
                        .cloned()
                        .collect();
                    let sel_key = format!("sel|{key}");
                    if !self.ctx_native.items.contains_key(&sel_key) {
                        let ui = native_items_to_ui(selection, cx);
                        self.ctx_native.items.insert(sel_key, ui);
                    }
                }
                ShellMenuEvent::SubmenuExpanded { id, item_id, items } => {
                    if self.ctx_menu.as_ref().map(|m| m.menu_id) != Some(id) {
                        continue;
                    }
                    let ui = native_items_to_ui(items, cx);
                    if let Some(m) = self.ctx_menu.as_mut() {
                        let mut slot = Some(ui);
                        fill_submenu(&mut m.native, item_id, &mut slot);
                    }
                    dirty = true;
                }
                ShellMenuEvent::InvokeDone { id, result } => {
                    if let Err(e) = result {
                        tracing::warn!(menu_id = id, "shell invoke failed: {e}");
                    }
                    // Stateful shell extensions (e.g. Link Shell Extension "Pick Link
                    // Source" → "Drop As..." / "Cancel Link Source Creation") change
                    // the items shown on the very next right-click; drop cached menus.
                    self.ctx_native.items.clear();
                    handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id });
                    if self.ctx_menu.as_ref().map(|m| m.menu_id) == Some(id) {
                        self.ctx_menu = None;
                    }
                    dirty = true;
                }
            }
        }
        if dirty {
            cx.notify();
        }
        dirty
    }

    /// The focus handle of the context menu's search input, for `sync_overlay_focus`.
    pub(crate) fn ctx_menu_focus(&self, cx: &Context<Self>) -> Option<FocusHandle> {
        let _ = cx;
        self.ctx_menu.as_ref().map(|menu| menu.focus.clone())
    }

    /// Build this frame's logical rows from the current query + native tree.
    fn ctx_menu_rows(&self, query: &str, scorer_query: &str) -> Vec<CtxRow> {
        let Some(state) = self.ctx_menu.as_ref() else {
            return Vec::new();
        };
        let is_recycle_bin = self
            .state
            .active_tab_data()
            .is_some_and(|t| matches!(t.location, atlas_model::location::Location::RecycleBin));
        let mut atlas_items = if state.background {
            ATLAS_ITEMS_BACKGROUND
        } else if is_recycle_bin {
            ATLAS_ITEMS_RECYCLE
        } else {
            ATLAS_ITEMS
        }
        .to_vec();
        let volume_root = !state.background
            && state.paths.len() == 1
            && atlas_core::cleanup::is_drive_root(&state.paths[0]);
        // A Windows drive gets a drive menu; a Linux mount point is also an
        // ordinary folder, so it keeps the folder actions and gains Disk cleanup.
        let drive_root = cfg!(windows) && volume_root;
        if drive_root {
            let mut items = vec![
                (AtlasCmd::Open, false),
                (AtlasCmd::Paste, true),
                (AtlasCmd::DiskCleanup, false),
            ];
            #[cfg(windows)]
            {
                let caps = atlas_win_space::drive_ops::drive_capabilities(&state.paths[0]);
                if caps.can_eject {
                    items.push((AtlasCmd::EjectDrive, false));
                }
                if caps.can_format {
                    items.push((AtlasCmd::FormatDrive, true));
                } else if let Some(last) = items.last_mut() {
                    last.1 = true;
                }
            }
            items.push((AtlasCmd::Properties, false));
            atlas_items = items;
        }
        if !state.background && !is_recycle_bin && !drive_root {
            let single_dir = state.paths.len() == 1 && self.ctx_path_is_dir(&state.paths[0]);
            if !single_dir {
                atlas_items.retain(|(cmd, _)| !matches!(cmd, AtlasCmd::Paste));
            }
            let in_archive = self
                .state
                .active_tab_data()
                .is_some_and(|t| t.location.is_archive());
            if in_archive {
                atlas_items.retain(|(cmd, _)| !matches!(cmd, AtlasCmd::Compress));
            }
            if state
                .paths
                .iter()
                .any(|p| atlas_core::vault::is_private_path(p))
            {
                atlas_items = vec![(AtlasCmd::UnlockFolder, false)];
            } else if single_dir && !in_archive {
                atlas_items.insert(2, (AtlasCmd::ProtectFolder, false));
                let has_custom_icon = state
                    .paths
                    .first()
                    .and_then(|p| self.state.settings.custom_folder_icon(p))
                    .is_some();
                atlas_items.insert(3, (AtlasCmd::SetFolderIcon, false));
                if has_custom_icon {
                    atlas_items.insert(4, (AtlasCmd::ResetFolderIcon, false));
                }
            } else if !in_archive
                && !state.paths.is_empty()
                && state.paths.iter().all(|p| {
                    !self.ctx_path_is_dir(p) && atlas_core::fs::archive::is_archive_path(p)
                })
            {
                // Place extraction actions right below Open on archive files.
                atlas_items.insert(1, (AtlasCmd::ExtractHere, false));
                atlas_items.insert(2, (AtlasCmd::ExtractToFolder, false));
                atlas_items.insert(3, (AtlasCmd::ExtractTo, true));
            }
        }
        if volume_root && !drive_root {
            atlas_items.push((AtlasCmd::DiskCleanup, false));
        }

        let show_tags_group = !state.background
            && !is_recycle_bin
            && !drive_root
            && !state.paths.is_empty()
            && !self
                .state
                .active_tab_data()
                .is_some_and(|t| t.location.is_archive())
            && !state
                .paths
                .iter()
                .any(|p| atlas_core::vault::is_private_path(p));
        let show_paste_link_group = atlas_items.iter().any(|(cmd, _)| *cmd == AtlasCmd::Paste);

        let current_view = self
            .state
            .active_tab_data()
            .map_or(ViewPreset::Details, |tab| {
                ViewPreset::current(&tab.view_mode, tab.thumbnail_size)
            });

        let q = query.trim();
        let active_root_flyout = state.flyouts.first().map(|f| f.id);
        let rows = if q.is_empty() {
            // Tree mode: submenus stay compact single rows and cascade sideways as
            // hover flyout panels instead of expanding inline down the column.
            let mut rows = Vec::new();
            if state.background {
                rows.push(CtxRow::Native {
                    id: VIEW_GROUP,
                    title: rust_i18n::t!("ctx_view").to_string(),
                    icon: None,
                    depth: 0,
                    submenu: true,
                    expanded: active_root_flyout == Some(VIEW_GROUP),
                    disabled: false,
                    is_default: false,
                });
                rows.push(CtxRow::Native {
                    id: SORT_GROUP,
                    title: rust_i18n::t!("ctx_sort_by").to_string(),
                    icon: None,
                    depth: 0,
                    submenu: true,
                    expanded: active_root_flyout == Some(SORT_GROUP),
                    disabled: false,
                    is_default: false,
                });
                #[cfg(windows)]
                if !state.shell_new_templates.is_empty() {
                    rows.push(CtxRow::Native {
                        id: NEW_GROUP,
                        title: rust_i18n::t!("ctx_new").to_string(),
                        icon: None,
                        depth: 0,
                        submenu: true,
                        expanded: active_root_flyout == Some(NEW_GROUP),
                        disabled: false,
                        is_default: false,
                    });
                }
                rows.push(CtxRow::Separator);
            }
            for (cmd, sep_after) in &atlas_items {
                // On Windows background menu, New File / New Folder live inside the
                // cascading "New >" submenu alongside ShellNew templates.
                #[cfg(windows)]
                if state.background
                    && !state.shell_new_templates.is_empty()
                    && matches!(cmd, AtlasCmd::NewFile | AtlasCmd::NewFolder)
                {
                    continue;
                }
                if *cmd == AtlasCmd::Properties && show_tags_group {
                    rows.push(CtxRow::Native {
                        id: TAGS_GROUP,
                        title: rust_i18n::t!("sidebar_tags").to_string(),
                        icon: None,
                        depth: 0,
                        submenu: true,
                        expanded: active_root_flyout == Some(TAGS_GROUP),
                        disabled: false,
                        is_default: false,
                    });
                }
                rows.push(CtxRow::Atlas { cmd: *cmd });
                if *cmd == AtlasCmd::Paste && show_paste_link_group {
                    rows.push(CtxRow::Native {
                        id: PASTE_LINK_GROUP,
                        title: rust_i18n::t!("ctx_paste_as").to_string(),
                        icon: None,
                        depth: 0,
                        submenu: true,
                        expanded: active_root_flyout == Some(PASTE_LINK_GROUP),
                        disabled: false,
                        is_default: false,
                    });
                }
                if *cmd == AtlasCmd::Open
                    && (!state.desktop_apps.is_empty() || state.native.iter().any(native_open_with))
                {
                    rows.push(CtxRow::Native {
                        id: OPEN_WITH_GROUP,
                        title: rust_i18n::t!("open_with").to_string(),
                        icon: None,
                        depth: 0,
                        submenu: true,
                        expanded: active_root_flyout == Some(OPEN_WITH_GROUP),
                        disabled: false,
                        is_default: false,
                    });
                }
                if *sep_after {
                    rows.push(CtxRow::Separator);
                }
            }
            if !state.ext_cmds.is_empty() {
                rows.push(CtxRow::Separator);
                for cmd in &state.ext_cmds {
                    rows.push(CtxRow::Ext {
                        ext_id: cmd.ext_id.clone(),
                        cmd_id: cmd.command.id.clone(),
                        title: cmd.command.title.clone(),
                    });
                }
            }
            if !state.native.is_empty() || state.loading {
                rows.push(CtxRow::Separator);
            }
            let native: Vec<_> = state
                .native
                .iter()
                .filter(|item| {
                    let hide_open_with = !state.background && native_open_with(item);
                    #[cfg(windows)]
                    let hide_native_new = state.background
                        && !state.shell_new_templates.is_empty()
                        && native_new_submenu(item);
                    #[cfg(not(windows))]
                    let hide_native_new = false;
                    !hide_open_with && !hide_native_new
                })
                .cloned()
                .collect();
            push_native_level(&native, active_root_flyout, &mut rows);
            if state.loading {
                rows.push(CtxRow::Loading);
            }
            rows
        } else {
            // Search mode: flatten every leaf (Atlas + native + ext + apps + templates), rank, emit flat.
            let _ = scorer_query;
            let mut cand_titles: Vec<String> = Vec::new();
            let mut cands: Vec<CtxRow> = Vec::new();

            for (cmd, _) in &atlas_items {
                cand_titles.push(cmd.label_for(&state.paths));
                cands.push(CtxRow::Atlas { cmd: *cmd });
            }
            if show_paste_link_group {
                #[cfg(any(windows, target_os = "linux"))]
                {
                    cand_titles.push(AtlasCmd::PasteShortcut.label_for(&state.paths));
                    cands.push(CtxRow::Atlas {
                        cmd: AtlasCmd::PasteShortcut,
                    });
                }
                cand_titles.push(AtlasCmd::PasteSymlink.label_for(&state.paths));
                cands.push(CtxRow::Atlas {
                    cmd: AtlasCmd::PasteSymlink,
                });
            }
            if show_tags_group {
                let profile_name = self.state.profiles.active().name.clone();
                let tags_label = rust_i18n::t!("sidebar_tags").to_string();
                for def in self.state.tag_cache.visible_defs(&profile_name) {
                    let assigned = !state.paths.is_empty()
                        && state
                            .paths
                            .iter()
                            .all(|p| self.state.tag_cache.tags_of(p).contains(&def.id));
                    cand_titles.push(format!("{tags_label} {}", def.name));
                    cands.push(CtxRow::Tag {
                        id: def.id,
                        name: def.name.clone(),
                        color: def.color,
                        assigned,
                        depth: 0,
                    });
                }
                cand_titles.push(format!("{tags_label} {}", rust_i18n::t!("ctx_new_tag")));
                cands.push(CtxRow::TagCreate { depth: 0 });
            }
            if state.background {
                for preset in VIEW_PRESETS {
                    cand_titles.push(format!("{} {}", rust_i18n::t!("ctx_view"), preset.label()));
                    cands.push(CtxRow::View {
                        preset: *preset,
                        active: *preset == current_view,
                        depth: 0,
                    });
                }
                let sort = self.focused_sort();
                for choice in SORT_CHOICES {
                    cand_titles.push(format!(
                        "{} {}",
                        rust_i18n::t!("ctx_sort_by"),
                        choice.label()
                    ));
                    cands.push(CtxRow::Sort {
                        choice,
                        active: choice.is_active(&sort),
                        depth: 0,
                    });
                }
                #[cfg(windows)]
                for (index, tpl) in state.shell_new_templates.iter().enumerate() {
                    cand_titles.push(format!(
                        "{} {} ({})",
                        rust_i18n::t!("ctx_new"),
                        tpl.label,
                        tpl.ext
                    ));
                    cands.push(CtxRow::ShellNewTemplate {
                        index,
                        label: tpl.label.clone(),
                        ext: tpl.ext.clone(),
                        depth: 0,
                    });
                }
            }
            for app in &state.desktop_apps {
                cand_titles.push(format!("{} {}", rust_i18n::t!("open_with"), app.name));
                cands.push(CtxRow::DesktopApp {
                    app: app.clone(),
                    depth: 0,
                    set_default: false,
                });
            }
            for cmd in &state.ext_cmds {
                cand_titles.push(cmd.command.title.clone());
                cands.push(CtxRow::Ext {
                    ext_id: cmd.ext_id.clone(),
                    cmd_id: cmd.command.id.clone(),
                    title: cmd.command.title.clone(),
                });
            }
            collect_native_leaves(&state.native, "", &mut cand_titles, &mut cands);

            // Rank via the shared fuzzy matcher (best first). The scorer needs
            // &mut self, which we don't have here; ranking is done in the caller.
            let order = rank_titles(q, &cand_titles);
            order
                .into_iter()
                .map(|i| std::mem::replace(&mut cands[i], CtxRow::Separator))
                .filter(|r| r.selectable())
                .collect()
        };
        sanitize_separators(rows)
    }

    /// Build direct rows for one cascading flyout submenu panel (`group_id`).
    fn ctx_submenu_rows(&self, group_id: u32, active_child_flyout: Option<u32>) -> Vec<CtxRow> {
        let Some(state) = self.ctx_menu.as_ref() else {
            return Vec::new();
        };
        let current_view = self
            .state
            .active_tab_data()
            .map_or(ViewPreset::Details, |tab| {
                ViewPreset::current(&tab.view_mode, tab.thumbnail_size)
            });
        let mut rows = Vec::new();
        if group_id == PASTE_LINK_GROUP {
            #[cfg(any(windows, target_os = "linux"))]
            rows.push(CtxRow::Atlas {
                cmd: AtlasCmd::PasteShortcut,
            });
            rows.push(CtxRow::Atlas {
                cmd: AtlasCmd::PasteSymlink,
            });
            return rows;
        }
        if group_id == TAGS_GROUP {
            let profile_name = self.state.profiles.active().name.clone();
            let mut had_tags = false;
            for def in self.state.tag_cache.visible_defs(&profile_name) {
                had_tags = true;
                let assigned = !state.paths.is_empty()
                    && state
                        .paths
                        .iter()
                        .all(|p| self.state.tag_cache.tags_of(p).contains(&def.id));
                rows.push(CtxRow::Tag {
                    id: def.id,
                    name: def.name.clone(),
                    color: def.color,
                    assigned,
                    depth: 1,
                });
            }
            if had_tags {
                rows.push(CtxRow::Separator);
            }
            rows.push(CtxRow::TagCreate { depth: 1 });
            return sanitize_separators(rows);
        }
        if group_id == VIEW_GROUP {
            for preset in VIEW_PRESETS {
                rows.push(CtxRow::View {
                    preset: *preset,
                    active: *preset == current_view,
                    depth: 1,
                });
            }
            return rows;
        }
        if group_id == SORT_GROUP {
            let sort = self.focused_sort();
            for choice in SORT_CHOICES {
                if choice == SortChoice::Dir(SortDir::Asc) {
                    rows.push(CtxRow::Separator);
                }
                rows.push(CtxRow::Sort {
                    choice,
                    active: choice.is_active(&sort),
                    depth: 1,
                });
            }
            return rows;
        }
        #[cfg(windows)]
        if group_id == NEW_GROUP {
            rows.push(CtxRow::Atlas {
                cmd: AtlasCmd::NewFolder,
            });
            rows.push(CtxRow::Atlas {
                cmd: AtlasCmd::NewFile,
            });
            if !state.shell_new_templates.is_empty() {
                rows.push(CtxRow::Separator);
                for (index, tpl) in state.shell_new_templates.iter().enumerate() {
                    rows.push(CtxRow::ShellNewTemplate {
                        index,
                        label: tpl.label.clone(),
                        ext: tpl.ext.clone(),
                        depth: 1,
                    });
                }
            }
            return sanitize_separators(rows);
        }
        if group_id == OPEN_WITH_GROUP {
            for app in &state.desktop_apps {
                rows.push(CtxRow::DesktopApp {
                    app: app.clone(),
                    depth: 1,
                    set_default: false,
                });
            }
            if !state.desktop_apps.is_empty() {
                rows.push(CtxRow::Separator);
                for app in &state.desktop_apps {
                    rows.push(CtxRow::DesktopApp {
                        app: app.clone(),
                        depth: 1,
                        set_default: true,
                    });
                }
            }
            for native in state.native.iter().filter(|item| native_open_with(item)) {
                match &native.kind {
                    UiItemKind::Submenu {
                        children: Some(children),
                    } => push_native_level(children, active_child_flyout, &mut rows),
                    UiItemKind::Submenu { children: None } => rows.push(CtxRow::Loading),
                    _ => push_native_level(
                        std::slice::from_ref(native),
                        active_child_flyout,
                        &mut rows,
                    ),
                }
            }
            return sanitize_separators(rows);
        }
        match find_native_submenu(&state.native, group_id) {
            Some(Some(children)) => push_native_level(children, active_child_flyout, &mut rows),
            Some(None) => rows.push(CtxRow::Loading),
            None => {}
        }
        sanitize_separators(rows)
    }

    fn build_menu_ink(
        &self,
        rows: &[CtxRow],
        menu_paths: &[PathBuf],
        is_flyout: bool,
    ) -> Vec<crate::ui::dg::menu::MenuRow> {
        let mut ink = Vec::with_capacity(rows.len());
        for row in rows {
            use crate::ui::dg::menu::{MenuIcon, MenuRow, MenuRowKind};
            let mut item = MenuRow {
                kind: MenuRowKind::Item,
                label: "".into(),
                icon: None,
                shortcut: None,
                shortcut_editable: false,
                shortcut_recording: false,
                depth: 0,
                disabled: false,
                emphasized: false,
                submenu: false,
                expanded: false,
            };
            match row {
                CtxRow::Separator => item.kind = MenuRowKind::Separator,
                CtxRow::Loading => {
                    item.kind = MenuRowKind::Loading;
                    item.label = rust_i18n::t!("palette_searching").to_string().into();
                }
                CtxRow::Atlas { cmd } => {
                    item.label = cmd.label_for(menu_paths).into();
                    item.icon = cmd.icon().map(MenuIcon::Theme);
                    let command_id = cmd.command_id();
                    item.shortcut_editable = crate::input::commands::command_remappable(command_id);
                    item.shortcut_recording =
                        self.command_shortcut_capture.as_deref() == Some(command_id);
                    item.shortcut = Some(if item.shortcut_recording {
                        rust_i18n::t!("palette_shortcut_recording").into()
                    } else if let Some(key) = self.command_shortcut_keystroke(command_id) {
                        Kbd::format(&key).into()
                    } else {
                        rust_i18n::t!("palette_shortcut_none").into()
                    });
                }
                CtxRow::Ext { title, .. } => {
                    item.label = title.clone().into();
                    item.icon = Some(MenuIcon::Theme(AtlasIcon::PuzzlePiece));
                }
                CtxRow::Native {
                    id,
                    title,
                    icon,
                    submenu,
                    expanded,
                    disabled,
                    is_default,
                    ..
                } => {
                    item.label = title.clone().into();
                    item.icon = if *id == OPEN_WITH_GROUP {
                        Some(MenuIcon::Theme(AtlasIcon::Grid))
                    } else if *id == VIEW_GROUP {
                        Some(MenuIcon::Theme(AtlasIcon::Eye))
                    } else if *id == SORT_GROUP {
                        Some(MenuIcon::Theme(AtlasIcon::SortAscending))
                    } else if *id == PASTE_LINK_GROUP {
                        Some(MenuIcon::Theme(AtlasIcon::Clipboard))
                    } else if *id == TAGS_GROUP {
                        Some(MenuIcon::Theme(AtlasIcon::Tag))
                    } else {
                        #[cfg(windows)]
                        if *id == NEW_GROUP {
                            Some(MenuIcon::Theme(AtlasIcon::File))
                        } else {
                            icon.clone().map(MenuIcon::Image)
                        }
                        #[cfg(not(windows))]
                        {
                            icon.clone().map(MenuIcon::Image)
                        }
                    };
                    item.depth = 0;
                    item.submenu = *submenu;
                    item.expanded = *expanded;
                    item.disabled = *disabled;
                    item.emphasized = *is_default;
                }
                CtxRow::View {
                    preset,
                    active,
                    depth,
                } => {
                    item.label = if *depth == 0 && !is_flyout {
                        format!("{} {}", rust_i18n::t!("ctx_view"), preset.label())
                    } else {
                        preset.label()
                    }
                    .into();
                    item.icon = Some(MenuIcon::Theme(preset.icon()));
                    item.depth = 0;
                    item.emphasized = *active;
                    if *active {
                        item.shortcut = Some("\u{2713}".into());
                    }
                }
                CtxRow::Sort {
                    choice,
                    active,
                    depth,
                } => {
                    item.label = if *depth == 0 && !is_flyout {
                        format!("{} {}", rust_i18n::t!("ctx_sort_by"), choice.label())
                    } else {
                        choice.label()
                    }
                    .into();
                    item.depth = 0;
                    item.emphasized = *active;
                    if *active {
                        item.shortcut = Some("\u{2713}".into());
                    }
                }
                CtxRow::Tag {
                    name,
                    color,
                    assigned,
                    depth,
                    ..
                } => {
                    item.label = if *depth == 0 && !is_flyout {
                        format!("{} {}", rust_i18n::t!("sidebar_tags"), name)
                    } else {
                        name.clone()
                    }
                    .into();
                    let dot_hsla = gpui::rgb_to_hsla(gpui::rgb(
                        (u32::from(color[0]) << 16)
                            | (u32::from(color[1]) << 8)
                            | u32::from(color[2]),
                    ));
                    item.icon = Some(MenuIcon::ColorDot(dot_hsla));
                    item.depth = 0;
                    item.emphasized = *assigned;
                    if *assigned {
                        item.shortcut = Some("\u{2713}".into());
                    }
                }
                CtxRow::TagCreate { depth } => {
                    item.label = if *depth == 0 && !is_flyout {
                        format!(
                            "{} {}",
                            rust_i18n::t!("sidebar_tags"),
                            rust_i18n::t!("ctx_new_tag")
                        )
                    } else {
                        rust_i18n::t!("ctx_new_tag").to_string()
                    }
                    .into();
                    item.icon = Some(MenuIcon::Theme(AtlasIcon::Plus));
                    item.depth = 0;
                }
                CtxRow::DesktopApp {
                    app,
                    depth,
                    set_default,
                } => {
                    item.label = if *set_default {
                        format!("Always open with {}", app.name)
                    } else if *depth == 0 && !is_flyout {
                        format!("{} {}", rust_i18n::t!("open_with"), app.name)
                    } else {
                        app.name.clone()
                    }
                    .into();
                    item.depth = 0;
                    item.icon = Some(MenuIcon::Theme(if *set_default {
                        AtlasIcon::Check
                    } else {
                        AtlasIcon::Eye
                    }));
                }
                #[cfg(windows)]
                CtxRow::ShellNewTemplate {
                    label, ext, depth, ..
                } => {
                    item.label = if *depth == 0 && !is_flyout {
                        format!("{} {}", rust_i18n::t!("ctx_new"), label)
                    } else {
                        label.clone()
                    }
                    .into();
                    item.shortcut = Some(ext.clone().into());
                    item.depth = 0;
                    let ext_clean = ext.trim_start_matches('.');
                    let dummy = std::path::PathBuf::from(format!("template.{ext_clean}"));
                    item.icon = match self.row_icon_for_entry(
                        &dummy,
                        &atlas_model::file_entry::FileKind::File,
                        Some(ext_clean),
                    ) {
                        crate::ui::file_icons::FileIcon::IconTexture(tex) => {
                            Some(MenuIcon::Image(tex.for_size(16.0)))
                        }
                        crate::ui::file_icons::FileIcon::PreviewTexture(tex) => {
                            Some(MenuIcon::Image(tex.clone()))
                        }
                        crate::ui::file_icons::FileIcon::Builtin { .. } => {
                            Some(MenuIcon::Theme(AtlasIcon::File))
                        }
                    };
                }
            }
            ink.push(item);
        }
        ink
    }

    /// Open (or switch) a cascading flyout submenu at `level` (`0` = child of root).
    fn open_ctx_flyout(&mut self, level: usize, id: u32, anchor_y: f32, select_first: bool) {
        let Some(menu) = self.ctx_menu.as_mut() else {
            return;
        };
        if menu.flyouts.get(level).is_some_and(|f| f.id == id) {
            menu.flyouts[level].anchor_y = anchor_y;
            if select_first {
                menu.flyouts[level].selected = Some(0);
                menu.flyouts[level].scroll_to_selected = true;
            }
            return;
        }
        menu.flyouts.truncate(level);
        menu.flyouts.push(FlyoutLevel {
            id,
            anchor_y,
            selected: select_first.then_some(0),
            scroll_top: 0.0,
            scroll_to_selected: false,
        });
        let menu_id = menu.menu_id;
        let stale = menu.stale;
        #[cfg(windows)]
        if !stale {
            if let Some(handle) = &self.shell_menu {
                if id == OPEN_WITH_GROUP {
                    for item in menu.native.iter().filter(|item| {
                        native_open_with(item)
                            && submenu_children_missing(std::slice::from_ref(item), item.id)
                    }) {
                        handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                            id: menu_id,
                            item_id: item.id,
                        });
                    }
                } else if id != VIEW_GROUP
                    && id != SORT_GROUP
                    && id != NEW_GROUP
                    && id != PASTE_LINK_GROUP
                    && id != TAGS_GROUP
                    && submenu_children_missing(&menu.native, id)
                {
                    handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                        id: menu_id,
                        item_id: id,
                    });
                }
            }
        }
        #[cfg(not(windows))]
        let _ = (menu_id, stale);
    }

    /// Render the context-menu overlay layer (scrim + anchored panel + cascading flyouts).
    pub(crate) fn render_ctx_menu_layer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (fg, muted, border, accent, accent_fg, bg, radius) = {
            let t = cx.theme();
            (
                t.popover_foreground,
                t.muted_foreground,
                t.border,
                t.accent,
                t.accent_foreground,
                t.popover,
                f32::from(t.radius),
            )
        };
        let query = self
            .ctx_menu
            .as_ref()
            .map(|menu| menu.input.text.clone())
            .unwrap_or_default();

        let rows = self.ctx_menu_rows(&query, &query);
        let selectable_count = rows.iter().filter(|row| row.selectable()).count();
        if let Some(state) = self.ctx_menu.as_mut() {
            if selectable_count == 0 {
                state.selected = 0;
            } else if state.selected >= selectable_count {
                state.selected = selectable_count - 1;
                state.scroll_to_selected = true;
            }
            if !query.trim().is_empty() {
                state.flyouts.clear();
                state.active_level = 0;
            }
        }
        let state = self.ctx_menu.as_ref();
        let reveal_ms = if self.state.settings.disable_animations {
            f32::MAX
        } else {
            state.map_or(f32::MAX, |s| s.opened_at.elapsed().as_secs_f32() * 1000.0)
        };
        let reveal_duration = crate::ui::motion::MENU_REVEAL_MS
            + crate::ui::motion::MENU_STAGGER_MS * crate::ui::motion::MENU_STAGGER_CAP as u64;
        if reveal_ms < reveal_duration as f32 {
            window.request_animation_frame();
        }
        let (anchor, selected) = state
            .map(|s| (s.anchor, s.selected))
            .unwrap_or((Point::default(), 0));

        // Clamp the panel into the window so it never spills off an edge.
        let win = window.bounds().size;
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        let width = (340.0 * zoom).min((f32::from(win.width) - 12.0).max(1.0));
        let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
        let (ww, wh) = (f32::from(win.width), f32::from(win.height));
        const MAX_H: f32 = 640.;
        const V_MARGIN: f32 = 72.;
        let input_h = 40.0 * zoom;
        let content_h = (rows.iter().map(ctx_row_height).sum::<f32>() + 8.0) * zoom;
        let max_h = MAX_H.min((wh - V_MARGIN * 2.0).max(180.0));
        // Include the bottom border so a fitting list does not acquire a
        // one-pixel overflow and paint an unnecessary full-height scrollbar.
        let est_h = (content_h + input_h + zoom).min(max_h);
        let list_h = est_h - input_h;
        let left = ax.min((ww - width - 6.0).max(6.0)).max(6.0);
        let top = ay.min((wh - est_h - 6.0).max(6.0)).max(6.0);

        let view = cx.entity();

        // Logical rows remain the command authority; DG only receives ink and ids.
        let selected_child_idx = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.selectable())
            .nth(selected)
            .map(|(index, _)| index);
        let menu_paths = self
            .ctx_menu
            .as_ref()
            .map(|m| m.paths.clone())
            .unwrap_or_default();
        let ink = self.build_menu_ink(&rows, &menu_paths, false);
        let root_row_tops: Arc<Vec<f32>> = Arc::new({
            let mut acc = 4.0 * zoom;
            let mut tops = Vec::with_capacity(ink.len());
            for row in &ink {
                tops.push(acc);
                acc += row.height(zoom);
            }
            tops
        });
        // The list now has a single layout child. Keyboard visibility uses pixel slots.
        if self
            .ctx_menu
            .as_ref()
            .is_some_and(|state| state.scroll_to_selected)
        {
            if let Some(index) = selected_child_idx {
                let row_top = root_row_tops.get(index).copied().unwrap_or(0.0);
                let row_bottom = row_top + ink[index].height(zoom);
                let scroll_top = self.ctx_menu.as_ref().map_or(0.0, |menu| menu.scroll_top);
                let viewport = (list_h - zoom).max(1.0);
                let next = crate::ui::dg::menu::visible_scroll_top(
                    scroll_top, viewport, row_top, row_bottom,
                );
                if let Some(menu) = self.ctx_menu.as_mut() {
                    menu.scroll_top = next;
                }
            }
            if let Some(state) = self.ctx_menu.as_mut() {
                state.scroll_to_selected = false;
            }
        }
        let menu_id = self.ctx_menu.as_ref().map_or(0, |state| state.menu_id);
        let snapshot = Rc::new(rows);
        let hover_rows = snapshot.clone();
        let hover_tops = root_row_tops.clone();
        let hover_view = view.clone();
        let is_search_mode = !query.trim().is_empty();
        let on_hover = Rc::new(
            move |index: usize, _window: &mut Window, cx: &mut gpui::App| {
                let ordinal = hover_rows
                    .iter()
                    .take(index)
                    .filter(|row| row.selectable())
                    .count();
                let hovered_submenu = hover_rows.get(index).and_then(|row| match row {
                    CtxRow::Native {
                        id, submenu: true, ..
                    } => Some(*id),
                    _ => None,
                });
                let row_top_rel = hover_tops.get(index).copied().unwrap_or(0.0);
                hover_view.update(cx, |this, cx| {
                    let mut changed = false;
                    let scroll_top = this.ctx_menu.as_ref().map_or(0.0, |m| m.scroll_top);
                    if let Some(state) = this
                        .ctx_menu
                        .as_mut()
                        .filter(|state| state.menu_id == menu_id)
                    {
                        if state.selected != ordinal {
                            state.selected = ordinal;
                            changed = true;
                        }
                        if state.active_level != 0 {
                            state.active_level = 0;
                            changed = true;
                        }
                    } else {
                        return;
                    }
                    if !is_search_mode {
                        if let Some(sub_id) = hovered_submenu {
                            let anchor_y = top + input_h + row_top_rel - scroll_top;
                            let was_open = this
                                .ctx_menu
                                .as_ref()
                                .is_some_and(|m| m.flyouts.first().is_some_and(|f| f.id == sub_id));
                            this.open_ctx_flyout(0, sub_id, anchor_y, false);
                            if !was_open {
                                changed = true;
                            }
                        } else if let Some(state) = this.ctx_menu.as_mut() {
                            if !state.flyouts.is_empty() {
                                state.flyouts.clear();
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
            },
        );
        let activate_view = view.clone();
        let activate_tops = root_row_tops.clone();
        let edit_rows = snapshot.clone();
        let edit_view = view.clone();
        let on_edit_shortcut = Rc::new(
            move |index: usize, _window: &mut Window, cx: &mut gpui::App| {
                edit_view.update(cx, |this, cx| {
                    if this
                        .ctx_menu
                        .as_ref()
                        .is_some_and(|state| state.menu_id == menu_id)
                    {
                        if let Some(CtxRow::Atlas { cmd }) = edit_rows.get(index) {
                            this.process_actions(vec![Action::StartCommandShortcutCapture(
                                cmd.command_id().to_string(),
                            )]);
                            cx.notify();
                        }
                    }
                });
            },
        );
        let on_activate = Rc::new(
            move |index: usize, window: &mut Window, cx: &mut gpui::App| {
                let row_top_rel = activate_tops.get(index).copied().unwrap_or(0.0);
                activate_view.update(cx, |this, cx| {
                    if this
                        .ctx_menu
                        .as_ref()
                        .is_some_and(|state| state.menu_id == menu_id)
                    {
                        if let Some(row) = snapshot.get(index) {
                            let scroll_top = this.ctx_menu.as_ref().map_or(0.0, |m| m.scroll_top);
                            let anchor_y = top + input_h + row_top_rel - scroll_top;
                            this.activate_ctx_row_at(row, 0, anchor_y, window, cx);
                        }
                    }
                });
            },
        );
        let menu_colors = crate::ui::dg::menu::MenuColors {
            foreground: fg,
            muted,
            border,
            accent,
            accent_foreground: accent_fg,
        };
        let canvas = crate::ui::dg::menu::MenuCanvas::new(
            ink,
            selected_child_idx,
            menu_colors,
            reveal_ms,
            on_hover,
            on_activate,
            on_edit_shortcut,
        );

        let Some(menu) = self.ctx_menu.as_mut() else {
            return div().into_any_element();
        };
        let viewport_h = (list_h - zoom).max(0.0);
        menu.scroll_top = menu
            .scroll_top
            .clamp_lenient(0.0, (content_h - viewport_h).max(0.0));
        let instant = self.state.settings.disable_animations
            || self.state.settings.scroll_smoothness <= 0.0
            || menu.scroll_drag.is_some();
        let scroll_config = crate::ui::motion::Spring {
            omega: 54.0 - 24.0 * self.state.settings.scroll_smoothness.clamp(0.0, 1.0),
            zeta: 1.0,
        }
        .config();
        let (scroll, scrolling) = menu.scroll_motion.sample_with_config(
            menu.scroll_top,
            instant,
            Instant::now(),
            scroll_config,
        );
        let scroll = scroll.clamp_lenient(0.0, (content_h - viewport_h).max(0.0));
        if scrolling {
            window.request_animation_frame();
        }
        let focus = menu.focus.clone();
        let flyouts_snapshot = menu.flyouts.clone();
        let panel_radius = if bg.alpha < 1.0 { 10.0 * zoom } else { radius };
        let panel = crate::ui::dg::menu_panel::MenuPanel {
            app: view.downgrade(),
            menu_id,
            focus: focus.clone(),
            input: menu.input.paint_snapshot(),
            recording: self.command_shortcut_capture.is_some(),
            scroll,
            content_h,
            height: est_h,
            colors: crate::ui::dg::menu_panel::PanelColors {
                background: bg,
                foreground: fg,
                muted,
                border,
                accent,
                radius: panel_radius,
            },
            rows: crate::ui::dg::menu_panel::MenuPanel::rows(canvas),
        };

        // Build cascading side flyout panels (level 0 = child of root, level 1 = nested, ...).
        let mut flyout_elements: Vec<AnyElement> = Vec::new();
        if !is_search_mode {
            let mut parent_left = left;
            let mut parent_right = left + width;
            let gap = 4.0 * zoom;
            for (level_idx, flyout) in flyouts_snapshot.iter().enumerate() {
                let next_child_id = flyouts_snapshot.get(level_idx + 1).map(|f| f.id);
                let sub_rows = self.ctx_submenu_rows(flyout.id, next_child_id);
                if sub_rows.is_empty() {
                    continue;
                }
                let sub_ink = self.build_menu_ink(&sub_rows, &menu_paths, true);
                let sub_content_h = (sub_rows.iter().map(ctx_row_height).sum::<f32>() + 8.0) * zoom;
                let sub_w = (264.0 * zoom).min((ww - 16.0).max(120.0));
                let sub_max_h = MAX_H.min((wh - 24.0).max(160.0));
                let sub_h = (sub_content_h + 2.0 * zoom).min(sub_max_h);
                let sub_left = if parent_right + gap + sub_w <= ww - 6.0 {
                    parent_right + gap
                } else {
                    (parent_left - sub_w - gap).max(6.0)
                };
                let sub_top = (flyout.anchor_y - 4.0 * zoom)
                    .min((wh - sub_h - 6.0).max(6.0))
                    .max(6.0);
                let sub_max_scroll = (sub_content_h - (sub_h - 2.0 * zoom)).max(0.0);
                let sub_scroll = flyout.scroll_top.clamp_lenient(0.0, sub_max_scroll);

                let sub_row_tops: Arc<Vec<f32>> = Arc::new({
                    let mut acc = 4.0 * zoom;
                    let mut tops = Vec::with_capacity(sub_ink.len());
                    for row in &sub_ink {
                        tops.push(acc);
                        acc += row.height(zoom);
                    }
                    tops
                });
                let sub_selected_idx = flyout.selected.and_then(|ord| {
                    sub_rows
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.selectable())
                        .nth(ord)
                        .map(|(i, _)| i)
                });
                if flyout.scroll_to_selected {
                    let next_scroll = sub_selected_idx.map(|index| {
                        let row_top = sub_row_tops.get(index).copied().unwrap_or(0.0);
                        let row_bottom = row_top + sub_ink[index].height(zoom);
                        let viewport = (sub_h - 2.0 * zoom).max(1.0);
                        crate::ui::dg::menu::visible_scroll_top(
                            flyout.scroll_top,
                            viewport,
                            row_top,
                            row_bottom,
                        )
                    });
                    if let Some(m) = self.ctx_menu.as_mut().filter(|m| m.menu_id == menu_id) {
                        if let Some(f) = m.flyouts.get_mut(level_idx) {
                            f.scroll_top = next_scroll.unwrap_or(f.scroll_top);
                            f.scroll_to_selected = false;
                        }
                    }
                }
                let sub_snapshot = Rc::new(sub_rows);
                let sub_hover_rows = sub_snapshot.clone();
                let sub_hover_tops = sub_row_tops.clone();
                let sub_hover_view = view.clone();
                let sub_on_hover = Rc::new(
                    move |index: usize, _window: &mut Window, cx: &mut gpui::App| {
                        let ordinal = sub_hover_rows
                            .iter()
                            .take(index)
                            .filter(|r| r.selectable())
                            .count();
                        let nested_sub = sub_hover_rows.get(index).and_then(|r| match r {
                            CtxRow::Native {
                                id, submenu: true, ..
                            } => Some(*id),
                            _ => None,
                        });
                        let row_top_rel = sub_hover_tops.get(index).copied().unwrap_or(0.0);
                        sub_hover_view.update(cx, |this, cx| {
                            let mut changed = false;
                            let cur_scroll = this
                                .ctx_menu
                                .as_ref()
                                .and_then(|m| m.flyouts.get(level_idx))
                                .map_or(0.0, |f| f.scroll_top);
                            if let Some(m) = this.ctx_menu.as_mut().filter(|m| m.menu_id == menu_id)
                            {
                                if let Some(f) = m.flyouts.get_mut(level_idx) {
                                    if f.selected != Some(ordinal) {
                                        f.selected = Some(ordinal);
                                        changed = true;
                                    }
                                } else {
                                    return;
                                }
                                if m.active_level != level_idx + 1 {
                                    m.active_level = level_idx + 1;
                                    changed = true;
                                }
                            } else {
                                return;
                            }
                            if let Some(nested_id) = nested_sub {
                                let child_anchor_y = sub_top + row_top_rel - cur_scroll;
                                let was_open = this.ctx_menu.as_ref().is_some_and(|m| {
                                    m.flyouts
                                        .get(level_idx + 1)
                                        .is_some_and(|f| f.id == nested_id)
                                });
                                this.open_ctx_flyout(
                                    level_idx + 1,
                                    nested_id,
                                    child_anchor_y,
                                    false,
                                );
                                if !was_open {
                                    changed = true;
                                }
                            } else if let Some(m) = this.ctx_menu.as_mut() {
                                if m.flyouts.len() > level_idx + 1 {
                                    m.flyouts.truncate(level_idx + 1);
                                    changed = true;
                                }
                            }
                            if changed {
                                cx.notify();
                            }
                        });
                    },
                );
                let sub_act_view = view.clone();
                let sub_act_tops = sub_row_tops.clone();
                let sub_on_activate = Rc::new(
                    move |index: usize, window: &mut Window, cx: &mut gpui::App| {
                        let row_top_rel = sub_act_tops.get(index).copied().unwrap_or(0.0);
                        sub_act_view.update(cx, |this, cx| {
                            if this.ctx_menu.as_ref().is_some_and(|m| m.menu_id == menu_id) {
                                if let Some(row) = sub_snapshot.get(index) {
                                    let cur_scroll = this
                                        .ctx_menu
                                        .as_ref()
                                        .and_then(|m| m.flyouts.get(level_idx))
                                        .map_or(0.0, |f| f.scroll_top);
                                    let child_anchor_y = sub_top + row_top_rel - cur_scroll;
                                    this.activate_ctx_row_at(
                                        row,
                                        level_idx + 1,
                                        child_anchor_y,
                                        window,
                                        cx,
                                    );
                                }
                            }
                        });
                    },
                );
                let sub_noop_edit =
                    Rc::new(|_index: usize, _window: &mut Window, _cx: &mut gpui::App| {});
                let sub_canvas = crate::ui::dg::menu::MenuCanvas::new(
                    sub_ink,
                    sub_selected_idx,
                    menu_colors,
                    f32::MAX,
                    sub_on_hover,
                    sub_on_activate,
                    sub_noop_edit,
                )
                .with_id(format!("ctx-menu-flyout-canvas-{level_idx}"));

                let wheel_view = view.clone();
                let flyout_el = div()
                    .id(gpui::SharedString::from(format!(
                        "ctx-menu-flyout-{level_idx}"
                    )))
                    .absolute()
                    .left(px(sub_left))
                    .top(px(sub_top))
                    .w(px(sub_w))
                    .h(px(sub_h))
                    .rounded(px(panel_radius))
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .on_scroll_wheel(move |ev: &ScrollWheelEvent, _w, cx| {
                        cx.stop_propagation();
                        let dy = f32::from(ev.delta.pixel_delta(px(28.0)).y);
                        wheel_view.update(cx, |this, cx| {
                            if let Some(f) = this
                                .ctx_menu
                                .as_mut()
                                .filter(|m| m.menu_id == menu_id)
                                .and_then(|m| m.flyouts.get_mut(level_idx))
                            {
                                f.scroll_top =
                                    (f.scroll_top - dy).clamp_lenient(0.0, sub_max_scroll);
                                cx.notify();
                            }
                        });
                    })
                    .child(
                        div()
                            .w_full()
                            .h(px(sub_content_h))
                            .mt(px(-sub_scroll))
                            .child(sub_canvas),
                    )
                    .into_any_element();
                flyout_elements.push(flyout_el);
                parent_left = sub_left;
                parent_right = sub_left + sub_w;
            }
        }

        // Only generic GPUI boxes remain: anchoring/focus, cascading flyouts, and the scrim.
        // All visible components, search editing and scrolling belong to DG.
        let v = view.clone();
        gpui::deferred(
            div()
                .id("ctx-menu-scrim")
                .absolute()
                .inset_0()
                .size_full()
                .on_mouse_down(MouseButton::Left, move |_e, _w, cx| {
                    v.update(cx, |this, cx| this.close_ctx_menu(cx));
                })
                .on_mouse_down(MouseButton::Right, {
                    let v = view.clone();
                    move |_e, _w, cx| {
                        v.update(cx, |this, cx| this.close_ctx_menu(cx));
                    }
                })
                .child(
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(width))
                        .h(px(est_h))
                        .track_focus(&focus)
                        .opacity(0.92 + 0.08 * crate::ui::motion::menu_row_progress(reveal_ms, 0))
                        .paint_offset(gpui::point(
                            px(0.0),
                            px(4.0
                                * zoom
                                * (1.0 - crate::ui::motion::menu_row_progress(reveal_ms, 0))),
                        ))
                        .child(panel),
                )
                .children(flyout_elements),
        )
        .priority(2)
        .into_any_element()
    }

    /// Keyboard model for the open menu. Returns `true` when the key was consumed
    /// (so the search input doesn't also see it).
    pub(crate) fn handle_ctx_menu_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.command_shortcut_capture.is_some() {
            return self.handle_command_shortcut_key(ev);
        }
        let ctrl = ev.keystroke.modifiers.control || ev.keystroke.modifiers.platform;
        let shift = ev.keystroke.modifiers.shift;
        let key = ev.keystroke.key.as_str();
        if !ctrl
            && self
                .ctx_menu
                .as_ref()
                .is_some_and(|menu| menu.input.marked.is_some())
        {
            // Candidate navigation/confirmation belongs to the platform IME.
            return false;
        }
        let editing_arrow = matches!(key, "left" | "right")
            && (ctrl
                || shift
                || self
                    .ctx_menu
                    .as_ref()
                    .is_some_and(|menu| !menu.input.text.is_empty()));
        if editing_arrow
            || matches!(key, "home" | "end" | "backspace" | "delete")
            || (ctrl && matches!(key, "a" | "c" | "v" | "x" | "z" | "y"))
        {
            let Some(menu) = self.ctx_menu.as_mut() else {
                return false;
            };
            let before = menu.input.text.clone();
            match key {
                "c" | "x" if ctrl => {
                    if menu.input.has_selection() {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                            menu.input.selected_text().to_string(),
                        ));
                        if key == "x" {
                            menu.input.delete_selection();
                        }
                    }
                }
                "v" if ctrl => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        menu.input.replace_native(None, &text, None, false);
                    }
                }
                _ => {
                    menu.input.handle_key(key, None, ctrl, shift);
                }
            }
            if before != menu.input.text {
                menu.selected = 0;
                menu.scroll_to_selected = true;
                menu.scroll_top = 0.0;
                menu.scroll_motion = RetainedSpring::new(0.0, Instant::now());
                menu.flyouts.clear();
                menu.active_level = 0;
            }
            return true;
        }
        let query = self
            .ctx_menu
            .as_ref()
            .map(|menu| menu.input.text.clone())
            .unwrap_or_default();
        let active_level = self
            .ctx_menu
            .as_ref()
            .map_or(0, |m| m.active_level.min(m.flyouts.len()));
        let rows = if active_level == 0 {
            self.ctx_menu_rows(&query, &query)
        } else {
            let group_id = self.ctx_menu.as_ref().unwrap().flyouts[active_level - 1].id;
            let next_child = self
                .ctx_menu
                .as_ref()
                .and_then(|m| m.flyouts.get(active_level))
                .map(|f| f.id);
            self.ctx_submenu_rows(group_id, next_child)
        };
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.selectable())
            .map(|(i, _)| i)
            .collect();
        let count = selectable.len();

        match ev.keystroke.key.as_str() {
            "escape" => {
                if active_level > 0 {
                    if let Some(m) = self.ctx_menu.as_mut() {
                        m.flyouts.truncate(active_level - 1);
                        m.active_level = active_level - 1;
                    }
                } else {
                    self.close_ctx_menu(cx);
                }
                true
            }
            "down" => {
                if let Some(m) = self.ctx_menu.as_mut() {
                    if count > 0 {
                        if active_level == 0 {
                            m.selected = (m.selected + 1) % count;
                            m.scroll_to_selected = true;
                            m.flyouts.clear();
                        } else if let Some(f) = m.flyouts.get_mut(active_level - 1) {
                            let next = f.selected.map_or(0, |cur| (cur + 1) % count);
                            f.selected = Some(next);
                            // Keep the (possibly wrapped) selection visible, mirroring
                            // the scroll-to-selection behavior of the root list.
                            f.scroll_to_selected = true;
                            m.flyouts.truncate(active_level);
                        }
                    }
                }
                true
            }
            "up" => {
                if let Some(m) = self.ctx_menu.as_mut() {
                    if count > 0 {
                        if active_level == 0 {
                            m.selected = (m.selected + count - 1) % count;
                            m.scroll_to_selected = true;
                            m.flyouts.clear();
                        } else if let Some(f) = m.flyouts.get_mut(active_level - 1) {
                            let next = f
                                .selected
                                .map_or(count - 1, |cur| (cur + count - 1) % count);
                            f.selected = Some(next);
                            // Keep the (possibly wrapped) selection visible, mirroring
                            // the scroll-to-selection behavior of the root list.
                            f.scroll_to_selected = true;
                            m.flyouts.truncate(active_level);
                        }
                    }
                }
                true
            }
            "right" => {
                let selected_ord = self.ctx_menu.as_ref().map_or(0, |m| {
                    if active_level == 0 {
                        m.selected
                    } else {
                        m.flyouts
                            .get(active_level - 1)
                            .and_then(|f| f.selected)
                            .unwrap_or(0)
                    }
                });
                if let Some(&row_i) = selectable.get(selected_ord) {
                    if let Some(CtxRow::Native {
                        id, submenu: true, ..
                    }) = rows.get(row_i)
                    {
                        let anchor_y = self.ctx_menu.as_ref().map_or(80.0, |m| {
                            if active_level == 0 {
                                f32::from(m.anchor.y) + 44.0
                            } else {
                                m.flyouts.get(active_level - 1).map_or(80.0, |f| f.anchor_y)
                            }
                        });
                        self.open_ctx_flyout(active_level, *id, anchor_y, true);
                        if let Some(m) = self.ctx_menu.as_mut() {
                            m.active_level = active_level + 1;
                        }
                    }
                }
                true
            }
            "left" => {
                if active_level > 0 {
                    if let Some(m) = self.ctx_menu.as_mut() {
                        m.flyouts.truncate(active_level - 1);
                        m.active_level = active_level - 1;
                    }
                }
                true
            }
            "enter" => {
                let selected_ord = self.ctx_menu.as_ref().map_or(0, |m| {
                    if active_level == 0 {
                        m.selected
                    } else {
                        m.flyouts
                            .get(active_level - 1)
                            .and_then(|f| f.selected)
                            .unwrap_or(0)
                    }
                });
                if let Some(&row_i) = selectable.get(selected_ord) {
                    let row = rows[row_i].clone();
                    let anchor_y = self.ctx_menu.as_ref().map_or(80.0, |m| {
                        if active_level == 0 {
                            f32::from(m.anchor.y) + 44.0
                        } else {
                            m.flyouts.get(active_level - 1).map_or(80.0, |f| f.anchor_y)
                        }
                    });
                    self.activate_ctx_row_at(&row, active_level, anchor_y, window, cx);
                }
                true
            }
            _ => false,
        }
    }

    fn activate_ctx_row_at(
        &mut self,
        row: &CtxRow,
        level: usize,
        anchor_y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_command_shortcut_capture();
        match row {
            CtxRow::Atlas { cmd } => self.run_ctx_atlas(*cmd, window, cx),
            CtxRow::Ext { ext_id, cmd_id, .. } => {
                let ext_id = ext_id.clone();
                let cmd_id = cmd_id.clone();
                self.run_ctx_ext(&ext_id, &cmd_id, cx);
            }
            CtxRow::Native {
                id, submenu: true, ..
            } => {
                self.open_ctx_flyout(level, *id, anchor_y, true);
                if let Some(m) = self.ctx_menu.as_mut() {
                    m.active_level = level + 1;
                }
                cx.notify();
            }
            CtxRow::Native {
                id, submenu: false, ..
            } => self.activate_ctx_native(*id, false, window, cx),
            CtxRow::DesktopApp {
                app, set_default, ..
            } => {
                let app = app.clone();
                let set_default = *set_default;
                self.run_ctx_desktop_app(&app, set_default, cx);
            }
            CtxRow::View { preset, .. } => self.run_ctx_view(*preset, cx),
            CtxRow::Sort { choice, .. } => self.run_ctx_sort(*choice, cx),
            CtxRow::Tag { id, assigned, .. } => self.toggle_ctx_tag(*id, *assigned, cx),
            CtxRow::TagCreate { .. } => self.open_ctx_create_tag(cx),
            #[cfg(windows)]
            CtxRow::ShellNewTemplate { index, .. } => self.run_ctx_shell_new(*index, cx),
            _ => {}
        }
    }

    #[cfg(windows)]
    fn run_ctx_shell_new(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(template) = self
            .ctx_menu
            .as_ref()
            .and_then(|m| m.shell_new_templates.get(index))
            .cloned()
        else {
            return;
        };
        let target_dir = self
            .ctx_menu
            .as_ref()
            .and_then(|m| m.paths.first().cloned())
            .or_else(|| {
                self.state
                    .active_tab_data()
                    .and_then(|t| t.location.fs_dir().map(PathBuf::from))
            });
        self.close_ctx_menu(cx);
        let Some(dir) = target_dir else {
            return;
        };
        let tile = self.state.focused_tile;
        // Creating a template can block on slow (e.g. SMB) destinations, so it
        // runs on a worker thread; selection/rename are applied on the UI
        // thread when the completion event drains, and only if the captured
        // pane still shows the destination directory.
        let Some(queue) = self.dnd.as_ref().map(|dnd| dnd.action_queue.clone()) else {
            match atlas_win_space::shell_new::create_from_template(&dir, &template) {
                Ok(created) => {
                    self.pending_select = Some((tile, created.clone()));
                    self.pending_rename = Some((tile, created.clone(), true));
                    let affected = self.affected_tabs_for_path(&created);
                    self.refresh_tabs(affected);
                    cx.notify();
                }
                Err(err) => {
                    self.toast_error(format!("Failed to create {}: {err}", template.label));
                    cx.notify();
                }
            }
            return;
        };
        let label = template.label.clone();
        std::thread::spawn(move || {
            let event = match atlas_win_space::shell_new::create_from_template(&dir, &template) {
                Ok(path) => crate::dnd::windows::DndEvent::ShellNewCreated { tile, dir, path },
                Err(err) => {
                    crate::dnd::windows::DndEvent::Error(format!("Failed to create {label}: {err}"))
                }
            };
            if let Some(mut events) = queue.lock().or_else(atlas_model::sync::recover).ok() {
                events.push(event);
            }
            crate::ui_wake::wake();
        });
    }

    fn run_ctx_view(&mut self, preset: ViewPreset, cx: &mut Context<Self>) {
        self.close_ctx_menu(cx);
        let pane = self.state.focused_tile;
        match preset.thumbnail_size() {
            Some(size) => self.set_pane_grid_thumbnail_size(pane, size),
            None => self.set_pane_view_mode(pane, preset.view_mode()),
        };
        cx.notify();
    }

    fn run_ctx_sort(&mut self, choice: SortChoice, cx: &mut Context<Self>) {
        self.close_ctx_menu(cx);
        let (col, dir) = self.focused_sort();
        let (col, dir) = match choice {
            SortChoice::Column(col) => (col, dir),
            SortChoice::Dir(dir) => (col, dir),
        };
        self.process_actions([Action::SetSort { col, dir }]);
        cx.notify();
    }

    /// Sort column and direction of the focused pane.
    fn focused_sort(&self) -> (SortColumn, SortDir) {
        self.tab_data_for(self.state.focused_tile)
            .map(|tab| (tab.sort_col.clone(), tab.sort_dir.clone()))
            .unwrap_or_default()
    }

    fn toggle_ctx_tag(
        &mut self,
        id: atlas_model::tag_cache::TagId,
        assigned: bool,
        cx: &mut Context<Self>,
    ) {
        let paths = self
            .ctx_menu
            .as_ref()
            .map(|state| state.paths.clone())
            .unwrap_or_default();
        if paths.is_empty() {
            return;
        }
        if assigned {
            self.state.tag_cache.unassign_local(id, &paths);
            let _ = self
                .tag_db_tx
                .send(atlas_core::fs::tag_db::TagDbCmd::UnassignTag { tag: id, paths });
        } else {
            self.state.tag_cache.assign_local(id, &paths);
            let _ = self
                .tag_db_tx
                .send(atlas_core::fs::tag_db::TagDbCmd::AssignTag { tag: id, paths });
        }
        // Keep the context menu and Tags flyout open so multiple tags can be toggled
        // in one visit without reopening the menu.
        self.notify_all_panes(cx);
        cx.notify();
    }

    fn open_ctx_create_tag(&mut self, cx: &mut Context<Self>) {
        let paths = self
            .ctx_menu
            .as_ref()
            .map(|state| state.paths.clone())
            .unwrap_or_default();
        self.close_ctx_menu(cx);
        self.process_actions(vec![Action::OpenCreateTagOverlay { global: false }]);
        self.state.profile_ui.new_tag_paths = paths;
        cx.notify();
    }

    pub(crate) fn run_ctx_desktop_app(
        &mut self,
        app: &atlas_core::fs::desktop_apps::DesktopApp,
        set_default: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.ctx_menu.take() {
            if set_default {
                if let Some(first) = state.paths.first() {
                    match atlas_core::fs::desktop_apps::set_default_app_for_file(app, first) {
                        Ok(()) => {
                            self.toast_info(format!("Set {} as default", app.name));
                        }
                        Err(err) => {
                            self.toast_error(format!("Could not set default app: {err}"));
                        }
                    }
                }
            }
            let _ = atlas_core::fs::desktop_apps::launch_desktop_app(app, &state.paths);
        }

        cx.notify();
    }

    fn run_ctx_ext(&mut self, ext_id: &str, cmd_id: &str, cx: &mut Context<Self>) {
        self.close_ctx_menu(cx);
        self.handle_ext_action(crate::app::ext::ExtAction::Run {
            ext_id: ext_id.to_string(),
            cmd_id: cmd_id.to_string(),
        });
        cx.notify();
    }

    #[cfg(feature = "ui-lab")]
    pub(crate) fn diagnostic_cleanup_menu(
        &mut self,
        path: PathBuf,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.open_ctx_menu(
            vec![path],
            gpui::point(gpui::px(400.), gpui::px(180.)),
            window,
            cx,
        );
        let available = self.ctx_menu_rows("", "").iter().any(|row| {
            matches!(
                row,
                CtxRow::Atlas {
                    cmd: AtlasCmd::DiskCleanup
                }
            )
        });
        if available && activate {
            let paths = self.ctx_menu.as_ref().map(|m| m.paths.clone());
            self.run_ctx_atlas(AtlasCmd::DiskCleanup, window, cx);
            assert!(
                self.cleanup_panel.is_some(),
                "Cleanup menu command did not open the panel: {paths:?}"
            );
        } else {
            self.close_ctx_menu(cx);
        }
        available
    }

    /// Run an Atlas command against the current selection, then close. We call the
    /// App methods directly (rather than dispatching the gpui action) so the menu's
    /// focused search input can't intercept `Copy`/`Cut`/`Paste` as text edits.
    fn run_ctx_atlas(&mut self, cmd: AtlasCmd, _window: &mut Window, cx: &mut Context<Self>) {
        let is_archive = self
            .state
            .active_tab_data()
            .is_some_and(|t| t.location.is_archive());
        let menu_paths = self
            .ctx_menu
            .as_ref()
            .filter(|m| !m.background)
            .map(|m| m.paths.clone())
            .unwrap_or_default();
        // Folder whose empty space was right-clicked (e.g. one Columns view column).
        let background_dir = self
            .ctx_menu
            .as_ref()
            .filter(|m| m.background)
            .and_then(|m| m.paths.first().cloned());
        let menu_anchor = self.ctx_menu.as_ref().map(|m| m.anchor);
        self.close_ctx_menu(cx);
        match cmd {
            AtlasCmd::DiskCleanup => {
                if let [path] = menu_paths.as_slice() {
                    self.open_disk_cleanup(path.clone(), cx);
                }
            }
            #[cfg(windows)]
            AtlasCmd::EjectDrive => {
                if let [path] = menu_paths.as_slice() {
                    let drive_path = path.clone();
                    let drive_label = drive_path.display().to_string();
                    // Navigate any tabs currently inside this drive away so Atlas
                    // closes its ReadDirectoryChangesW handles before locking/dismounting.
                    let fallback_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from(r"C:\"));
                    let tabs_on_drive: Vec<_> = self
                        .state
                        .all_pane_tile_ids()
                        .into_iter()
                        .filter(|&tile| {
                            self.tab_data_for(tile)
                                .and_then(|t| t.location.fs_dir())
                                .is_some_and(|p| p.starts_with(&drive_path))
                        })
                        .collect();
                    for tile in tabs_on_drive {
                        self.navigate(tile, fallback_dir.clone());
                    }
                    cx.spawn(async move |this, cx| {
                        let res = cx
                            .background_executor()
                            .spawn(
                                async move { atlas_win_space::drive_ops::eject_drive(&drive_path) },
                            )
                            .await;
                        let _ = this.update(cx, |app, cx| {
                            match res {
                                Ok(()) => {
                                    atlas_core::fs::mounts::warm_drives(crate::ui_wake::wake);
                                    app.toast_info(
                                        rust_i18n::t!("toast_drive_ejected", drive = drive_label)
                                            .into_owned(),
                                    );
                                }
                                Err(err) => app.toast_error(err),
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                }
            }
            #[cfg(windows)]
            AtlasCmd::FormatDrive => {
                if let [path] = menu_paths.as_slice() {
                    let owner = self.hwnd.unwrap_or(0);
                    if let Err(err) = atlas_win_space::drive_ops::format_drive(owner, path) {
                        self.toast_error(err);
                    }
                }
            }
            AtlasCmd::ProtectFolder => {
                if let [path] = menu_paths.as_slice() {
                    self.request_vault(path.clone(), crate::app::vault::Phase::Create);
                }
            }
            AtlasCmd::UnlockFolder => {
                if let Some(path) = menu_paths.first() {
                    self.try_open_vault(path);
                }
            }
            AtlasCmd::SetFolderIcon => {
                if let [folder] = menu_paths.as_slice() {
                    let folder = folder.clone();
                    cx.spawn(async move |this, cx| {
                        let picked = rfd::AsyncFileDialog::new()
                            .add_filter(
                                "Icons & Images",
                                &["png", "ico", "svg", "webp", "jpg", "jpeg"],
                            )
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf());
                        let Some(icon_path) = picked else {
                            return;
                        };
                        let _ = this.update(cx, |this, cx| {
                            this.state
                                .settings
                                .set_custom_folder_icon(&folder, Some(icon_path.clone()));
                            atlas_core::util::config::save_settings(&this.state.settings);
                            this.thumb_textures.remove(&icon_path);
                            this.request_thumbnail(&icon_path);
                            this.notify_all_panes(cx);
                        });
                    })
                    .detach();
                }
            }
            AtlasCmd::ResetFolderIcon => {
                if let [folder] = menu_paths.as_slice() {
                    self.state.settings.set_custom_folder_icon(folder, None);
                    atlas_core::util::config::save_settings(&self.state.settings);
                    self.notify_all_panes(cx);
                }
            }
            AtlasCmd::ExtractHere => {
                if !menu_paths.is_empty() {
                    self.process_actions(vec![Action::ExtractArchiveHere(menu_paths)]);
                }
            }
            AtlasCmd::ExtractToFolder => {
                if !menu_paths.is_empty() {
                    self.process_actions(vec![Action::ExtractArchiveToSubfolder(menu_paths)]);
                }
            }
            AtlasCmd::ExtractTo => {
                if !menu_paths.is_empty() {
                    self.process_actions(vec![Action::ExtractArchiveToDialog(menu_paths)]);
                }
            }
            AtlasCmd::Convert => {
                if !is_archive {
                    self.open_converter_for(menu_paths);
                    // Open at the right-click point, beside the files, not where the menu item was.
                    if let Some(anchor) = menu_anchor {
                        self.anchor_converter(anchor);
                    }
                } else {
                    self.toast_error(rust_i18n::t!("convert_local_only").into_owned());
                }
            }
            AtlasCmd::Compress => {
                if !menu_paths.is_empty() {
                    self.process_actions(vec![Action::CompressToZip(menu_paths)]);
                }
            }
            AtlasCmd::Open => match menu_paths.as_slice() {
                [path] if atlas_core::cleanup::is_drive_root(path) => {
                    self.navigate(self.state.focused_tile, path.clone());
                }
                _ => self.open_cursor(),
            },
            AtlasCmd::Rename => self.process_actions(vec![Action::RenameFocused]),
            AtlasCmd::Copy => {
                if is_archive {
                    self.toast_error(rust_i18n::t!("root_copy_archive_error").into());
                } else {
                    let paths = if menu_paths.is_empty() {
                        self.selected_paths()
                    } else {
                        menu_paths.clone()
                    };
                    if !paths.is_empty() {
                        self.process_actions(vec![Action::Copy(paths)]);
                    }
                }
            }
            AtlasCmd::Cut => {
                if is_archive {
                    self.toast_error(rust_i18n::t!("root_cut_archive_error").into());
                } else {
                    let paths = if menu_paths.is_empty() {
                        self.selected_paths()
                    } else {
                        menu_paths.clone()
                    };
                    if !paths.is_empty() {
                        self.process_actions(vec![Action::Cut(paths)]);
                    }
                }
            }
            AtlasCmd::Paste => {
                let dest = match menu_paths.as_slice() {
                    [single] if self.ctx_path_is_dir(single) => Some(single.clone()),
                    _ => background_dir.or_else(|| {
                        self.effective_pane_location(self.state.focused_tile)
                            .and_then(|loc| loc.fs_dir().map(std::path::Path::to_path_buf))
                    }),
                };
                if let Some(dest) = dest {
                    self.process_actions(vec![Action::Paste { dest }]);
                }
            }
            #[cfg(any(windows, target_os = "linux"))]
            AtlasCmd::PasteShortcut => {
                let dest = match menu_paths.as_slice() {
                    [single] if self.ctx_path_is_dir(single) => Some(single.clone()),
                    _ => self
                        .effective_pane_location(self.state.focused_tile)
                        .and_then(|loc| loc.fs_dir().map(|p| p.to_path_buf())),
                };
                if let Some(dest) = dest {
                    self.paste_shortcuts_to(dest);
                }
            }
            AtlasCmd::PasteSymlink => {
                let dest = match menu_paths.as_slice() {
                    [single] if self.ctx_path_is_dir(single) => Some(single.clone()),
                    _ => self
                        .effective_pane_location(self.state.focused_tile)
                        .and_then(|loc| loc.fs_dir().map(|p| p.to_path_buf())),
                };
                if let Some(dest) = dest {
                    self.paste_symlinks_to(dest);
                }
            }
            AtlasCmd::Trash | AtlasCmd::DeletePerm => {
                if is_archive {
                    self.toast_error(rust_i18n::t!("root_delete_archive_error").into());
                } else {
                    let paths = if menu_paths.is_empty() {
                        self.selected_paths()
                    } else {
                        menu_paths.clone()
                    };
                    if !paths.is_empty() {
                        self.process_actions(vec![Action::Delete {
                            paths,
                            to_trash: cmd == AtlasCmd::Trash,
                        }]);
                    }
                }
            }
            AtlasCmd::Restore => {
                self.restore_selected_from_recycle_bin();
            }
            AtlasCmd::Properties => {
                let paths = if menu_paths.is_empty() {
                    self.selected_paths()
                } else {
                    menu_paths.clone()
                };
                #[cfg(windows)]
                match paths.as_slice() {
                    [] => {}
                    [single] => show_properties(single),
                    many => show_properties_multi(many),
                }
                // No native "properties" verb outside Windows — use our own
                // themed overlay instead (F3 #15).
                #[cfg(not(windows))]
                self.open_properties(paths);
            }
            AtlasCmd::SelectAll => {
                self.process_actions(vec![Action::SelectAll]);
            }
            AtlasCmd::NewFolder => {
                self.process_actions(vec![Action::CreateFolderFocused]);
            }
            AtlasCmd::NewFile => {
                self.process_actions(vec![Action::CreateFileFocused]);
            }
            AtlasCmd::OpenTerminal => {
                if let Some(dir) = self
                    .state
                    .active_tab_data()
                    .and_then(|t| t.location.fs_dir().map(|p| p.to_path_buf()))
                {
                    self.process_actions(vec![Action::OpenTerminal { dir }]);
                }
            }
            AtlasCmd::Refresh => {
                self.process_actions(vec![Action::Refresh(self.state.focused_tile)]);
            }
        }
        cx.notify();
    }

    /// Open the background right-click menu anchored at `anchor` (no file selection).
    #[allow(dead_code)]
    pub(crate) fn open_background_ctx_menu(
        &mut self,
        current_dir: Option<PathBuf>,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.suppress_next_shell_ctx_menu {
            self.suppress_next_shell_ctx_menu = false;
            self.close_ctx_menu(cx);
            return;
        }
        self.close_type_filter_menu(cx);
        self.close_breadcrumb_menu(cx);
        self.ctx_menu_seq += 1;
        let menu_id = self.ctx_menu_seq;
        let screen_pt = cursor_screen_pos();

        // Request native shell items for the current directory (background menu).

        #[cfg(windows)]
        let loading = {
            if let Some(ref dir) = current_dir {
                if let Some(handle) = &self.shell_menu {
                    handle.send(crate::shell_menu::ShellMenuRequest::BuildBackground {
                        id: menu_id,
                        dir: dir.clone(),
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        #[cfg(not(windows))]
        let loading = {
            let _ = &current_dir;
            false
        };

        #[cfg(windows)]
        let cache_key = if loading {
            native_cache_key(&[], true, |_| false)
        } else {
            None
        };
        #[cfg(not(windows))]
        let cache_key: Option<String> = None;
        #[cfg(windows)]
        let (native, loading, stale) = match cache_key
            .as_ref()
            .and_then(|k| self.ctx_native.items.get(k))
        {
            Some(cached) if loading => (cached.clone(), false, true),
            _ => (Vec::new(), loading, false),
        };
        #[cfg(not(windows))]
        let (native, stale): (Vec<UiNativeItem>, bool) = (Vec::new(), false);

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.ctx_menu = Some(CtxMenuState {
            menu_id,
            focus,
            input: DgTextInputState::new(""),
            scroll_top: 0.0,
            scroll_motion: RetainedSpring::new(0.0, Instant::now()),
            input_bounds: None,
            input_line: None,
            input_scroll_x: 0.0,
            input_drag: false,
            scroll_drag: None,
            blink_visible: true,
            opened_at: Instant::now(),
            anchor,
            screen_pt,
            paths: current_dir.into_iter().collect(),
            native,
            loading,
            stale,
            cache_key,
            selected: 0,
            scroll_to_selected: true,
            expanded: HashSet::new(),
            flyouts: Vec::new(),
            active_level: 0,
            background: true,
            ext_cmds: vec![],
            desktop_apps: Vec::new(),
            #[cfg(windows)]
            shell_new_templates: atlas_win_space::shell_new::cached_templates(),
        });
        self.notify_all_panes(cx);
        cx.notify();
    }

    /// Native row: a submenu toggles inline expansion; a leaf invokes the verb.
    fn activate_ctx_native(
        &mut self,
        id: u32,
        submenu: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if id == OPEN_WITH_GROUP {
            let expanded = self
                .ctx_menu
                .as_ref()
                .is_some_and(|menu| menu.expanded.contains(&OPEN_WITH_GROUP));
            self.set_open_with_expanded(!expanded);
            cx.notify();
            return;
        }
        if id == VIEW_GROUP || id == SORT_GROUP {
            if let Some(menu) = self.ctx_menu.as_mut() {
                if !menu.expanded.remove(&id) {
                    menu.expanded.insert(id);
                }
                menu.scroll_to_selected = true;
            }
            cx.notify();
            return;
        }
        if submenu {
            let expand = self
                .ctx_menu
                .as_ref()
                .map(|m| !m.expanded.contains(&id))
                .unwrap_or(false);
            if let Some(m) = self.ctx_menu.as_mut() {
                if expand {
                    m.expanded.insert(id);
                } else {
                    m.expanded.remove(&id);
                }
            }
            #[cfg(windows)]
            if expand {
                let (need, menu_id) = self
                    .ctx_menu
                    .as_ref()
                    .map(|m| {
                        (
                            !m.stale && submenu_children_missing(&m.native, id),
                            m.menu_id,
                        )
                    })
                    .unwrap_or((false, 0));
                if need {
                    if let Some(handle) = &self.shell_menu {
                        handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                            id: menu_id,
                            item_id: id,
                        });
                    }
                }
            }
            cx.notify();
            return;
        }
        // Leaf: invoke through the worker, close the overlay immediately.
        #[cfg(windows)]
        if let Some(m) = self.ctx_menu.as_ref() {
            if m.stale {
                // Cached guess: ids are not live yet; run by title on `Built`.
                let hit = m
                    .native
                    .iter()
                    .find(|i| i.id == id && matches!(i.kind, UiItemKind::Normal));
                match hit {
                    Some(item) => {
                        self.ctx_native.pending =
                            Some((m.menu_id, item.title.clone(), m.screen_pt));
                    }
                    None => return, // nested leaf: wait for the real menu
                }
            } else if let Some(handle) = &self.shell_menu {
                handle.send(crate::shell_menu::ShellMenuRequest::Invoke {
                    id: m.menu_id,
                    item_id: id,
                    screen_pt: m.screen_pt,
                });
            }
        }
        #[cfg(not(windows))]
        let _ = id;
        // Visually close now; the worker frees its COM objects on InvokeDone.
        self.ctx_menu = None;

        cx.notify();
    }

    fn set_open_with_expanded(&mut self, expanded: bool) {
        let Some(menu) = &mut self.ctx_menu else {
            return;
        };
        if expanded {
            menu.expanded.insert(OPEN_WITH_GROUP);
        } else {
            menu.expanded.remove(&OPEN_WITH_GROUP);
        }
        menu.scroll_to_selected = true;
        #[cfg(windows)]
        if expanded && !menu.stale {
            if let Some(handle) = &self.shell_menu {
                for item in menu.native.iter().filter(|item| {
                    native_open_with(item)
                        && submenu_children_missing(std::slice::from_ref(item), item.id)
                }) {
                    handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                        id: menu.menu_id,
                        item_id: item.id,
                    });
                }
            }
        }
    }
}

/// Remove leading, trailing, and consecutive `Separator` rows so no orphaned
/// dividers appear when a context-menu section is empty.
fn sanitize_separators(rows: Vec<CtxRow>) -> Vec<CtxRow> {
    let mut out: Vec<CtxRow> = Vec::with_capacity(rows.len());
    for row in rows {
        let is_sep = matches!(row, CtxRow::Separator);
        if is_sep && matches!(out.last(), None | Some(CtxRow::Separator)) {
            continue;
        }
        out.push(row);
    }
    // Strip trailing separator.
    if matches!(out.last(), Some(CtxRow::Separator)) {
        out.pop();
    }
    out
}

fn ctx_row_height(row: &CtxRow) -> f32 {
    match row {
        CtxRow::Separator => 9.0,
        _ => 30.0,
    }
}

/// Work item for the dedicated Properties thread.
#[cfg(windows)]
enum PropertiesRequest {
    Path(PathBuf),
    Multi(Vec<PathBuf>),
    ThisPc,
    RecycleBin,
}

/// Queue a Properties sheet on a dedicated STA thread with its own perpetual
/// message pump. Never open it on the gpui thread: `ShellExecuteExW` and
/// `SHMultiFileProperties` pump messages while building the sheet, which
/// re-enters gpui's foreground tasks while the App is already borrowed
/// (`BorrowMutError` inside a wndproc → process abort). The pump also keeps the
/// modeless sheet alive after the call returns.
#[cfg(windows)]
#[allow(unsafe_code)]
fn queue_properties(request: PropertiesRequest) {
    use std::sync::mpsc::{Sender, TryRecvError};
    use std::sync::{Mutex, OnceLock};
    static TX: OnceLock<Mutex<Sender<PropertiesRequest>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PropertiesRequest>();
        let spawned = std::thread::Builder::new()
            .name("atlas-properties".into())
            .spawn(move || unsafe {
                use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage,
                    MSG, PM_REMOVE, QS_ALLINPUT,
                };
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let mut msg = MSG::default();
                loop {
                    loop {
                        match rx.try_recv() {
                            Ok(PropertiesRequest::Path(path)) => shell_properties(&path),
                            Ok(PropertiesRequest::Multi(paths)) => multi_properties(&paths),
                            Ok(PropertiesRequest::ThisPc) => {
                                shell_properties_raw("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}");
                            }
                            Ok(PropertiesRequest::RecycleBin) => {
                                shell_properties_raw("::{645FF040-5081-101B-9F08-00AA002F954E}");
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                    let _ = MsgWaitForMultipleObjects(None, false, 50, QS_ALLINPUT);
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start properties thread");
        }
        Mutex::new(tx)
    });
    if let Some(tx) = tx.lock().or_else(atlas_model::sync::recover).ok() {
        let _ = tx.send(request);
    }
}

/// `ShellExecuteExW` "properties" verb. Runs on the Properties thread only.
#[cfg(windows)]
#[allow(unsafe_code)]
fn shell_properties_raw(target: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;

    let verb: Vec<u16> = "properties\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND::default(),
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOW.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut info);
    }
}

#[cfg(windows)]
fn shell_properties(path: &std::path::Path) {
    shell_properties_raw(&path.to_string_lossy());
}

/// Combined sheet for a multi-select (`SHMultiFileProperties`, as Explorer).
/// Falls back to one sheet per path when the data object can't be built.
#[cfg(windows)]
#[allow(unsafe_code)]
fn multi_properties(paths: &[PathBuf]) {
    use crate::dnd::windows::data_object::AtlasDataObject;
    use std::sync::atomic::AtomicU32;
    use windows::Win32::System::Ole::DROPEFFECT_COPY;
    use windows::Win32::UI::Shell::SHMultiFileProperties;

    let data_obj = AtlasDataObject::new(paths, DROPEFFECT_COPY, Arc::new(AtomicU32::new(0)));
    let ok = data_obj.is_some_and(|obj| unsafe { SHMultiFileProperties(&obj, 0).is_ok() });
    if !ok {
        for path in paths {
            shell_properties(path);
        }
    }
}

/// Open the native shell Properties dialog for `path` (any file system object).
/// No-op on non-Windows.
pub(crate) fn show_properties(path: &std::path::Path) {
    #[cfg(windows)]
    queue_properties(PropertiesRequest::Path(path.to_path_buf()));
    #[cfg(not(windows))]
    let _ = path;
}

/// Open the shell Properties dialog for "This PC".
pub(crate) fn show_this_pc_properties() {
    #[cfg(windows)]
    queue_properties(PropertiesRequest::ThisPc);
}

/// Open the native shell Properties dialog for the Recycle Bin.
pub(crate) fn show_recycle_bin_properties() {
    #[cfg(windows)]
    queue_properties(PropertiesRequest::RecycleBin);
}

/// Open the combined native Properties dialog for several paths at once.
#[cfg(windows)]
fn show_properties_multi(paths: &[PathBuf]) {
    queue_properties(PropertiesRequest::Multi(paths.to_vec()));
}

/// Rank `titles` against `query` (best first). Standalone so it doesn't need the
/// `App` borrow held by `ctx_menu_rows`.
fn rank_titles(query: &str, titles: &[String]) -> Vec<usize> {
    let mut scorer = atlas_core::search::fuzzy::FuzzyScorer::new();
    scorer.rank(query, titles.iter().map(|s| s.as_str()))
}

/// True when a native shell item is Explorer's built-in "New" submenu (replaced by
/// Atlas's own `NEW_GROUP` flyout carrying Folder, Empty file, and ShellNew templates).
#[cfg(windows)]
fn native_new_submenu(item: &UiNativeItem) -> bool {
    if !matches!(item.kind, UiItemKind::Submenu { .. }) {
        return false;
    }
    if item
        .verb
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("new"))
    {
        return true;
    }
    let label = item.title.replace('&', "").trim().to_lowercase();
    matches!(
        label.as_str(),
        "new" | "nuevo" | "neu" | "nouveau" | "nuovo" | "novo"
    )
}

/// Append one level of native items as compact rows (submenus open as side flyouts).
fn push_native_level(items: &[UiNativeItem], active_flyout: Option<u32>, out: &mut Vec<CtxRow>) {
    for it in items {
        match &it.kind {
            UiItemKind::Separator => out.push(CtxRow::Separator),
            UiItemKind::Normal => out.push(CtxRow::Native {
                id: it.id,
                title: it.title.clone(),
                icon: it.icon.clone(),
                depth: 0,
                submenu: false,
                expanded: false,
                disabled: it.disabled,
                is_default: it.is_default,
            }),
            UiItemKind::Submenu { .. } => out.push(CtxRow::Native {
                id: it.id,
                title: it.title.clone(),
                icon: it.icon.clone(),
                depth: 0,
                submenu: true,
                expanded: active_flyout == Some(it.id),
                disabled: it.disabled,
                is_default: it.is_default,
            }),
        }
    }
}

/// Find a native submenu by `id`, returning `Some(children.as_deref())` if found.
fn find_native_submenu<'a>(
    items: &'a [UiNativeItem],
    id: u32,
) -> Option<Option<&'a [UiNativeItem]>> {
    for it in items {
        if let UiItemKind::Submenu { children } = &it.kind {
            if it.id == id {
                return Some(children.as_deref());
            }
            if let Some(ch) = children {
                if let Some(found) = find_native_submenu(ch, id) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Look up a native submenu's title by `id` (used to preserve open flyouts when
/// stale cached IDs are replaced by the live shell menu).
#[cfg(windows)]
fn submenu_title_by_id(items: &[UiNativeItem], id: u32) -> Option<String> {
    for it in items {
        if let UiItemKind::Submenu { children } = &it.kind {
            if it.id == id {
                return Some(it.title.clone());
            }
            if let Some(ch) = children {
                if let Some(found) = submenu_title_by_id(ch, id) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Collect leaf candidates for search mode, prefixing nested titles ("A › B").
fn collect_native_leaves(
    items: &[UiNativeItem],
    prefix: &str,
    titles: &mut Vec<String>,
    cands: &mut Vec<CtxRow>,
) {
    for it in items {
        match &it.kind {
            UiItemKind::Separator => {}
            UiItemKind::Normal => {
                let full = if prefix.is_empty() {
                    it.title.clone()
                } else {
                    format!("{prefix}{}", it.title)
                };
                titles.push(full.clone());
                cands.push(CtxRow::Native {
                    id: it.id,
                    title: full,
                    icon: it.icon.clone(),
                    depth: 0,
                    submenu: false,
                    expanded: false,
                    disabled: it.disabled,
                    is_default: it.is_default,
                });
            }
            UiItemKind::Submenu { children } => {
                if let Some(ch) = children {
                    let next = format!("{prefix}{} › ", it.title);
                    collect_native_leaves(ch, &next, titles, cands);
                }
            }
        }
    }
}

/// True when submenu `id` exists but its children are not yet loaded.
fn submenu_children_missing(items: &[UiNativeItem], id: u32) -> bool {
    for it in items {
        if let UiItemKind::Submenu { children } = &it.kind {
            if it.id == id {
                return children.is_none();
            }
            if let Some(ch) = children {
                if submenu_children_missing(ch, id) {
                    return true;
                }
            }
        }
    }
    false
}

/// Id of the top-level submenu called `title`.
#[cfg(windows)]
fn submenu_id_by_title(items: &[UiNativeItem], title: &str) -> Option<u32> {
    items
        .iter()
        .find(|it| matches!(it.kind, UiItemKind::Submenu { .. }) && it.title == title)
        .map(|it| it.id)
}

/// Place freshly-expanded children under submenu `id` (depth ≥ 2 lazy path).
/// `slot` is taken once the target is found, so recursion stops cleanly.
fn fill_submenu(items: &mut [UiNativeItem], id: u32, slot: &mut Option<Vec<UiNativeItem>>) {
    for it in items.iter_mut() {
        if let UiItemKind::Submenu { children } = &mut it.kind {
            if it.id == id {
                *children = slot.take();
                return;
            }
            if let Some(ch) = children {
                fill_submenu(ch, id, slot);
                if slot.is_none() {
                    return;
                }
            }
        }
    }
}

/// Capture the cursor position in physical screen pixels (for `ptInvoke`).
#[cfg(windows)]
#[allow(unsafe_code)]
fn cursor_screen_pos() -> (i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

#[cfg(not(windows))]
fn cursor_screen_pos() -> (i32, i32) {
    (0, 0)
}

/// Identify the native action already supplied by Atlas's selection menu.
#[cfg(windows)]
fn native_properties_item(item: &crate::shell_menu::NativeMenuItem) -> bool {
    if !matches!(item.kind, crate::shell_menu::NativeItemKind::Normal) {
        return false;
    }
    if let Some(verb) = &item.verb {
        return verb.eq_ignore_ascii_case("properties");
    }
    // Some shell handlers do not expose a canonical verb. Only accept exact
    // system labels; application-specific commands must remain available.
    ["properties", "propiedades"]
        .iter()
        .any(|title| item.title.eq_ignore_ascii_case(title))
}

/// Convert worker `NativeMenuItem`s (with `RawIcon`) to UI items whose icons are
/// GPU textures. Recurses into eagerly-loaded submenu children.
#[cfg(windows)]
fn native_items_to_ui(
    items: Vec<crate::shell_menu::NativeMenuItem>,
    cx: &mut Context<App>,
) -> Vec<UiNativeItem> {
    use crate::shell_menu::NativeItemKind;
    let _ = cx;
    items
        .into_iter()
        .map(|it| {
            let icon = it.icon.and_then(raw_icon_to_texture);
            let kind = match it.kind {
                NativeItemKind::Normal => UiItemKind::Normal,
                NativeItemKind::Separator => UiItemKind::Separator,
                NativeItemKind::Submenu { children } => UiItemKind::Submenu {
                    children: children.map(|ch| native_items_to_ui(ch, cx)),
                },
            };
            UiNativeItem {
                id: it.id,
                title: it.title,
                verb: it.verb,
                icon,
                kind,
                disabled: it.disabled,
                is_default: it.is_default,
            }
        })
        .collect()
}

/// `RawIcon` (straight RGBA) → `RenderImage` (gpui expects BGRA, so swap R↔B).
#[cfg(windows)]
fn raw_icon_to_texture(raw: crate::shell_menu::RawIcon) -> Option<Arc<RenderImage>> {
    let mut bytes = raw.rgba;
    for px in bytes.chunks_exact_mut(4) {
        px.swap(0, 2); // RGBA → BGRA
    }
    let buf = image::RgbaImage::from_raw(raw.w, raw.h, bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_group_checks_the_current_column_and_direction() {
        let current = (SortColumn::Modified, SortDir::Desc);
        let checked: Vec<_> = SORT_CHOICES
            .into_iter()
            .filter(|choice| choice.is_active(&current))
            .collect();
        assert_eq!(
            checked,
            [
                SortChoice::Column(SortColumn::Modified),
                SortChoice::Dir(SortDir::Desc)
            ]
        );
        // Kind and Extension both read as "Type".
        assert!(SortChoice::Column(SortColumn::Extension)
            .is_active(&(SortColumn::Extension, SortDir::Asc)));
    }

    #[test]
    fn view_presets_round_trip_and_snap_grid_sizes() {
        for preset in VIEW_PRESETS {
            let size = preset.thumbnail_size().unwrap_or(128.0);
            assert_eq!(ViewPreset::current(&preset.view_mode(), size), *preset);
        }
        assert_eq!(
            ViewPreset::current(&ViewMode::Grid, 128.0),
            ViewPreset::IconsLarge
        );
        assert_eq!(
            ViewPreset::current(&ViewMode::Grid, 384.0),
            ViewPreset::IconsXl
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_properties_identity_preserves_application_commands_and_submenus() {
        use crate::shell_menu::{NativeItemKind, NativeMenuItem};
        let item = |title: &str, verb: Option<&str>, kind| NativeMenuItem {
            id: 42,
            title: title.into(),
            verb: verb.map(str::to_owned),
            icon: None,
            kind,
            disabled: false,
            is_default: false,
        };
        for (title, verb) in [
            ("Properties", None),
            ("Propiedades", None),
            ("Localized", Some("PROPERTIES")),
        ] {
            assert!(native_properties_item(&item(
                title,
                verb,
                NativeItemKind::Normal
            )));
        }
        for (title, verb) in [
            ("Image properties", None),
            ("Properties", Some("app.properties")),
            ("WinRAR", None),
        ] {
            assert!(!native_properties_item(&item(
                title,
                verb,
                NativeItemKind::Normal
            )));
        }
        assert!(!native_properties_item(&item(
            "Properties",
            None,
            NativeItemKind::Submenu { children: None }
        )));
    }

    #[test]
    fn every_atlas_menu_command_uses_the_palette_binding_registry() {
        for items in [ATLAS_ITEMS, ATLAS_ITEMS_BACKGROUND, ATLAS_ITEMS_RECYCLE] {
            for (cmd, _) in items {
                assert!(
                    crate::input::commands::command_remappable(cmd.command_id()),
                    "{}",
                    cmd.command_id()
                );
            }
        }
    }
}
