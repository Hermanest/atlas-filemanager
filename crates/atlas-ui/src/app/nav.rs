use crate::app::App;
use atlas_model::layout_tree::{Tile, TileId};
use atlas_model::location::Location;
use std::path::PathBuf;

/// Location a tab is effectively showing. In Columns (Miller) view the tab's
/// own `location` stays pinned to the root column while the user opens deeper
/// columns, so the deepest open column wins.
pub(crate) fn effective_tab_location<'a>(
    tab: &'a atlas_model::pane::TabData,
    tab_state: Option<&'a atlas_model::tab::TabState>,
) -> &'a Location {
    if tab.view_mode == atlas_model::settings::ViewMode::Miller {
        if let Some(active) = tab_state.and_then(|ts| ts.miller.active_location()) {
            return active;
        }
    }
    &tab.location
}

/// Destination directory for a paste into `location`, or `None` when the
/// location cannot receive files. Remote (provider) locations paste to the
/// remote root path, represented by an empty path.
pub(crate) fn paste_destination(location: &Location) -> Option<PathBuf> {
    if let Some(dir) = location.fs_dir() {
        return Some(dir.to_path_buf());
    }
    #[cfg(feature = "provider-host")]
    if matches!(location, Location::Remote { .. }) {
        return Some(PathBuf::new());
    }
    None
}

/// Controls how `navigate_to` manipulates the history stacks.
pub(crate) enum NavKind {
    /// Push current location onto history, clear forward stack.
    Push,
    /// Caller already popped from history; push current to forward stack.
    Back,
    /// Caller already popped from forward stack; push current to history.
    Forward,
}

impl App {
    pub(crate) fn toggle_folder_view_recursive(&mut self) {
        use atlas_model::profiles::{FolderViewFeature, FolderViewPref};
        let Some(tab) = self.tab_data_for(self.state.focused_tile) else {
            return;
        };
        let Location::Directory(path) = &tab.location else {
            return;
        };
        let path = path.clone();
        let mut prefs = self.state.profiles.active().scoped::<FolderViewFeature>();
        let recursive = !prefs.get_exact(&path).is_some_and(|pref| pref.recursive);
        let pref = FolderViewPref {
            view_mode: tab.view_mode.clone(),
            sort_col: tab.sort_col.clone(),
            sort_dir: tab.sort_dir.clone(),
            columns: tab.details_columns.clone(),
            recursive,
        };
        prefs.set(path, pref);
        self.state
            .profiles
            .active_mut()
            .set_scoped::<FolderViewFeature>(&prefs);
        atlas_core::util::config::refresh_bookmark_volumes(&mut self.state.profiles);
        atlas_core::util::config::save_profiles(&self.state.profiles);
        self.toast_info(if recursive {
            rust_i18n::t!("folder_inherit_enabled").to_string()
        } else {
            rust_i18n::t!("folder_inherit_disabled").to_string()
        });
    }

    pub(crate) fn recent_folders(&self) -> Vec<PathBuf> {
        use atlas_model::profiles::RecentFoldersFeature;
        self.state
            .profiles
            .active()
            .scoped::<RecentFoldersFeature>()
    }

    pub(crate) fn push_recent_folder(&mut self, path: &std::path::Path) {
        if atlas_core::vault::live::is_private(path) {
            return;
        }
        if self.drag_hover.navigation_is_provisional() {
            return;
        }
        use atlas_model::profiles::RecentFoldersFeature;
        let mut recent = self
            .state
            .profiles
            .active()
            .scoped::<RecentFoldersFeature>();
        recent.retain(|p| p != path);
        recent.push(path.to_path_buf());
        if recent.len() > 50 {
            recent.remove(0);
        }
        self.state
            .profiles
            .active_mut()
            .set_scoped::<RecentFoldersFeature>(&recent);
        atlas_core::util::config::refresh_bookmark_volumes(&mut self.state.profiles);
    }

    /// Active directory location shown by breadcrumbs, tab titles, path edit,
    /// bookmarks, and NavigateUp. In Column (Miller) view this tracks the
    /// deepest open column rather than staying pinned to the root column.
    pub(crate) fn effective_pane_location(&self, tab_id: TileId) -> Option<Location> {
        let tab = self.tab_data_for(tab_id)?;
        Some(effective_tab_location(tab, self.state.tab_states.get(&tab_id)).clone())
    }

    pub(crate) fn capture_miller_snapshot(
        &self,
        tab_id: TileId,
    ) -> Option<atlas_model::tab::MillerSnapshot> {
        let is_miller = self
            .tab_data_for(tab_id)
            .is_some_and(|tab| tab.view_mode == atlas_model::settings::ViewMode::Miller);
        if !is_miller {
            return None;
        }
        self.state
            .tab_states
            .get(&tab_id)
            .and_then(|ts| ts.miller.capture_snapshot())
    }

