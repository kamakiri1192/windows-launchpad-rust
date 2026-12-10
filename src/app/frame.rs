//! Per-frame tick and redraw orchestration.
//!
//! [`App::tick_frame`] is the body of the historical
//! `WindowEvent::RedrawRequested` handler: it advances the scroller, edit-mode
//! wiggle, tile springs, page indicator, bottom-control and settings-panel
//! animations, uploads the control/gear/settings geometry, syncs the OS IME,
//! and submits the render. It is extracted verbatim so the handler module can
//! stay a thin dispatcher.
//!
//! Behavior preservation: the ordering of every step (scroller tick →
//! autoscroll → live reorder → wiggle → springs → page indicator → control
//! tick → control/gear/settings upload → IME sync → render → animation-gated
//! redraw) is unchanged.

use std::time::Instant;

use crate::renderer::DrawArgs;
use crate::scroll::Phase;
use crate::startup_timer::prefix;

use super::state::App;

impl App {
    /// Advance one frame and submit the render. Returns early if the scroller
    /// is not yet initialized (mirrors the historical early `return`).
    /// Drop every cache that stores glyph quads or UV-carrying glyph views.
    ///
    /// When the glyph atlas grows, every previously built quad's normalized
    /// UVs are stale: the denominators changed and the old cells now hold
    /// different glyphs, so a cached "検索" placeholder would render as
    /// whatever moved into those cells. The retained grid lane is rebuilt by
    /// `relayout()`; these per-feature caches must be dropped for the same
    /// reason.
    pub(crate) fn invalidate_text_quads_caches(&mut self) {
        self.control_text_cache = None;
        self.context_menu_layout_cache = None;
        self.settings_render_cache = None;
    }

