//! Icon cache / worker / diff render adapter methods.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::domain::app_diff::{AppDiff, SnapshotEntry};
use crate::domain::app_id::AppId;
use crate::domain::app_registry::{AppRecord, IconState};
use crate::domain::launcher_item::LauncherItem;
use crate::icon_cache::{CacheProbe, CachedIcon};
use crate::icons::normalize::DecodedIcon;
use crate::startup_timer::prefix;
use crate::workers::icon_worker::{IconReason, IconRequest};

use crate::app::state::{App, PendingIconLoad};

/// Maximum cold-cache icons blitted to the atlas during a single active scroll
/// frame so bursts of background extraction results cannot stall frame pacing.
pub(crate) const MAX_ICON_APPLIES_PER_SCROLL_FRAME: usize = 8;

fn dump_atlas_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("LAUNCHPAD_DUMP_ATLAS").is_some())
}

impl App {
    #[cfg(windows)]
    pub(crate) fn apply_catalog(&mut self, scan: crate::domain::app_catalog::CatalogScan) {
        for error in &scan.errors {
            eprintln!("app-catalog: incomplete scan: {error}");
        }
        let first_scan = !self.initial_snapshot_ready;
        let complete = scan.errors.is_empty()
            && scan.failed_sources.is_empty()
            && scan.failed_locators.is_empty();
        let mut aliases = self.catalog_aliases.clone();
        let mut layout = self.launcher_state.clone();
        let groups = aliases.groups(scan.candidates);
        let mut next = aliases.reconcile(groups, &mut layout);
        let old = self
            .snapshot
            .iter()
            .filter(|(id, _)| aliases.canonical(id) == **id)
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        self.catalog_presence
            .retain_observed(&old, &mut next, |id| {
                !self
                    .catalog_aliases
                    .source_of(id)
                    .is_some_and(|source| scan.failed_sources.contains(&source))
                    && !old
                        .get(id)
                        .is_some_and(|entry| scan.failed_locators.contains(&entry.link_path))
            });
        if first_scan {
            layout = crate::domain::initial_layout::prepare_catalog_layout(
                layout,
                &next,
                &self.settings,
                self.layout_initial_fresh
                    && !self.layout_session_changed
                    && self.layout_writable
                    && self.catalog_store_writable,
                complete,
                crate::domain::initial_layout::japanese_locale(sys_locale::get_locale().as_deref()),
                &crate::domain::initial_layout::catalog::Catalog::bundled(
                    std::env::var("SystemRoot").ok(),
                ),
            );
        }
        // Persist identity and placement in one transaction before changing the UI.
        if !self.qa_enabled()
            && self.catalog_store_writable
            && self.layout_writable
            && (aliases != self.catalog_aliases || layout != self.launcher_state)
        {
            if let Err(error) = self.cache.put_layout_and_aliases(&layout, &aliases) {
                eprintln!("app-catalog: could not commit identity migration: {error}");
                return;
            }
        }
        let layout_changed = layout != self.launcher_state;
        self.catalog_aliases = aliases;
        self.launcher_state = layout;
        if first_scan {
            self.layout_checkpoint = self.launcher_state.clone();
            self.initial_snapshot_ready = true;
            self.layout_initial_fresh = false;
            self.ingest_snapshot(next, true);
        } else {
            let diff = crate::domain::app_diff::diff_snapshots(&self.snapshot, &next);
            if !diff.is_empty() || layout_changed {
                self.apply_diff(diff);
            }
        }
        if std::mem::take(&mut self.settings_reset_pending) {
            self.reset_settings_and_layout();
        } else {
            self.persist_launcher_state();
        }
    }

    pub(crate) fn ensure_atlas_uploaded(&mut self) -> bool {
        let needed = self.registry.slot_count().max(1);
        let grew = self.atlas.ensure_capacity(needed);
        if grew {
            self.resync_registry_uvs();
        }
        let Some(r) = self.renderer.as_mut() else {
            return grew;
        };
        let (gw, gh) = (self.atlas.width(), self.atlas.height());
        let (cur_w, cur_h) = r.icon_atlas_size();

        if !self.atlas_uploaded || grew || (cur_w, cur_h) != (gw, gh) {
            // (Re)allocate + full upload.
            r.upload_icon_atlas(self.atlas.rgba(), gw, gh);
            self.atlas_uploaded = true;
            self.timer
                .mark(prefix::STARTUP, "atlas + GPU texture upload");
        }
        grew
    }