    fn collect_loaded_miller_columns(
        &self,
        tab_id: TileId,
    ) -> std::collections::HashMap<
        Location,
        (std::sync::Arc<[atlas_model::file_entry::FileEntry]>, bool),
    > {
        let mut loaded = std::collections::HashMap::new();
        if let Some(ts) = self.state.tab_states.get(&tab_id) {
            for col in &ts.miller.columns {
                if col.load_state == atlas_model::tab::LoadState::Loaded {
                    loaded.insert(
                        col.location.clone(),
                        (col.entries.clone(), col.has_excluded_items),
                    );
                }
            }
        }
        loaded
    }

    pub(crate) fn push_miller_history_snapshot(
        &mut self,
        tab_id: TileId,
        history_len_after_push: usize,
        snapshot: Option<atlas_model::tab::MillerSnapshot>,
        clear_forward: bool,
    ) {
        let ts = self.state.tab_states.entry(tab_id).or_default();
        ts.miller_history
            .resize(history_len_after_push.saturating_sub(1), None);
        ts.miller_history.push(snapshot);
        if clear_forward {
            ts.miller_history_forward.clear();
        }
    }

    fn push_miller_forward_snapshot(
        &mut self,
        tab_id: TileId,
        forward_len_after_push: usize,
        snapshot: Option<atlas_model::tab::MillerSnapshot>,
    ) {
        let ts = self.state.tab_states.entry(tab_id).or_default();
        ts.miller_history_forward
            .resize(forward_len_after_push.saturating_sub(1), None);
        ts.miller_history_forward.push(snapshot);
    }

    fn pop_miller_history_snapshot(
        &mut self,
        tab_id: TileId,
        history_len_before_pop: usize,
    ) -> Option<atlas_model::tab::MillerSnapshot> {
        let ts = self.state.tab_states.get_mut(&tab_id)?;
        ts.miller_history.resize(history_len_before_pop, None);
        ts.miller_history.pop().flatten()
    }

    fn pop_miller_forward_snapshot(
        &mut self,
        tab_id: TileId,
        forward_len_before_pop: usize,
    ) -> Option<atlas_model::tab::MillerSnapshot> {
        let ts = self.state.tab_states.get_mut(&tab_id)?;
        ts.miller_history_forward
            .resize(forward_len_before_pop, None);
        ts.miller_history_forward.pop().flatten()
    }

    /// Restore a saved Column View snapshot (opened columns, focused column,
    /// and per-column selected folders/files), reusing already-loaded column
    /// entries when available and loading any missing columns asynchronously.
    pub(crate) fn restore_miller_snapshot(
        &mut self,
        tab_id: TileId,
        snapshot: atlas_model::tab::MillerSnapshot,
        reusable: &std::collections::HashMap<
            Location,
            (std::sync::Arc<[atlas_model::file_entry::FileEntry]>, bool),
        >,
    ) {
        if snapshot.columns.is_empty() {
            return;
        }
        let (sort_col, sort_dir, folder_order) = self
            .tab_data_for(tab_id)
            .map(|td| (td.sort_col.clone(), td.sort_dir.clone(), td.folder_order))
            .unwrap_or((
                Default::default(),
                Default::default(),
                atlas_model::pane::FolderOrder::default(),
            ));
        let prev_locations: Vec<Location> = self
            .state
            .tab_states
            .get(&tab_id)
            .map(|ts| {
                ts.miller
                    .columns
                    .iter()
                    .map(|c| c.location.clone())
                    .collect()
            })
            .unwrap_or_default();

        let mut new_columns = Vec::with_capacity(snapshot.columns.len());
        let mut to_load = Vec::new();
        let mut scroll_targets: Vec<(usize, usize)> = Vec::new();

        for (ci, col_snap) in snapshot.columns.into_iter().enumerate() {
            let mut col = atlas_model::tab::MillerColumn::new(col_snap.location.clone());
            if let Some((entries, has_excluded)) = reusable.get(&col_snap.location) {
                let mut sorted = entries.to_vec();
                atlas_core::fs::list::sort_entries(&mut sorted, &sort_col, &sort_dir, folder_order);
                col.entries = sorted.into();
                col.has_excluded_items = *has_excluded;
                col.load_state = atlas_model::tab::LoadState::Loaded;
                if let Some(cursor) = col.apply_pending_selection(&col_snap.selection) {
                    scroll_targets.push((ci, cursor));
                }
            } else {
                col.pending_selection = Some(col_snap.selection);
                to_load.push(col_snap.location);
            }
            new_columns.push(col);
        }

        let new_len = new_columns.len();
        let new_locations: Vec<Location> = new_columns.iter().map(|c| c.location.clone()).collect();
        let focused = snapshot.focused.min(new_len.saturating_sub(1));

        let mut scroll_positions: Vec<(usize, usize)> = Vec::new();
        {
            let ts = self.state.tab_states.entry(tab_id).or_default();
            ts.miller.columns = new_columns;
            ts.miller.focused = focused;
            for (ci, cursor) in scroll_targets {
                if let Some(pos) = ts
                    .miller_visible_indices(ci)
                    .iter()
                    .position(|idx| *idx == cursor)
                {
                    scroll_positions.push((ci, pos));
                }
            }
        }

        self.miller_scroll_handles.retain(|(pane, ci), _| {
            if *pane != tab_id {
                return true;
            }
            *ci < new_len && prev_locations.get(*ci) == new_locations.get(*ci)
        });
        for (ci, pos) in scroll_positions {
            let scroll = self.miller_scroll_handles.entry((tab_id, ci)).or_default();
            scroll.scroll_to_item(pos, gpui::ScrollStrategy::Nearest);
        }
        for loc in to_load {
            self.spawn_miller_list(tab_id, loc);
        }
        self.dirty_panes.insert(tab_id);
    }