    pub(crate) fn tick_frame(&mut self) {
        // A redraw queued before hide (or by hide's relayout) can still arrive
        // before AppKit reports Occluded. Do not render the cancelled, settled
        // presentation into that hidden resident window or unmask its old scene.
        // Headless QA intentionally drives logically hidden scenarios itself.
        if !self.visible && !self.qa_enabled() {
            return;
        }
        self.icon_redraw_requested = false;
        let now = Instant::now();
        let vp = self.viewport_phys();

        // Profiling: begin frame.
        self.profiler.begin_frame();

        // Tick the continuous settings scroller (Phase 3 pixel-level scroll).
        let scroller_tick_start = Instant::now();
        self.settings_scroll.tick(now);
        self.profiler
            .record_scroller_tick(scroller_tick_start.elapsed());

        let profile_scroll_position = self.profile_scroll.as_ref().and_then(|profile| {
            profile.position(
                now,
                self.layout.page_width(vp.0.max(1) as f32),
                self.layout.page_count,
            )
        });
        let scroll_x;
        if let Some(s) = self.scroller.as_mut() {
            s.tick(now);
            if let Some(position) = profile_scroll_position {
                s.position = position;
                s.velocity = 0.0;
                s.phase = Phase::Idle;
            }
            scroll_x = s.position;
        } else {
            return;
        }
        let scroller_animating = self
            .scroller
            .as_ref()
            .map(|s| s.is_animating())
            .unwrap_or(false);

        // Apply queued cold-cache icons once per frame, capping work and
        // prioritizing visible pages while scrolling (#204).
        let scrolling_for_icons = scroller_animating || self.profile_scroll.is_some();
        self.flush_pending_icon_loads(scrolling_for_icons);

        // If the glyph atlas grew during the previous frame's label/layout
        // work, the retained grid label quads still reference the old UV
        // denominators. Rebuild them once now (and re-upload) so no stale
        // quads reach the GPU this frame. Every other text lane is
        // regenerated below with the current atlas size, so they are fine.
        // (Growth triggered *this* frame by a transient adapter is caught by
        // the second `take_atlas_grew` check after the adapters run.)
        if let Some(text) = self.text.as_mut() {
            if text.take_atlas_grew() {
                self.relayout();
                self.invalidate_text_quads_caches();
            }
        }
        let folder_scroller_animating = if let Some(scroller) = self.folder_scroller.as_mut() {
            scroller.tick(now);
            scroller.is_animating()
        } else {
            false
        };
        if self.folder_scroller.is_some() {
            self.update_folder_page_from_scroll();
        }
        let auto_scroll_started = self.maybe_autoscroll_edit_drag();
        // Resolve the stable hover identity before any live reorder. Moving
        // the dragged item into the target cell first would make the next hit
        // resolve to the dragged item itself and continuously reset the
        // app-on-app / app-on-folder hover timer.
        let hover_candidate = self.folder_hover_candidate_at_pointer();
        let hover_ready =
            self.folders.hover.as_ref().is_some_and(|hover| {
                hover_candidate.as_ref() == Some(&hover.target) && hover.ready()
            });
        if self.editing
            && self.drag_item.is_some()
            && crate::features::folders::top_level_reorder_allowed(
                hover_candidate.as_ref(),
                hover_ready,
            )
        {
            self.live_reorder();
        }

        // Advance the wiggle animation phase while editing. dt is taken
        // from the redraw cadence (clamped like the control's).
        let wall_anim_dt = match self.last_redraw {
            Some(prev) => now.duration_since(prev).as_secs_f32().min(0.1),
            None => 1.0 / 60.0,
        };
        let context_menu_anim_dt = self
            .qa_runner
            .as_mut()
            .map(|runner| runner.animation_dt())
            .unwrap_or(wall_anim_dt);
        // The QA runner reads back each GPU frame, so wall time can be much
        // larger than the scenario step. Keep tile springs on the same clock
        // as the menu to avoid invalid anchors during search transitions.
        let anim_dt = context_menu_anim_dt;
        // Metal cannot acquire a drawable while the native window is hidden.
        // Keep the reveal at alpha=0 until its first real drawable is ready.
        #[cfg(target_os = "macos")]
        let waiting_for_surface = self
            .renderer
            .as_ref()
            .is_some_and(|r| r.native_reveal_pending());
        #[cfg(not(target_os = "macos"))]
        let waiting_for_surface = false;
        let launch_animating = self.launch_presentation.tick(if waiting_for_surface {
            0.0
        } else {
            context_menu_anim_dt
        });
        if self.editing {
            self.wiggle_phase += anim_dt;
        }
        let folder_child_page_started = self.tick_folder_child_page_hover(anim_dt);
        let candidate_folder = hover_candidate.as_ref().and_then(|item| match item {
            crate::domain::launcher_item::LauncherItem::Folder(id) => Some(id.clone()),
            crate::domain::launcher_item::LauncherItem::App(_) => None,
        });
        if self.folders.hover_opened.is_some()
            && self.folders.hover_opened.as_ref() != candidate_folder.as_ref()
        {
            self.folders.close();
        }
        let hover_changed = self.folders.update_hover(hover_candidate, anim_dt);
        if let (Some(folder_id), Some(hover)) = (candidate_folder, self.folders.hover.as_ref()) {
            if hover.ready() && self.folders.hover_opened.as_ref() != Some(&folder_id) {
                self.folders.open(folder_id.clone());
                self.folders.hover_opened = Some(folder_id);
            }
        }
        let folder_was_active = self.folders.is_active();
        let folder_animating = self.folders.tick(anim_dt);
        if folder_was_active && !self.folders.is_active() {
            self.folder_scroller = None;
            self.folder_scroll_pending_commit = false;
        }
        if folder_animating || hover_changed || (folder_was_active && !self.folders.is_active()) {
            self.relayout();
        }

        // Advance the context menu open/close animation. The menu shares the
        // Modal glass lane with the folder/settings panels, so only one is
        // ever active.
        let context_menu_was_active = self.context_menu.is_active();
        let context_menu_phase_before = self.context_menu.phase;
        let context_menu_animating = self.context_menu.tick(context_menu_anim_dt);
        if self.context_menu.phase != context_menu_phase_before {
            crate::debug_log!(
                "context-menu: frame phase={:?}->{:?} dt={:.4} animating={} rect=({:.1},{:.1},{:.1},{:.1}) opacity={:.3}",
                context_menu_phase_before,
                self.context_menu.phase,
                context_menu_anim_dt,
                context_menu_animating,
                self.context_menu.pos_x(),
                self.context_menu.pos_y(),
                self.context_menu.width(),
                self.context_menu.height(),
                self.context_menu.content_opacity(),
            );
        }
        if context_menu_was_active && !self.context_menu.is_active() {
            // Animation finished closing: clear the Modal-lane content.
            self.clear_context_menu_presentation();
        }
        if context_menu_animating {
            self.relayout();
        }

        // Advance the per-tile position springs and re-push the
        // instance buffers if any are still sliding (reorder animation) or if
        // one or more icons arrived since the last rebuild.
        let springs_animating = self.step_tile_springs(anim_dt);
        if springs_animating || self.icon_instances_dirty {
            self.rebuild_icon_instances();
        }
        let folder_child_springs_animating = self.step_folder_child_springs(anim_dt);

        // Detect a page change (settled page differs from the last
        // tracked one) and arm the transient page indicator.
        let page = self.current_page() as i32;
        if page != self.last_page && !scroller_animating {
            self.last_page = page;
            self.control.on_page_change(now);
        }

        // Advance the bottom-control's animations + timers. Use the
        // real elapsed dt (not a fixed 1/60) so the caret blink and
        // morph speeds are correct even when redraws fire faster than
        // 60 Hz (e.g. on backdrop-frame arrivals).
        let control_dt = match self.last_redraw {
            Some(prev) => now.duration_since(prev).as_secs_f32().min(0.1),
            None => 1.0 / 60.0,
        };
        self.last_frame_dt_ms = control_dt * 1000.0;
        self.last_redraw = Some(now);
        let control_animating = self.control.tick(now, control_dt);
        let edit_control_animating = self.step_edit_control_width(control_dt);
        let settings_animating = self.step_settings_panel(control_dt);
        let settings_hover_animating = self.step_settings_category_hover(control_dt);
        let settings_selection_animating = self.step_settings_category_selection(control_dt);

        // Upload the control's capsule + overlays before the render.
        // This also measures query + preedit width for the IME cursor.
        self.profiler.begin_tick_body();
        let control_shape = self.render_bottom_control();
        self.refresh_interaction_glass();
        // Upload the corner gear capsule + glyph (if shown).
        self.render_gear(control_shape);
        // Upload the settings overlay panel (if open).
        self.render_settings_panel();
        self.render_folder_panel();
        // Upload the context-menu panel (if active). It owns the ContextMenu
        // glass lane, so we render it only when the folder panel is not showing.
        if self.context_menu.is_active() {
            self.render_context_menu();
        }
        // Upload the debug HUD (if enabled). Generated every frame so FPS and
        // the latest nonblocking automatic-darkness sample stay current.
        self.render_debug_overlay();

        // Sync the OS IME with the search field (on while focused,
        // parked at the caret) so Japanese / other IME input works.
        self.update_ime_state();

        // A transient text adapter (control/folder/settings/overlay) may have
        // rasterized brand-new glyphs and forced the glyph atlas to grow *this*
        // frame. Growth changes the UV denominators, so the retained Grid
        // label lane — built earlier with the pre-grow denominators — would
        // point at the wrong texels and render garbled this frame. The opening
        // check at the top of `tick_frame` only catches growth from the
        // *previous* frame; rebuild the retained Grid lane once more here so
        // no stale quads reach the GPU this frame. Text lanes with retained
        // caches are rebuilt in the same frame below — a fix that crosses a
        // frame boundary shows one garbled frame first (flicker).
        if self
            .text
            .as_mut()
            .is_some_and(|text| text.take_atlas_grew())
        {
            self.relayout();
            self.invalidate_text_quads_caches();
            // Dropping the caches alone would leave the pre-growth quads on
            // screen for one frame and snap to the rebuilt text on the next —
            // visible flicker. Re-run every text-bearing lane builder now, in
            // this same frame, so the model handed to prepare() already uses
            // post-growth UVs. The builders read current state and are
            // idempotent, so a second pass is safe.
            let control_shape = self.render_bottom_control();
            self.render_gear(control_shape);
            self.render_settings_panel();
            self.render_folder_panel();
            if self.context_menu.is_active() {
                self.render_context_menu();
            }
            self.render_debug_overlay();
        }

        // Submit one complete renderer-neutral frame model. Renderer-side
        // dirty tracking updates only lanes whose model data changed.
        let prepare_start = Instant::now();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.prepare(&self.render_model);
        }
        self.profiler.record_prepare(prepare_start.elapsed());