    /// Write one icon's RGBA pixels into the CPU atlas (and optionally push to
    /// the GPU) and update its registry UV + state, without rebuilding the
    /// render-model instance buffers or requesting a redraw.
    ///
    /// Separating pixel/registry ingestion from instance-buffer rebuild lets
    /// callers batch warm-cache startup and inbox bursts so full grid rebuilds
    /// happen at most once per batch/frame.
    pub(crate) fn apply_icon_to_atlas(
        &mut self,
        app_id: &AppId,
        image: DecodedIcon,
        hide_tile_fill: bool,
        from_cache: bool,
        upload_to_gpu: bool,
    ) -> bool {
        let Some(slot) = self.registry.get(app_id).map(|r| r.slot) else {
            return false;
        };
        // `write_icon` may grow the CPU atlas if the slot is beyond the current
        // capacity. A grow recomputes *every* slot's UV (the cell grid gains
        // columns), so any app whose UV we cached before the grow now points at
        // the wrong cell → overlapping icons. When that happens we must
        // re-sync every app's UV from the new atlas before redrawing.
        let prev_cpu_dims = (self.atlas.width(), self.atlas.height());
        let (gpu_w, gpu_h) = self
            .renderer
            .as_ref()
            .map(|r| r.icon_atlas_size())
            .unwrap_or((0, 0));
        let (x, y, this_uv) = self.atlas.write_icon(slot, &image);
        let cpu_grew = (self.atlas.width(), self.atlas.height()) != prev_cpu_dims;
        let gpu_dims_differ =
            (self.atlas.width(), self.atlas.height()) != (gpu_w, gpu_h) || gpu_w == 0;

        if upload_to_gpu {
            if cpu_grew || gpu_dims_differ {
                // Full re-upload at the new dimensions, then re-sync every app's
                // UV from the freshly-grown atlas so none sample a stale cell.
                if let Some(r) = self.renderer.as_mut() {
                    r.upload_icon_atlas(self.atlas.rgba(), self.atlas.width(), self.atlas.height());
                    self.atlas_uploaded = true;
                }
                if cpu_grew {
                    self.resync_registry_uvs();
                }
            } else if let Some(r) = self.renderer.as_ref() {
                // Same dimensions → cheap single-cell update.
                r.write_icon_cell(&image.rgba, x, y, image.w, image.h);
            }
        } else if cpu_grew {
            self.resync_registry_uvs();
        }
        // Optional diagnostic: dump the atlas after every icon apply so we can
        // inspect the final packed layout for overlapping cells. Enabled by
        // env var. We always overwrite the same file → final state wins.
        if dump_atlas_enabled() {
            crate::dump_atlas_png(&self.atlas);
        }

        let state = if from_cache {
            IconState::Cached
        } else {
            IconState::Loaded
        };
        // Use the post-grow UV (resync already updated the registry; for the
        // non-grow path this is just the UV write_icon returned).
        let new_uv = self.atlas.uv(slot).unwrap_or(this_uv);
        self.registry.update(app_id, |rec| {
            rec.uv = Some(new_uv);
            rec.icon_state = state;
            rec.hide_tile_fill = hide_tile_fill;
        });
        true
    }

    /// Apply one freshly-extracted (or cached) icon and mark grid instances
    /// dirty so the next frame boundary coalesces the rebuild and redraw.
    pub(crate) fn apply_icon(
        &mut self,
        app_id: &AppId,
        image: DecodedIcon,
        hide_tile_fill: bool,
        from_cache: bool,
    ) {
        if self.apply_icon_to_atlas(app_id, image, hide_tile_fill, from_cache, true) {
            self.mark_icon_instances_dirty();
        }
    }

    pub(crate) fn mark_icon_instances_dirty(&mut self) {
        self.icon_instances_dirty = true;
        self.request_icon_redraw();
    }

    pub(crate) fn request_icon_redraw(&mut self) {
        if !self.icon_redraw_requested {
            self.icon_redraw_requested = true;
            #[cfg(test)]
            {
                self.icon_redraw_request_count += 1;
            }
            self.request_redraw();
        }
    }

    pub(crate) fn is_main_scroller_animating(&self) -> bool {
        self.scroller.as_ref().is_some_and(|s| s.is_animating()) || self.profile_scroll.is_some()
    }

    /// Collect the `AppId`s (including folder preview children) currently on
    /// the active page and its immediate neighbors so scroll-budgeted icon
    /// ingestion prioritizes visible icons first.
    fn visible_window_app_ids(&self) -> HashSet<AppId> {
        let per_page = (self.layout.cols * self.layout.rows).max(1);
        let current = self.current_page();
        let start_page = current.saturating_sub(1);
        let end_page = current.saturating_add(1);
        let start_idx = start_page.saturating_mul(per_page);
        let end_idx = end_page.saturating_add(1).saturating_mul(per_page);

        let launcher_state = self.presentation_launcher_state();
        let mut ids = HashSet::new();
        let mut visible_idx = 0usize;
        for item in &launcher_state.items {
            match item {
                LauncherItem::App(id) => {
                    if !self.settings.shows_app(id) || self.registry.get(id).is_none() {
                        continue;
                    }
                    if visible_idx >= start_idx && visible_idx < end_idx {
                        ids.insert(id.clone());
                    }
                    visible_idx += 1;
                }
                LauncherItem::Folder(folder_id) => {
                    let Some(folder) = launcher_state.folders.get(folder_id) else {
                        continue;
                    };
                    if !folder.children.is_empty()
                        && folder
                            .children
                            .iter()
                            .all(|child| !self.settings.shows_app(child))
                    {
                        continue;
                    }
                    if visible_idx >= start_idx && visible_idx < end_idx {
                        for child in folder
                            .children
                            .iter()
                            .filter(|child| {
                                self.settings.shows_app(child) && !launcher_state.is_hidden(child)
                            })
                            .take(9)
                        {
                            ids.insert(child.clone());
                        }
                    }
                    visible_idx += 1;
                }
            }
            if visible_idx >= end_idx {
                break;
            }
        }
        ids
    }