    fn apply_same_root_miller_history_step(
        &mut self,
        tab_id: TileId,
        snapshot: atlas_model::tab::MillerSnapshot,
        kind: NavKind,
    ) {
        let effective_old = self.effective_pane_location(tab_id);
        let current_snapshot = self.capture_miller_snapshot(tab_id);
        let reusable = self.collect_loaded_miller_columns(tab_id);
        let target_effective = snapshot
            .columns
            .last()
            .map(|c| c.location.clone())
            .or_else(|| self.tab_data_for(tab_id).map(|p| p.location.clone()));

        let mut push_meta: Option<(bool, usize)> = None;
        if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tab_id) {
            let history_old = effective_old.unwrap_or_else(|| pane.location.clone());
            if let Some(target_loc) = &target_effective {
                pane.breadcrumb_trail = match (history_old.fs_dir(), target_loc.fs_dir()) {
                    (Some(old), Some(new)) => pane
                        .breadcrumb_trail
                        .as_ref()
                        .filter(|trail| trail.starts_with(new))
                        .cloned()
                        .or_else(|| {
                            (old != new && old.starts_with(new)).then(|| old.to_path_buf())
                        }),
                    _ => None,
                };
            }
            match kind {
                NavKind::Back => {
                    pane.history_forward.push(history_old);
                    push_meta = Some((false, pane.history_forward.len()));
                }
                NavKind::Forward => {
                    pane.history.push(history_old);
                    push_meta = Some((true, pane.history.len()));
                }
                NavKind::Push => {}
            }
        }
        if let Some((to_back, len)) = push_meta {
            if to_back {
                self.push_miller_history_snapshot(tab_id, len, current_snapshot, false);
            } else {
                self.push_miller_forward_snapshot(tab_id, len, current_snapshot);
            }
        }