        // Render the frame (consumes the uploaded buffers).
        let qa_capture_path = self.qa_capture_path();
        let qa_enabled = self.qa_enabled();
        let render_start = Instant::now();
        if let Some(r) = self.renderer.as_mut() {
            if let Some(path) = qa_capture_path {
                r.qa_shot = Some(path);
            }
            // QA self-capture trigger: if LAUNCHPAD_QA_SHOT_FILE points
            // to a file whose contents name a path, the next rendered
            // frame is saved there as a PNG (see docs/EDIT_MODE_VISUAL_QA.md).
            // The harness writes the path, waits one frame, then reads
            // the PNG — letting CI / sandboxes capture arbitrary states
            // without foreground access.
            if r.qa_shot.is_none() {
                if let Some(trigger) = std::env::var_os("LAUNCHPAD_QA_SHOT_FILE") {
                    if let Ok(path_str) = std::fs::read_to_string(&trigger) {
                        let path_str = path_str.trim();
                        if !path_str.is_empty() {
                            r.qa_shot = Some(std::path::PathBuf::from(path_str));
                            // Clear the trigger so we only capture once per write.
                            let _ = std::fs::write(&trigger, "");
                        }
                    }
                }
            }
            r.frame_metrics.begin(now);
            r.render(&DrawArgs {
                scroll_x,
                viewport: vp,
                // Live video must keep updating during page drags. Only the
                // deterministic QA path intentionally freezes the backdrop.
                defer_backdrop_capture: qa_enabled,
                time: self.wiggle_phase,
                drag_active: if self.drag_item.is_some() || self.folders.child_drag.is_some() {
                    1.0
                } else {
                    0.0
                },
                drag_pos: (self.drag_x, self.drag_y),
                presentation: self.launch_presentation.shader_values(),
                presentation_motion: self.launch_presentation.motion_values(),
            });
        }
        self.profiler.record_render(render_start.elapsed());