    /// Drain queued cold-cache icon loads into the atlas and registry.
    ///
    /// When `is_scrolling` is true, caps per-frame atlas writes to
    /// [`MAX_ICON_APPLIES_PER_SCROLL_FRAME`] and prioritizes apps visible on
    /// the current/adjacent pages so scroll frame pacing remains steady.
    pub(crate) fn flush_pending_icon_loads(&mut self, is_scrolling: bool) -> usize {
        if self.pending_icon_loads.is_empty() {
            return 0;
        }
        let budget = if is_scrolling {
            MAX_ICON_APPLIES_PER_SCROLL_FRAME
        } else {
            self.pending_icon_loads.len()
        };
        let to_apply: Vec<PendingIconLoad> =
            if !is_scrolling || self.pending_icon_loads.len() <= budget {
                self.pending_icon_loads.drain(..).collect()
            } else {
                let visible = self.visible_window_app_ids();
                let mut priority = Vec::with_capacity(budget);
                let mut deferred = std::collections::VecDeque::with_capacity(
                    self.pending_icon_loads.len().saturating_sub(budget),
                );
                while let Some(load) = self.pending_icon_loads.pop_front() {
                    if priority.len() < budget && visible.contains(&load.app_id) {
                        priority.push(load);
                    } else {
                        deferred.push_back(load);
                    }
                }
                while priority.len() < budget {
                    let Some(load) = deferred.pop_front() else {
                        break;
                    };
                    priority.push(load);
                }
                self.pending_icon_loads = deferred;
                priority
            };

        let mut applied = 0usize;
        for load in to_apply {
            if self.apply_icon_to_atlas(&load.app_id, load.image, load.hide_tile_fill, false, true)
            {
                applied += 1;
            }
        }
        if applied > 0 {
            self.icon_instances_dirty = true;
        }
        applied
    }

    /// After an atlas grow, rewrite every app's cached UV from the new atlas
    /// layout. Without this, apps loaded before the grow keep stale UVs and
    /// sample the wrong cell, producing overlapping/garbled icons.
    pub(crate) fn resync_registry_uvs(&mut self) {
        // Collect (id, slot) first to avoid borrowing self.registry twice.
        let entries: Vec<(AppId, u32)> = self
            .registry
            .apps()
            .iter()
            .map(|r| (r.app_id.clone(), r.slot))
            .collect();
        for (id, slot) in entries {
            if let Some(uv) = self.atlas.uv(slot) {
                self.registry.update(&id, |rec| {
                    rec.uv = Some(uv);
                });
            }
        }
    }

    /// Rebuild the grid instance buffers after an icon or its category changes.
    /// FullBleed classification affects both the icon UV and the backing-tile
    /// visibility, so refreshing only the icon buffer would leave a stale fill.
    pub(crate) fn rebuild_icon_instances(&mut self) {
        #[cfg(test)]
        {
            self.icon_rebuild_count += 1;
        }
        self.refresh_spring_instances();
    }

    /// Mark an app's icon as failed (placeholder stays), logging the error.
    pub(crate) fn fail_icon(&mut self, app_id: &AppId, error: String) {
        eprintln!("icon-worker: failed app_id={app_id}: {error}");
        self.registry.update(app_id, |rec| {
            rec.icon_state = IconState::Failed;
        });
    }

    /// Manually reset the icon cache + re-extract every icon live (R key).
    ///
    /// Wipes the on-disk SQLite cache, clears every atlas cell back to
    /// transparent, resets each app's icon state to `Missing`, then re-queues
    /// the whole app set against the worker — so the visible page refills
    /// progressively without restarting the launcher. The current snapshot
    /// (names/targets/modification times) is reused, so no Start Menu rescan is needed.
    pub(crate) fn reset_icons(&mut self) {
        eprintln!("icon-cache: manual reset requested — clearing cache + re-extracting");
        self.pending_icon_loads.clear();
        self.icon_instances_dirty = false;

        // (1) Wipe the on-disk cache so the next probe is always a miss.
        match self.cache.clear_all() {
            Ok(n) => eprintln!("icon-cache: cleared {n} cached rows"),
            Err(e) => eprintln!("icon-cache: clear_all failed: {e}"),
        }

        // (2) Clear every atlas slot and push the blanked atlas to the GPU so
        // stale icons vanish immediately.
        let max_slot = self.registry.max_slot();
        for slot in 0..=max_slot {
            self.atlas.clear_slot(slot);
        }
        if let Some(r) = self.renderer.as_mut() {
            r.upload_icon_atlas(self.atlas.rgba(), self.atlas.width(), self.atlas.height());
        }

        // (3) Reset every app's icon state + drop its UV so placeholders show.
        let ids: Vec<AppId> = self
            .registry
            .apps()
            .iter()
            .map(|r| r.app_id.clone())
            .collect();
        for id in &ids {
            self.registry.update(id, |rec| {
                rec.uv = None;
                rec.icon_state = IconState::Missing;
                rec.hide_tile_fill = false;
            });
        }
        self.rebuild_icon_instances();
        self.request_redraw();

        // (4) Re-queue extraction requests in display order (first page first)
        // using the cached snapshot, so the worker re-extracts everything.
        if let Some(handle) = self._worker.as_ref() {
            let mut queued = 0usize;
            for id in &ids {
                let Some(entry) = self.snapshot.get(id) else {
                    continue;
                };
                self.registry.update(id, |rec| {
                    rec.icon_state = IconState::Loading;
                });
                let req = IconRequest {
                    app_id: id.clone(),
                    name: entry.name.clone(),
                    link_path: PathBuf::from(&entry.link_path),
                    source_modified_at: entry.source_modified_at,
                    target_path: entry.target_path.clone(),
                    target_modified_at: entry.target_modified_at,
                    icon_location: entry.icon_location.clone(),
                    icon_index: entry.icon_index,
                    provider_icon: entry.provider_icon.clone(),
                    reason: IconReason::Fresh,
                };
                if handle.requests.send(req).is_err() {
                    eprintln!("icon-worker: request channel closed during reset");
                    break;
                }
                queued += 1;
            }
            eprintln!("icon-cache: re-queued {queued} icons for extraction");
        }
    }