        self.rubber = None;
        self.pending_folder_click = None;
        self.pending_miller_collapse = None;
        self.typed_selection = None;
        self.state.clear_preview(tab_id);
        self.preview_textures.remove(&tab_id);
        self.multi_textures.remove(&tab_id);
        self.preview_editor = None;
        self.state.focused_tile = tab_id;
        self.restore_miller_snapshot(tab_id, snapshot, &reusable);
    }

    /// Single entry point for all navigation. Handles history, watcher lifecycle,
    /// recent folders, begin_navigation, focused_tile, and spawn_list.
    pub(crate) fn navigate_to(&mut self, tab_id: TileId, loc: Location, kind: NavKind) {
        self.navigate_to_with_miller(tab_id, loc, kind, None);
    }

    fn navigate_to_with_miller(
        &mut self,
        tab_id: TileId,
        mut loc: Location,
        kind: NavKind,
        restore_miller: Option<atlas_model::tab::MillerSnapshot>,
    ) {
        if atlas_core::vault::live::is_private(&loc.display_path())
            && !self.owns_native_vault_path(&loc.display_path())
        {
            self.toast_error(rust_i18n::t!("vault_access_denied").to_string());
            return;
        }
        if let Location::Archive { archive, .. } = &loc {
            if atlas_core::vault::live::is_private(archive) {
                self.process_actions(vec![crate::input::action::Action::Open(vec![
                    archive.clone()
                ])]);
                return;
            }
        }
        if let Some(path) = loc.fs_dir() {
            if atlas_core::vault::is_private_path(path) {
                self.state.focused_tile = tab_id;
            }
            if self.try_open_vault(path) {
                return;
            }
        }
        let tab_id = match self.resolve_pane(tab_id) {
            Some(id) => id,
            None => return,
        };
        atlas_core::fs::paths::normalize_wsl_location_path(&mut loc);

        let effective_old = self.effective_pane_location(tab_id);
        let old_miller_snapshot = self.capture_miller_snapshot(tab_id);
        let reusable_miller = if restore_miller.is_some() {
            self.collect_loaded_miller_columns(tab_id)
        } else {
            std::collections::HashMap::new()
        };

        // In Column View, clicking the already-active deepest breadcrumb segment
        // should keep the open column cascade instead of collapsing parent columns.
        if matches!(kind, NavKind::Push)
            && restore_miller.is_none()
            && effective_old.as_ref() == Some(&loc)
            && self
                .tab_data_for(tab_id)
                .is_some_and(|p| p.view_mode == atlas_model::settings::ViewMode::Miller)
            && self
                .state
                .tab_states
                .get(&tab_id)
                .is_some_and(|ts| ts.miller.columns.len() > 1)
        {
            if let Some(ts) = self.state.tab_states.get_mut(&tab_id) {
                ts.miller.focused = ts.miller.columns.len().saturating_sub(1);
            }
            self.state.focused_tile = tab_id;
            self.dirty_panes.insert(tab_id);
            return;
        }

        #[cfg(feature = "provider-host")]
        let _ = self
            .cloud_tx
            .send(atlas_core::cloud::CloudCmd::CancelList { tab: tab_id });
        if let Some(from) = effective_old
            .clone()
            .or_else(|| self.tab_data_for(tab_id).map(|pane| pane.location.clone()))
        {
            let target_for_transition = restore_miller
                .as_ref()
                .and_then(|s| s.columns.last().map(|c| &c.location))
                .unwrap_or(&loc);
            self.pane_view_transitions
                .entry(tab_id)
                .or_default()
                .navigate(&from, target_for_transition, matches!(kind, NavKind::Back));
        }
        self.file_filter_projections.remove(&tab_id);
        self.rubber = None;
        self.pending_folder_click = None;
        self.pending_miller_collapse = None;
        // A glide belongs to its current listing, never to the next folder.
        if let Some(handle) = self.scroll_handles.get(&tab_id) {
            let scroll = &handle.0.borrow().base_handle;
            scroll.set_offset(scroll.offset());
        }
        for ((pane, _), handle) in &self.miller_scroll_handles {
            if *pane == tab_id {
                let scroll = &handle.0.borrow().base_handle;
                scroll.set_offset(scroll.offset());
            }
        }

        // Per-folder view/sort memory (F3 #14): looked up before the mutable
        // pane borrow below so it can be applied in the same pass.
        let restored_view_pref = if let Location::Directory(path) = &loc {
            use atlas_model::profiles::FolderViewFeature;
            self.state
                .profiles
                .active()
                .scoped::<FolderViewFeature>()
                .get(path)
        } else {
            None
        };
        // Folders with no remembered order take the default sort, if one is set (#88).
        let default_sort = matches!(loc, Location::Directory(_))
            .then(|| self.state.settings.default_sort.clone())
            .flatten();
        let sticky_search = self.state.settings.filter_sticky
            && self
                .tab_data_for(tab_id)
                .is_some_and(|tab| tab.location.fs_dir().is_some())
            && loc.fs_dir().is_some();

        // ── 1. History manipulation ──────────────────────────────────────────
        let mut history_sync: Option<(bool, usize, bool)> = None;
        if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tab_id) {
            #[cfg(feature = "provider-host")]
            if matches!(loc, Location::Remote { .. })
                && matches!(
                    pane.view_mode,
                    atlas_model::settings::ViewMode::Tree | atlas_model::settings::ViewMode::Miller
                )
            {
                pane.view_mode = atlas_model::settings::ViewMode::Details;
            }
            let old = pane.location.clone();
            let history_old = effective_old.unwrap_or_else(|| old.clone());
            let target_effective = restore_miller
                .as_ref()
                .and_then(|s| s.columns.last().map(|c| &c.location))
                .unwrap_or(&loc);
            pane.breadcrumb_trail = match (history_old.fs_dir(), target_effective.fs_dir()) {
                (Some(old), Some(new)) => pane
                    .breadcrumb_trail
                    .as_ref()
                    .filter(|trail| trail.starts_with(new))
                    .cloned()
                    .or_else(|| (old != new && old.starts_with(new)).then(|| old.to_path_buf())),
                _ => None,
            };
            match kind {
                NavKind::Push => {
                    if history_old != loc || old != loc {
                        pane.history.push(history_old);
                        pane.history_forward.clear();
                        history_sync = Some((true, pane.history.len(), true));
                    }
                }
                NavKind::Back => {
                    pane.history_forward.push(history_old);
                    history_sync = Some((false, pane.history_forward.len(), false));
                }
                NavKind::Forward => {
                    pane.history.push(history_old);
                    history_sync = Some((true, pane.history.len(), false));
                }
            }
            pane.location = loc.clone();
            pane.volume_serial = None;
            pane.reconcile_volume(&self.mounted_volumes);
            pane.details_columns = restored_view_pref
                .as_ref()
                .and_then(|pref| pref.columns.clone());
            if let Some(pref) = restored_view_pref {
                if restore_miller.is_none() {
                    pane.view_mode = pref.view_mode;
                }
                pane.sort_col = pref.sort_col;
                pane.sort_dir = pref.sort_dir;
            } else if let Some((col, dir)) = default_sort {
                pane.sort_col = col;
                pane.sort_dir = dir;
            }
        }
        if let Some((to_back, len, clear_forward)) = history_sync {
            if to_back {
                self.push_miller_history_snapshot(tab_id, len, old_miller_snapshot, clear_forward);
            } else {
                self.push_miller_forward_snapshot(tab_id, len, old_miller_snapshot);
            }
        }

        // ── 2. Watcher lifecycle ─────────────────────────────────────────────
        // Only Directory locations get a watcher; entering an archive/tag/remote
        // drops any lingering watcher for this pane (fixes stale-watcher bug on back).
        match &loc {
            Location::Directory(path) => {
                self.watchers.remove(&tab_id);
                if let Ok(handle) = atlas_core::fs::watcher::watch_path(path, self.tx.clone()) {
                    self.watchers.insert(tab_id, handle);
                }
            }
            _ => {
                self.watchers.remove(&tab_id);
            }
        }

        // ── 3. Recent folders (Directory only) ──────────────────────────────
        let recent_loc = restore_miller
            .as_ref()
            .and_then(|s| s.columns.last().map(|c| &c.location))
            .unwrap_or(&loc);
        if let Location::Directory(path) = recent_loc {
            self.push_recent_folder(path);
        }

        // ── 4. Begin navigation ──────────────────────────────────────────────
        let had_entries = self
            .state
            .tab_states
            .get(&tab_id)
            .is_some_and(|ts| !ts.entries.is_empty());
        if let Some(ts) = self.state.tab_states.get_mut(&tab_id) {
            ts.begin_navigation_preserving_filter(sticky_search);
        }
        self.typed_selection = None;
        // Drop the pane's filter input so its stale text can't re-apply the old
        // filter to the new directory through the bottom-bar value sync.
        self.search_inputs.remove(&tab_id);
        self.state.clear_preview(tab_id);
        self.preview_textures.remove(&tab_id);
        self.multi_textures.remove(&tab_id);
        self.preview_editor = None;

        // ── 5. Stale drag geometry ───────────────────────────────────────────
        // Navigating mid-drag (spring-load) leaves this pane's row-level hover
        // targets and OLE zone dest pointing at the *previous* listing — a drop
        // would route to a folder that is no longer on screen. Prune the row
        // targets (the next prepaint re-registers fresh ones; meanwhile the
        // pane-bounds fallback reads the live location) and rewrite the OLE
        // zone dest in place, since the nested DoDragDrop loop may resolve a
        // drop before the next frame recommits zones.
        {
            self.pending_drag_hover_targets.retain(|target| {
                !matches!(&target.id,
                    crate::ui::drag_hover::DragHoverId::Folder(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Column(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Breadcrumb(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Chrome(_, pane) if *pane == tab_id)
            });
            self.row_rects.borrow_mut().remove(&tab_id);
            #[cfg(windows)]
            if let Some(dnd) = &self.dnd {
                if let Some(mut zones) = dnd.zones.lock().or_else(atlas_model::sync::recover).ok() {
                    match crate::ui::drag_hover::location_drop_command(&loc) {
                        crate::ui::drag_hover::DragHoverDropCommand::TransferTo(dest) => {
                            zones.set_dest_for_pane(tab_id.0, dest);
                        }
                        _ => zones.remove_pane(tab_id.0),
                    }
                }
            }
        }

        // ── 6. Focused tile + listing ────────────────────────────────────────
        self.state.focused_tile = tab_id;
        self.spawn_list(tab_id, loc);
        if let Some(snap) = restore_miller {
            if self
                .tab_data_for(tab_id)
                .is_some_and(|p| p.view_mode == atlas_model::settings::ViewMode::Miller)
            {
                self.restore_miller_snapshot(tab_id, snap, &reusable_miller);
            }
        }
        #[cfg(windows)]
        self.publish_native_drop_snapshot();
        // Keep an already-painted pane mounted until BgResult atomically replaces
        // it. Repainting the empty begin_navigation state caused a visible flash.
        // New/empty panes still need their initial loading state painted.
        if !had_entries {
            self.dirty_panes.insert(tab_id);
        }
    }

    /// Persist a per-folder view/sort pref (F3 #14). No-op when `pref` is `None`
    /// (non-directory locations don't get remembered).
    pub(crate) fn save_folder_view_pref(
        &mut self,
        pref: Option<(PathBuf, atlas_model::profiles::FolderViewPref)>,
    ) {
        let Some((path, mut pref)) = pref else { return };
        if atlas_core::vault::live::is_private(&path) {
            return;
        }
        use atlas_model::profiles::FolderViewFeature;
        let mut prefs = self.state.profiles.active().scoped::<FolderViewFeature>();
        if let Some(previous) = prefs.get_exact(&path) {
            pref.recursive = previous.recursive;
        }
        if pref.columns.is_none() {
            pref.columns = self
                .tab_data_for(self.state.focused_tile)
                .and_then(|tab| tab.details_columns.clone());
        }
        if prefs.get_exact(&path).as_ref() == Some(&pref) {
            return;
        }
        prefs.set(path, pref);
        self.state
            .profiles
            .active_mut()
            .set_scoped::<FolderViewFeature>(&prefs);
        atlas_core::util::config::refresh_bookmark_volumes(&mut self.state.profiles);
        atlas_core::util::config::save_profiles(&self.state.profiles);
    }

    // ── Thin public wrappers ──────────────────────────────────────────────────

    /// Navigate to an explicit local destination, regardless of the source account.
    pub(crate) fn navigate(&mut self, tab_id: TileId, path: PathBuf) {
        self.navigate_to(tab_id, Location::Directory(path), NavKind::Push);
    }

    /// Entry activation carries its source location. Remote names that resemble
    /// Windows paths must still stay remote; sidebar/local destinations use navigate.
    pub(crate) fn navigate_entry(&mut self, tab_id: TileId, path: PathBuf) {
        let loc = entry_destination(self.tab_data_for(tab_id).map(|td| &td.location), path);
        self.navigate_to(tab_id, loc, NavKind::Push);
    }

    pub(crate) fn navigate_back(&mut self, tab_id: TileId) {
        let Some(tab_id) = self.resolve_pane(tab_id) else {
            return;
        };
        let (prev, len_before, is_miller, current_root) =
            match self.state.pane_tree.tiles.get_mut(tab_id) {
                Some(Tile::Pane(pane)) => {
                    let len_before = pane.history.len();
                    let prev = pane.history.pop();
                    let is_miller = pane.view_mode == atlas_model::settings::ViewMode::Miller;
                    let root = pane.location.clone();
                    (prev, len_before, is_miller, root)
                }
                _ => (None, 0, false, Location::RecycleBin),
            };
        let Some(loc) = prev else {
            return;
        };
        let prev_miller = self.pop_miller_history_snapshot(tab_id, len_before);
        if is_miller {
            if let Some(snap) = prev_miller {
                if let Some(root) = snap.columns.first().map(|c| c.location.clone()) {
                    if root == current_root {
                        self.apply_same_root_miller_history_step(tab_id, snap, NavKind::Back);
                        return;
                    }
                    self.navigate_to_with_miller(tab_id, root, NavKind::Back, Some(snap));
                    return;
                }
            }
        }
        self.select_folder_left_behind(tab_id, &current_root, &loc);
        self.navigate_to_with_miller(tab_id, loc, NavKind::Back, None);
    }

    pub(crate) fn navigate_forward(&mut self, tab_id: TileId) {
        let Some(tab_id) = self.resolve_pane(tab_id) else {
            return;
        };
        let (next, len_before, is_miller, current_root) =
            match self.state.pane_tree.tiles.get_mut(tab_id) {
                Some(Tile::Pane(pane)) => {
                    let len_before = pane.history_forward.len();
                    let next = pane.history_forward.pop();
                    let is_miller = pane.view_mode == atlas_model::settings::ViewMode::Miller;
                    let root = pane.location.clone();
                    (next, len_before, is_miller, root)
                }
                _ => (None, 0, false, Location::RecycleBin),
            };
        let Some(loc) = next else {
            return;
        };
        let next_miller = self.pop_miller_forward_snapshot(tab_id, len_before);
        if is_miller {
            if let Some(snap) = next_miller {
                if let Some(root) = snap.columns.first().map(|c| c.location.clone()) {
                    if root == current_root {
                        self.apply_same_root_miller_history_step(tab_id, snap, NavKind::Forward);
                        return;
                    }
                    self.navigate_to_with_miller(tab_id, root, NavKind::Forward, Some(snap));
                    return;
                }
            }
        }
        self.navigate_to_with_miller(tab_id, loc, NavKind::Forward, None);
    }

    pub(crate) fn navigate_up(&mut self, tab_id: TileId) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(mount) = &self.vault_mount {
            if self
                .effective_pane_location(tab_id)
                .as_ref()
                .and_then(|loc| loc.fs_dir())
                == Some(mount.path())
            {
                if let Some(parent) = mount.root().parent() {
                    self.navigate(tab_id, parent.to_path_buf());
                    return;
                }
            }
        }

        let Some(current) = self.effective_pane_location(tab_id) else {
            return;
        };

        if let Some(loc) = current.ascend() {
            self.select_folder_left_behind(tab_id, &current, &loc);
            self.navigate_to(tab_id, loc, NavKind::Push);
        }
    }

    /// Going up highlights the folder just left, so the
    /// arrow keys continue from there instead of the top of the listing.
    fn select_folder_left_behind(&mut self, tab_id: TileId, from: &Location, to: &Location) {
        if let Some(child) = folder_left_behind(from, to) {
            self.pending_select = Some((tab_id, child));
        }
    }

    /// Enter an archive file or navigate to a subdirectory within one already open.
    pub(crate) fn navigate_into_archive(
        &mut self,
        tab_id: TileId,
        archive: PathBuf,
        inner: PathBuf,
    ) {
        let loc = Location::Archive { archive, inner };
        self.navigate_to(tab_id, loc, NavKind::Push);
    }

    /// Shared file activation for flat, Tree and Miller views. Virtual paths
    /// must be extracted before opening; local archives stay inside Atlas.
    pub(crate) fn activate_file_path(
        &mut self,
        tile: TileId,
        path: PathBuf,
        archive_root: Option<PathBuf>,
    ) {
        if let Some(archive) = archive_root {
            let open_id = self.state.next_op_id();
            self.rt.spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    #[allow(clippy::disallowed_methods)] // reason: background extraction
                    let result = (|| -> anyhow::Result<()> {
                        let stamp = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_nanos();
                        let dir = std::env::temp_dir()
                            .join("atlas-open")
                            .join(format!("{}-{stamp}-{open_id}", std::process::id()));
                        std::fs::create_dir_all(&dir)?;
                        let dest = dir.join(path.file_name().unwrap_or_default());
                        let provider = atlas_core::fs::archive::open(&archive)
                            .ok_or_else(|| anyhow::anyhow!("Cannot open archive"))?;
                        provider.extract_to(&path, &dest)?;
                        open::that(dest)?;
                        Ok(())
                    })();
                    if let Err(error) = result {
                        tracing::warn!(%error, "archive file activation failed");
                    }
                })
                .await;
            });
            return;
        }
        #[cfg(feature = "provider-host")]
        if self.open_remote_paths_for(tile, &[path.clone()]) {
            return;
        }
        if atlas_core::fs::archive::is_archive_path(&path) {
            self.navigate_into_archive(tile, path, PathBuf::new());
        } else {
            self.spawn_open_files(vec![path]);
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn resolve_pane(&self, tab_id: TileId) -> Option<TileId> {
        if matches!(self.state.pane_tree.tiles.get(tab_id), Some(Tile::Pane(_))) {
            return Some(tab_id);
        }
        let focused = self.state.focused_tile;
        if matches!(self.state.pane_tree.tiles.get(focused), Some(Tile::Pane(_))) {
            return Some(focused);
        }
        self.state.all_pane_tile_ids().into_iter().next()
    }

    /// Dispatch a background listing based on location type (for refresh/toggle-hidden).
    /// Does NOT manipulate history or begin_navigation; use `navigate_to` for navigation.
    pub(crate) fn dispatch_list(
        &mut self,
        tab_id: TileId,
        loc: Location,
        col: atlas_model::file_entry::SortColumn,
        dir: atlas_model::file_entry::SortDir,
    ) {
        match loc {
            Location::Directory(path) => self.spawn_list_dir(tab_id, path, col, dir),
            Location::Archive { archive, inner } => {
                self.spawn_list_archive(tab_id, archive, inner, col, dir);
            }
            Location::Tag(tag) => {
                let op_id = self.state.next_op_id();
                let ts = self.state.tab_states.entry(tab_id).or_default();
                ts.load_state = atlas_model::tab::LoadState::Loading;
                ts.last_nav_op_id = op_id;
                let _ = self
                    .tag_db_tx
                    .send(atlas_core::fs::tag_db::TagDbCmd::QueryPathsForTag(tag));
            }
            Location::RecycleBin => {
                self.spawn_list_recycle_bin(tab_id, col, dir);
            }
            #[cfg(feature = "provider-host")]
            Location::Remote { id, path } => {
                self.spawn_list_remote(tab_id, id, path);
            }
        }
    }
}