        // Present the transparent endpoint before changing native visibility.
        // Launch/click-passthrough commands still use the immediate hide path.
        if self.visible && self.launch_presentation.is_hidden() {
            self.hide();
        }

        if !self.first_frame_rendered {
            self.first_frame_rendered = true;
            self.timer.mark(prefix::STARTUP, "first frame rendered");
        }
        if scroller_animating
            || auto_scroll_started
            || control_animating
            || edit_control_animating
            || settings_animating
            || settings_hover_animating
            || settings_selection_animating
            || folder_animating
            || context_menu_animating
            || hover_changed
            || springs_animating
            || folder_child_springs_animating
            || folder_child_page_started
            || folder_scroller_animating
            || launch_animating
            || self.editing
            || self.profile_scroll.is_some()
            || (!self.pending_icon_loads.is_empty() && self.visible)
            // Debug HUD drives a continuous redraw, but only while the
            // launcher is actually visible. Without `self.visible` here the
            // loop keeps rendering the hidden window at vsync rate after
            // hide(), which makes the whole machine sluggish and eventually
            // destabilizes the GPU driver (crash). Overlay settings stay
            // persisted so the HUD returns on the next summon.
            || ((self.settings.show_fps || self.settings.show_auto_darkness_value)
                && self.visible)
        {
            self.request_redraw();
        }

        self.profiler.end_frame();
        self.profiler.maybe_report();
    }
}