    /// Populate the registry from a snapshot, applying cached icons where
    /// valid and queueing extraction requests for the rest. Called on the
    /// initial scan and on each refresh diff.
    pub(crate) fn ingest_snapshot(
        &mut self,
        new_snapshot: BTreeMap<AppId, SnapshotEntry>,
        is_initial: bool,
    ) {
        if is_initial {
            self.timer
                .mark_with(prefix::STARTUP, "app list enumeration", || {
                    format!("({} apps)", new_snapshot.len())
                });
        }
        self.snapshot = new_snapshot.clone();

        let mut requests: Vec<IconRequest> = Vec::new();
        let mut cached_applied = 0usize;

        // Insert every app from the snapshot and refresh metadata for records
        // preloaded from the persistent icon cache.
        for (id, entry) in &new_snapshot {
            let previous_name = self.registry.get(id).map(|record| record.name.clone());
            if previous_name.is_none() {
                let slot = self.registry.alloc_slot();
                let rec = AppRecord {
                    app_id: id.clone(),
                    name: entry.name.clone(),
                    link_path: PathBuf::from(&entry.link_path),
                    resolved_target: PathBuf::from(&entry.target_path),
                    slot,
                    icon_state: IconState::Missing,
                    uv: None,
                    hide_tile_fill: false,
                    version: entry.version.clone(),
                    publisher: entry.publisher.clone(),
                    identifier: entry.identifier.clone(),
                };
                self.registry.insert(rec);
            } else {
                self.registry.update(id, |record| {
                    record.name = entry.name.clone();
                    record.link_path = PathBuf::from(&entry.link_path);
                    record.resolved_target = PathBuf::from(&entry.target_path);
                    record.version = entry.version.clone();
                    record.publisher = entry.publisher.clone();
                    record.identifier = entry.identifier.clone();
                });
                if previous_name.as_deref() != Some(entry.name.as_str()) {
                    if let Err(error) = self.cache.update_display_name(id, &entry.name) {
                        eprintln!("icon-cache: display name update failed for {id}: {error}");
                    }
                }
            }
        }

        // Display order = sorted by display name (matches the registry's sort).
        // Process in this order so cache hits for the FIRST PAGE land first —
        // the user sees the visible page's icons populate before off-screen
        // pages. This is the cache-read prioritization: we don't load all icons
        // at once in arbitrary map order; the visible page wins.
        let per_page = self.layout.cols * self.layout.rows;
        let mut display_order: Vec<&AppId> = new_snapshot.keys().collect();
        display_order.sort_by(|a, b| {
            let na = new_snapshot[*a].name.to_lowercase();
            let nb = new_snapshot[*b].name.to_lowercase();
            na.cmp(&nb)
        });

        // Pre-size the CPU atlas once for all discovered slots before writing
        // cached icons so warm-cache startup never triggers repeated mid-loop
        // atlas reallocations or per-icon GPU uploads. When the atlas has not
        // yet been uploaded at these dimensions, `relayout()` ->
        // `ensure_atlas_uploaded()` below performs a single full GPU upload.
        let needed = self.registry.slot_count().max(1);
        let atlas_grew = self.atlas.ensure_capacity(needed);
        if atlas_grew {
            self.resync_registry_uvs();
        }
        let defer_gpu_upload = !self.atlas_uploaded
            || atlas_grew
            || self
                .renderer
                .as_ref()
                .is_some_and(|r| r.icon_atlas_size() != (self.atlas.width(), self.atlas.height()));

        // Pass 1: apply cached icons for the first page first.
        for id in display_order.iter().take(per_page) {
            cached_applied +=
                self.apply_cache_if_available(id, &new_snapshot[id], !defer_gpu_upload);
        }
        // Pass 2: apply cached icons for the remaining pages.
        for id in display_order.iter().skip(per_page) {
            cached_applied +=
                self.apply_cache_if_available(id, &new_snapshot[id], !defer_gpu_upload);
        }

        // Pass 3: queue extraction requests in display order (first-page misses
        // are extracted before off-screen misses, so the visible page fills in
        // first).
        for id in display_order {
            let entry = &new_snapshot[id];
            let already_loading = matches!(
                self.registry.get(id).map(|r| r.icon_state),
                Some(IconState::Loading | IconState::Loaded | IconState::Cached)
            );
            if already_loading {
                continue;
            }
            self.registry.update(id, |rec| {
                rec.icon_state = IconState::Loading;
            });
            requests.push(IconRequest {
                app_id: id.clone(),
                name: entry.name.clone(),
                link_path: PathBuf::from(&entry.link_path),
                source_modified_at: entry.source_modified_at,
                target_path: entry.target_path.clone(),
                target_modified_at: entry.target_modified_at,
                icon_location: entry.icon_location.clone(),
                icon_index: entry.icon_index,
                provider_icon: entry.provider_icon.clone(),
                reason: if is_initial {
                    IconReason::Fresh
                } else {
                    IconReason::Updated
                },
            });
        }

        if cached_applied > 0 {
            self.timer
                .mark_with(prefix::ICON_CACHE, "cached icon apply", || {
                    format!("({cached_applied} icons)")
                });
        }

        // Integrate newly discovered apps into the user-owned launcher layout so
        // the grid reflects the current app set without disturbing the user's
        // arrangement (new apps land at the tail in display-name order).
        self.sync_launcher_layout_with_registry();

        // Relayout once so new tiles + cached icons show up immediately.
        self.relayout();
        if is_initial {
            self.timer.mark(prefix::STARTUP, "initial grid interactive");
        }
        self.request_redraw();

        // Dispatch extraction requests to the worker (first page already
        // first, thanks to the display-order sort above).
        if !requests.is_empty() {
            self.timer
                .mark_with(prefix::ICON_WORKER, "queue extraction", || {
                    format!("({} icons)", requests.len())
                });
            if let Some(handle) = self._worker.as_ref() {
                for req in requests {
                    if handle.requests.send(req).is_err() {
                        eprintln!("icon-worker: request channel closed");
                        break;
                    }
                }
            }
        }
    }