fn entry_destination(current: Option<&Location>, path: PathBuf) -> Location {
    #[cfg(feature = "provider-host")]
    if let Some(Location::Remote { id, .. }) = current {
        return Location::Remote {
            id: id.clone(),
            path: path.to_string_lossy().into_owned(),
        };
    }
    if let Some(Location::Archive { archive, .. }) = current {
        return Location::Archive {
            archive: archive.clone(),
            inner: path,
        };
    }
    Location::Directory(path)
}

fn folder_left_behind(from: &Location, to: &Location) -> Option<PathBuf> {
    let child = from.fs_dir()?;
    (child.parent()? == to.fs_dir()?).then(|| child.to_path_buf())
}

#[cfg(test)]
mod folder_left_behind_tests {
    use super::*;

    #[test]
    fn selects_the_child_only_when_landing_in_its_parent() {
        let parent = std::env::temp_dir().join("atlas");
        let child = parent.join("docs");
        let dir = |p: &std::path::Path| Location::Directory(p.to_path_buf());

        assert_eq!(
            folder_left_behind(&dir(&child), &dir(&parent)),
            Some(child.clone())
        );
        // Back to an unrelated folder, or into a subfolder - nothing to select.
        assert_eq!(
            folder_left_behind(&dir(&child), &dir(&std::env::temp_dir())),
            None
        );
        assert_eq!(folder_left_behind(&dir(&parent), &dir(&child)), None);
        assert_eq!(
            folder_left_behind(&Location::RecycleBin, &dir(&parent)),
            None
        );
    }
}

#[cfg(all(test, feature = "provider-host"))]
mod cloud_navigation_tests {
    use super::*;

    #[test]
    fn entry_destinations_keep_source_account_even_for_absolute_looking_names() {
        let remote = Location::Remote {
            id: "drive-2".into(),
            path: "docs".into(),
        };
        let local = std::env::temp_dir().join("Downloads");
        assert_eq!(
            entry_destination(Some(&Location::Directory(local.clone())), local.clone()),
            Location::Directory(local)
        );
        assert_eq!(
            entry_destination(Some(&remote), "docs/sub".into()),
            Location::Remote {
                id: "drive-2".into(),
                path: "docs/sub".into()
            }
        );
        assert_eq!(
            entry_destination(
                Some(&Location::Remote {
                    id: "drive-1".into(),
                    path: "".into()
                }),
                "docs/sub".into()
            ),
            Location::Remote {
                id: "drive-1".into(),
                path: "docs/sub".into()
            }
        );
        assert_eq!(
            entry_destination(Some(&remote), r"C:\Users\example".into()),
            Location::Remote {
                id: "drive-2".into(),
                path: r"C:\Users\example".into()
            }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_tab_location, paste_destination};
    use atlas_model::location::Location;
    use atlas_model::pane::TabData;
    use atlas_model::settings::ViewMode;
    use atlas_model::tab::{MillerColumn, TabState};
    use std::path::PathBuf;

    fn tab(view: ViewMode) -> TabData {
        TabData::with_view(PathBuf::from("/root"), view, 192.0, true)
    }

    fn miller_state(columns: &[&str]) -> TabState {
        let mut state = TabState::default();
        state.miller.columns = columns
            .iter()
            .map(|dir| MillerColumn::new(Location::Directory(PathBuf::from(dir))))
            .collect();
        state.miller.focused = columns.len().saturating_sub(1);
        state
    }

    #[test]
    fn columns_view_pastes_into_deepest_open_column_not_root() {
        let tab = tab(ViewMode::Miller);
        let state = miller_state(&["/root", "/root/a", "/root/a/b"]);
        let location = effective_tab_location(&tab, Some(&state));
        assert_eq!(
            paste_destination(location),
            Some(PathBuf::from("/root/a/b"))
        );
    }

    #[test]
    fn columns_view_without_columns_falls_back_to_tab_location() {
        let tab = tab(ViewMode::Miller);
        let state = TabState::default();
        assert_eq!(
            paste_destination(effective_tab_location(&tab, Some(&state))),
            Some(PathBuf::from("/root"))
        );
        assert_eq!(
            paste_destination(effective_tab_location(&tab, None)),
            Some(PathBuf::from("/root"))
        );
    }

    #[test]
    fn other_views_ignore_stale_miller_columns() {
        let tab = tab(ViewMode::Details);
        let state = miller_state(&["/root", "/root/a"]);
        assert_eq!(
            paste_destination(effective_tab_location(&tab, Some(&state))),
            Some(PathBuf::from("/root"))
        );
    }

    #[test]
    fn archive_locations_have_no_paste_destination() {
        let archive = Location::Archive {
            archive: PathBuf::from("/root/a.zip"),
            inner: PathBuf::new(),
        };
        assert_eq!(paste_destination(&archive), None);
    }
}