    /// Apply a cached icon for `id` if the cache holds a valid entry and the
    /// app isn't already loaded. Returns 1 if applied, 0 otherwise.
    /// Does not rebuild grid instances; callers relayout once after the batch.
    pub(crate) fn apply_cache_if_available(
        &mut self,
        id: &AppId,
        entry: &SnapshotEntry,
        upload_to_gpu: bool,
    ) -> usize {
        let probe = CacheProbe {
            app_id: id,
            source_modified_at: entry.source_modified_at,
            target_path: &entry.target_path,
            target_modified_at: entry.target_modified_at,
            icon_location: &entry.icon_location,
            icon_index: entry.icon_index,
            provider_icon: entry.provider_icon.as_ref(),
        };
        let rec_state = self.registry.get(id).map(|r| r.icon_state);
        if matches!(rec_state, Some(IconState::Loaded | IconState::Cached)) {
            return 0;
        }
        match self.cache.get_if_valid(&probe) {
            Ok(Some(cached)) => {
                if cached.display_name != entry.name {
                    if let Err(error) = self.cache.update_display_name(id, &entry.name) {
                        eprintln!("icon-cache: display name update failed for {id}: {error}");
                    }
                }
                self.apply_cached_icon_batch(id, cached, upload_to_gpu);
                1
            }
            _ => 0,
        }
    }

    /// Apply a cache-served icon during a batch ingest/diff without triggering
    /// per-icon grid rebuilds or redraw requests.
    pub(crate) fn apply_cached_icon_batch(
        &mut self,
        app_id: &AppId,
        cached: CachedIcon,
        upload_to_gpu: bool,
    ) {
        let hide_tile_fill = cached.category == crate::icons::IconCategory::FullBleed;
        self.apply_icon_to_atlas(app_id, cached.image, hide_tile_fill, true, upload_to_gpu);
    }

    /// Apply a refresh diff: add new apps, update changed ones (re-extracting
    /// icons whose cache key moved), and remove gone apps.
    pub(crate) fn apply_diff(&mut self, diff: AppDiff) {
        let layout_changed = !diff.added.is_empty()
            || !diff.removed.is_empty()
            || diff.updated.iter().any(|e| {
                self.snapshot.get(&e.app_id).is_none_or(|old| {
                    old.name != e.name
                        || old.link_path != e.link_path
                        || old.target_path != e.target_path
                        || old.launch_arguments != e.launch_arguments
                })
            });
        if layout_changed {
            self.launcher_state.layout_changed();
        }
        self.timer
            .mark_with(prefix::APP_REFRESH, "app list refresh", || {
                format!(
                    "(added={} updated={} removed={})",
                    diff.added.len(),
                    diff.updated.len(),
                    diff.removed.len()
                )
            });

        // Removals: clear all CPU slots first and upload the atlas at most once
        // after the batch (or piggyback on the full upload if the atlas grows).
        let mut removed_any_slot = false;
        for id in &diff.removed {
            let slot = self.registry.get(id).map(|r| r.slot);
            self.registry.remove(id);
            if let Some(s) = slot {
                self.atlas.clear_slot(s);
                removed_any_slot = true;
            }
            let _ = self.cache.forget(id);
            self.snapshot.remove(id);
        }

        // Merge the added/updated entries into a mini-snapshot so we can reuse
        // the cache-probe + extract logic. We rebuild against the *current*
        // snapshot so probes reflect the latest fields.
        for entry in diff.added.iter().chain(diff.updated.iter()) {
            self.snapshot.insert(entry.app_id.clone(), entry.clone());
        }
        // Re-probe only the changed ids.
        let changed_ids: Vec<AppId> = diff
            .added
            .iter()
            .chain(diff.updated.iter())
            .map(|e| e.app_id.clone())
            .collect();

        // Ensure new apps exist in the registry with a slot.
        for entry in diff.added.iter().chain(diff.updated.iter()) {
            if self.registry.get(&entry.app_id).is_none() {
                let slot = self.registry.alloc_slot();
                self.registry.insert(AppRecord {
                    app_id: entry.app_id.clone(),
                    name: entry.name.clone(),
                    link_path: PathBuf::from(&entry.link_path),
                    resolved_target: PathBuf::from(&entry.target_path),
                    slot,
                    icon_state: IconState::Missing,
                    uv: None,
                    hide_tile_fill: false,
                    version: entry.version.clone(),
                    publisher: entry.publisher.clone(),
                    identifier: entry.identifier.clone(),
                });
            } else {
                // Existing app: update mutable fields.
                self.registry.update(&entry.app_id, |rec| {
                    rec.name = entry.name.clone();
                    rec.link_path = PathBuf::from(&entry.link_path);
                    rec.resolved_target = PathBuf::from(&entry.target_path);
                    rec.version = entry.version.clone();
                    rec.publisher = entry.publisher.clone();
                    rec.identifier = entry.identifier.clone();
                });
            }
        }

        // Pre-size atlas once for newly added apps before applying cached icons.
        let needed = self.registry.slot_count().max(1);
        let atlas_grew = self.atlas.ensure_capacity(needed);
        if atlas_grew {
            self.resync_registry_uvs();
        }
        let defer_gpu_upload = removed_any_slot
            || !self.atlas_uploaded
            || atlas_grew
            || self
                .renderer
                .as_ref()
                .is_some_and(|r| r.icon_atlas_size() != (self.atlas.width(), self.atlas.height()));

        // Re-extract (or serve from cache) the changed icons.
        let mut requests = Vec::new();
        for id in &changed_ids {
            let Some(entry) = self.snapshot.get(id) else {
                continue;
            };
            let probe = CacheProbe {
                app_id: id,
                source_modified_at: entry.source_modified_at,
                target_path: &entry.target_path,
                target_modified_at: entry.target_modified_at,
                icon_location: &entry.icon_location,
                icon_index: entry.icon_index,
                provider_icon: entry.provider_icon.as_ref(),
            };
            match self.cache.get_if_valid(&probe) {
                Ok(Some(cached)) => {
                    if cached.display_name != entry.name {
                        if let Err(error) = self.cache.update_display_name(id, &entry.name) {
                            eprintln!("icon-cache: display name update failed for {id}: {error}");
                        }
                    }
                    self.apply_cached_icon_batch(id, cached, !defer_gpu_upload);
                }
                _ => {
                    self.registry.update(id, |rec| {
                        rec.icon_state = IconState::Loading;
                    });
                    requests.push(IconRequest {
                        app_id: id.clone(),
                        name: entry.name.clone(),
                        link_path: PathBuf::from(&entry.link_path),
                        source_modified_at: entry.source_modified_at,
                        target_path: entry.target_path.clone(),
                        target_modified_at: entry.target_modified_at,
                        icon_location: entry.icon_location.clone(),
                        icon_index: entry.icon_index,
                        provider_icon: entry.provider_icon.clone(),
                        reason: IconReason::Updated,
                    });
                }
            }
        }
        if removed_any_slot && !atlas_grew && self.atlas_uploaded {
            // Cleared cells keep the same atlas dimensions, so push one full
            // atlas upload to clear them on the GPU before relayout.
            if let Some(r) = self.renderer.as_mut() {
                r.upload_icon_atlas(self.atlas.rgba(), self.atlas.width(), self.atlas.height());
            }
        }

        self.sync_launcher_layout_with_registry();
        if layout_changed {
            self.persist_launcher_state();
        }
        self.relayout();
        self.request_redraw();

        if let Some(handle) = self._worker.as_ref() {
            for req in requests {
                let _ = handle.requests.send(req);
            }
        }

        // GC cache rows we no longer reference.
        let present: Vec<AppId> = self.snapshot.keys().cloned().collect();
        if let Err(e) = self.cache.retain_and_touch(&present) {
            eprintln!("icon-cache: retain_and_touch failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::WorkerMessage;
    use crate::icon_cache::{self, CachedIcon, IconCache};
    use crate::icons::normalize::TARGET;
    use crate::icons::IconCategory;
    use crate::scroll::{Phase, Scroller};
    use crate::ui_model::render_model::IconSource;
    use crate::workers::icon_worker::IconResult;
    use std::sync::Arc;

    fn solid_icon(rgba_pixel: [u8; 4]) -> DecodedIcon {
        let mut rgba = Vec::with_capacity((TARGET * TARGET * 4) as usize);
        for _ in 0..(TARGET * TARGET) {
            rgba.extend_from_slice(&rgba_pixel);
        }
        DecodedIcon {
            w: TARGET,
            h: TARGET,
            rgba,
        }
    }

    fn snapshot_entry(index: usize) -> (AppId, SnapshotEntry) {
        let id = AppId::from_normalized(format!("app-{index:03}"));
        let entry = SnapshotEntry {
            app_id: id.clone(),
            name: format!("App {index:03}"),
            link_path: format!("/Applications/App{index:03}.app"),
            source_modified_at: 1_000,
            target_path: format!("/Applications/App{index:03}.app"),
            target_modified_at: 1_000,
            icon_location: String::new(),
            icon_index: 0,
            provider_icon: None,
            version: String::new(),
            publisher: String::new(),
            identifier: String::new(),
            launch_arguments: None,
        };
        (id, entry)
    }

    #[test]
    fn warm_cache_ingest_batches_without_per_icon_rebuilds() {
        let cache = Arc::new(IconCache::open_in_memory().expect("in-memory cache"));
        let mut snapshot = BTreeMap::new();
        for i in 0..80 {
            let (id, entry) = snapshot_entry(i);
            cache
                .put(&CachedIcon {
                    app_id: id.clone(),
                    link_path: entry.link_path.clone(),
                    display_name: entry.name.clone(),
                    source_modified_at: entry.source_modified_at,
                    target_path: entry.target_path.clone(),
                    target_modified_at: entry.target_modified_at,
                    icon_location: entry.icon_location.clone(),
                    icon_index: entry.icon_index,
                    provider_icon: None,
                    image: solid_icon([200, 100, 50, 255]),
                    extracted_at_version: icon_cache::EXTRACTION_VERSION,
                    category: IconCategory::FullBleed,
                    scale: 1.0,
                })
                .expect("seed cache");
            snapshot.insert(id, entry);
        }

        let mut app = App::new_headless_for_test(cache);
        app.ingest_snapshot(snapshot, true);

        // Pre-sized atlas + batched warm-cache ingestion must NOT run
        // rebuild_icon_instances() once per cached icon (previously O(N^2)).
        assert_eq!(app.icon_rebuild_count, 0);
        assert_eq!(app.icon_redraw_request_count, 0);
        assert!(app.atlas.capacity() >= 80);
        let icons = app.render_model.icons.as_ref().expect("icons built");
        assert_eq!(icons.len(), 80);
        assert!(icons
            .iter()
            .all(|icon| matches!(icon.source, IconSource::AtlasUv(_))));
    }

    #[test]
    fn cold_inbox_batch_and_multiple_wakeups_coalesce_to_single_rebuild_and_redraw() {
        let cache = Arc::new(IconCache::open_in_memory().expect("in-memory cache"));
        let mut snapshot = BTreeMap::new();
        let mut ids = Vec::new();
        for i in 0..40 {
            let (id, entry) = snapshot_entry(i);
            ids.push(id.clone());
            snapshot.insert(id, entry);
        }

        let mut app = App::new_headless_for_test(cache);
        app.ingest_snapshot(snapshot, true);
        // Put the first two apps inside a folder so we also verify folder
        // preview UVs update after a coalesced rebuild.
        assert!(app
            .launcher_state
            .create_folder_from_apps(&ids[0], &ids[1], "Tools")
            .is_some());
        app.relayout();
        app.icon_rebuild_count = 0;
        app.icon_redraw_request_count = 0;

        // Wave 1: 20 icons arrive in a single inbox drain.
        {
            let mut inbox = app.inbox.lock().unwrap();
            for id in &ids[..20] {
                inbox.push(WorkerMessage::Icon(IconResult::Loaded {
                    app_id: id.clone(),
                    image: solid_icon([10, 200, 30, 255]),
                    hide_tile_fill: false,
                }));
            }
        }
        app.drain_inbox();
        assert_eq!(app.icon_rebuild_count, 0);
        assert_eq!(app.icon_redraw_request_count, 1);
        assert!(app.icon_instances_dirty);

        // Wave 2: 10 more icons arrive via separate wakeups BEFORE the next
        // frame boundary. Redraw requests must coalesce to 1 and no full
        // rebuild should have fired yet.
        for id in &ids[20..30] {
            app.inbox
                .lock()
                .unwrap()
                .push(WorkerMessage::Icon(IconResult::Loaded {
                    app_id: id.clone(),
                    image: solid_icon([30, 100, 220, 255]),
                    hide_tile_fill: true,
                }));
            app.drain_inbox();
        }
        assert_eq!(app.icon_rebuild_count, 0);
        assert_eq!(app.icon_redraw_request_count, 1);

        // Frame boundary flush: exactly 1 rebuild updates every app + folder preview.
        app.icon_redraw_requested = false;
        if app.icon_instances_dirty {
            app.rebuild_icon_instances();
        }
        assert_eq!(app.icon_rebuild_count, 1);
        assert!(!app.icon_instances_dirty);

        let icons = app.render_model.icons.as_ref().expect("icons built");
        let uv_count = icons
            .iter()
            .filter(|icon| matches!(icon.source, IconSource::AtlasUv(_)))
            .count();
        // 28 top-level apps + 2 folder preview miniatures = 30 loaded icons.
        assert_eq!(uv_count, 30);
    }

    #[test]
    fn active_scroll_budgets_icon_loads_and_prioritizes_visible_page() {
        let cache = Arc::new(IconCache::open_in_memory().expect("in-memory cache"));
        let mut snapshot = BTreeMap::new();
        let mut ids = Vec::new();
        for i in 0..80 {
            let (id, entry) = snapshot_entry(i);
            ids.push(id.clone());
            snapshot.insert(id, entry);
        }

        let mut app = App::new_headless_for_test(cache);
        app.ingest_snapshot(snapshot, true);
        let bounds = app.layout.bounds(1280.0);
        let mut scroller = Scroller::new(bounds);
        scroller.phase = Phase::Settling;
        app.scroller = Some(scroller);
        app.icon_rebuild_count = 0;

        // Queue off-screen page-2 apps FIRST, then page-0 visible apps LAST.
        {
            let mut inbox = app.inbox.lock().unwrap();
            for id in ids.iter().skip(70).take(10) {
                inbox.push(WorkerMessage::Icon(IconResult::Loaded {
                    app_id: id.clone(),
                    image: solid_icon([10, 20, 30, 255]),
                    hide_tile_fill: false,
                }));
            }
            for id in ids.iter().take(4) {
                inbox.push(WorkerMessage::Icon(IconResult::Loaded {
                    app_id: id.clone(),
                    image: solid_icon([200, 210, 220, 255]),
                    hide_tile_fill: false,
                }));
            }
        }
        app.drain_inbox();
        // While scrolling, drain_inbox queues without stalling mid-event.
        assert_eq!(app.pending_icon_loads.len(), 14);
        assert_eq!(app.icon_rebuild_count, 0);

        // One scroll frame applies at most MAX_ICON_APPLIES_PER_SCROLL_FRAME,
        // prioritizing the 4 visible page-0 apps ahead of the off-screen tail.
        let applied = app.flush_pending_icon_loads(true);
        assert_eq!(applied, MAX_ICON_APPLIES_PER_SCROLL_FRAME);
        assert_eq!(
            app.pending_icon_loads.len(),
            14 - MAX_ICON_APPLIES_PER_SCROLL_FRAME
        );
        for id in ids.iter().take(4) {
            assert_eq!(
                app.registry.get(id).map(|r| r.icon_state),
                Some(IconState::Loaded),
                "visible page icon {id} must be prioritized during active scroll"
            );
        }

        // Once scrolling settles, the remaining pending icons flush completely.
        let rest = app.flush_pending_icon_loads(false);
        assert_eq!(rest, 14 - MAX_ICON_APPLIES_PER_SCROLL_FRAME);
        assert!(app.pending_icon_loads.is_empty());
    }

    #[test]
    #[ignore = "explicit headless release CPU benchmark"]
    fn benchmark_icon_ingestion_warm_and_cold() {
        const APP_COUNT: usize = 150;
        let cache = Arc::new(IconCache::open_in_memory().expect("in-memory cache"));
        let mut warm_snapshot = BTreeMap::new();
        let mut ids = Vec::with_capacity(APP_COUNT);
        for i in 0..APP_COUNT {
            let (id, entry) = snapshot_entry(i);
            cache
                .put(&CachedIcon {
                    app_id: id.clone(),
                    link_path: entry.link_path.clone(),
                    display_name: entry.name.clone(),
                    source_modified_at: entry.source_modified_at,
                    target_path: entry.target_path.clone(),
                    target_modified_at: entry.target_modified_at,
                    icon_location: entry.icon_location.clone(),
                    icon_index: entry.icon_index,
                    provider_icon: None,
                    image: solid_icon([180, 90, 40, 255]),
                    extracted_at_version: icon_cache::EXTRACTION_VERSION,
                    category: IconCategory::FullBleed,
                    scale: 1.0,
                })
                .expect("seed cache");
            ids.push(id.clone());
            warm_snapshot.insert(id, entry);
        }

        let mut warm_app = App::new_headless_for_test(Arc::clone(&cache));
        let t0 = std::time::Instant::now();
        warm_app.ingest_snapshot(warm_snapshot.clone(), true);
        let warm_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "warm_cache ingest_snapshot ({APP_COUNT} apps): {warm_ms:.3}ms rebuilds={} redraws={}",
            warm_app.icon_rebuild_count, warm_app.icon_redraw_request_count
        );

        let cold_cache = Arc::new(IconCache::open_in_memory().expect("in-memory cold cache"));
        let mut cold_app = App::new_headless_for_test(cold_cache);
        cold_app.ingest_snapshot(warm_snapshot, true);
        cold_app.icon_rebuild_count = 0;
        cold_app.icon_redraw_request_count = 0;

        let t1 = std::time::Instant::now();
        {
            let mut inbox = cold_app.inbox.lock().unwrap();
            for id in &ids {
                inbox.push(WorkerMessage::Icon(IconResult::Loaded {
                    app_id: id.clone(),
                    image: solid_icon([40, 160, 220, 255]),
                    hide_tile_fill: false,
                }));
            }
        }
        cold_app.drain_inbox();
        if cold_app.icon_instances_dirty {
            cold_app.rebuild_icon_instances();
        }
        let cold_batch_ms = t1.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "cold_cache drain_inbox+flush ({APP_COUNT} icons): {cold_batch_ms:.3}ms rebuilds={} redraws={}",
            cold_app.icon_rebuild_count, cold_app.icon_redraw_request_count
        );
    }
}
