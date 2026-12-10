//! `Renderer::prepare(&RenderModel)` — reflect renderer-neutral scene data
//! into persistent GPU resources.
//!
//! `prepare` is not a CPU renderer. It selects the render lanes described by
//! the model and converts their geometry into compact shader-facing values.
//! The Liquid Glass resource owner performs exact dirty checks and updates its
//! persistent storage buffers only when a shape actually changes.

use std::collections::HashMap;

use crate::liquid_glass::geometry::GlassShape;
use crate::ui_model::geometry::Rect;
use crate::ui_model::ids::UiId;
use crate::ui_model::render_model::{
    ControlKind, GlassBehavior, GlassLayer, GlassSurface, GlyphLane, GlyphView, IconSource,
    IconView, InkLane, InkView, RenderModel, TileView,
};

use super::controls::{
    ControlInstance, KIND_CARET, KIND_CHATGPT_LOGO, KIND_CHECK, KIND_CHEVRON, KIND_CLOSE, KIND_DOT,
    KIND_EYE_OFF, KIND_FOLDER, KIND_GEAR, KIND_INFO, KIND_MAGNIFIER, KIND_MINUS, KIND_PENCIL,
    KIND_PLUS, KIND_RESET_ICON, KIND_ROUND_RECT, KIND_SLIDER_KNOB, KIND_SLIDER_TRACK,
    KIND_STEAM_LOGO, KIND_TRASH,
};
use super::counters::Category;
use super::icon_pipeline::IconInstance;
use super::text_engine::GlyphQuad;
use super::tiles::TileInstance;
use super::Renderer;

/// Convert a renderer-neutral surface into the shader-facing rounded rect.
/// Layout already expresses the rect and radius in physical pixels.
fn shape_for(surface: &GlassSurface) -> GlassShape {
    let center = [surface.rect.center().x, surface.rect.center().y];
    let size = [surface.rect.width, surface.rect.height];
    let mut shape = match surface.behavior {
        GlassBehavior::Scrolling => GlassShape::rounded_rect(center, size, surface.radius),
        GlassBehavior::FixedFrame => GlassShape::fixed_rounded_rect(center, size, surface.radius),
        GlassBehavior::Control => GlassShape::control_rounded_rect(center, size, surface.radius),
        GlassBehavior::ClipOnly => GlassShape::clip_rounded_rect(center, size, surface.radius),
    };
    shape = shape
        .with_activation(surface.activation)
        .with_tint(surface.tint.map(|tint| [tint.r, tint.g, tint.b, tint.a]));
    // Pack the optional clip region into the per-shape clip fields.
    // Sentinels: clip_rect = [0,0,0,0] (width <= 0) and clip_radius = 0.0
    // mean "no clip" — the WGSL side checks clip_rect.z > 0.0.
    let (clip_rect, clip_radius_packed) = clip_to_packed(&surface.clip);
    shape = shape.with_clip(clip_rect, clip_radius_packed[0]);
    shape
}

fn wiggling_owner_map(tiles: &[TileView]) -> HashMap<&UiId, &TileView> {
    let mut map = HashMap::new();
    for tile in tiles {
        if tile.motion.flags & crate::ui_model::grid::TileAnim::FLAG_WIGGLE != 0 {
            map.entry(&tile.id).or_insert(tile);
        }
    }
    map
}

fn grid_overlay_shape(
    surface: &GlassSurface,
    wiggling_owners: &HashMap<&UiId, &TileView>,
) -> GlassShape {
    let center = [surface.rect.center().x, surface.rect.center().y];
    let size = [surface.rect.width, surface.rect.height];
    let animated_parent = wiggling_owners.get(&surface.id).copied();
    let mut shape = if let Some(tile) = animated_parent {
        if surface.behavior == GlassBehavior::Control {
            GlassShape::animated_control_rounded_rect(
                center,
                size,
                surface.radius,
                tile.motion.phase,
            )
        } else {
            GlassShape::animated_scrolling_rounded_rect(
                center,
                size,
                surface.radius,
                tile.motion.phase,
            )
        }
    } else {
        shape_for_geometry_only(surface)
    };
    shape = shape
        .with_activation(surface.activation)
        .with_tint(surface.tint.map(|tint| [tint.r, tint.g, tint.b, tint.a]));
    // Propagate the optional clip region so grid/drag overlays respect the
    // clip stack (e.g. Toggle thumb inside a scrollable settings panel).
    let (clip_rect, clip_radius_packed) = clip_to_packed(&surface.clip);
    shape = shape.with_clip(clip_rect, clip_radius_packed[0]);
    shape
}

/// Like `shape_for` but without clip packing (used as a base by callers that
/// apply clip themselves).
fn shape_for_geometry_only(surface: &GlassSurface) -> GlassShape {
    let center = [surface.rect.center().x, surface.rect.center().y];
    let size = [surface.rect.width, surface.rect.height];
    let shape = match surface.behavior {
        GlassBehavior::Scrolling => GlassShape::rounded_rect(center, size, surface.radius),
        GlassBehavior::FixedFrame => GlassShape::fixed_rounded_rect(center, size, surface.radius),
        GlassBehavior::Control => GlassShape::control_rounded_rect(center, size, surface.radius),
        GlassBehavior::ClipOnly => GlassShape::clip_rounded_rect(center, size, surface.radius),
    };
    shape
        .with_activation(surface.activation)
        .with_tint(surface.tint.map(|tint| [tint.r, tint.g, tint.b, tint.a]))
}

/// The current Liquid Glass modal pass accepts one surface. Select the
/// highest-z modal surface, using later model order as the same-z tie-breaker.
/// The classification comes from renderer-neutral model data rather than a
/// feature-specific `UiId` check inside the renderer.
fn highest_shape(surfaces: &[GlassSurface]) -> Option<GlassShape> {
    surfaces
        .iter()
        .enumerate()
        .max_by_key(|(index, surface)| (surface.z, *index))
        .map(|(_, surface)| shape_for(surface))
}

/// Select the owner of the shared modal shape buffer. Empty batches are
/// retained in the render model so lane ownership can be cleared, but only
/// one non-empty Settings/Modal batch may be uploaded to that buffer.
fn modal_surfaces_from_model(
    model: &RenderModel,
) -> &[crate::ui_model::render_model::GlassSurface] {
    model
        .glass
        .iter()
        .find(|batch| {
            matches!(batch.layer, GlassLayer::Modal | GlassLayer::Settings)
                && !batch.surfaces.is_empty()
        })
        .map(|batch| batch.surfaces.as_slice())
        .unwrap_or_default()
}

/// Select the content clip for the modal pass from the same owner surface
/// that is uploaded to the shared modal shape buffer.
fn modal_clip_from_model(model: &RenderModel) -> Option<(Rect, f32)> {
    modal_surfaces_from_model(model)
        .iter()
        .enumerate()
        .max_by_key(|(index, surface)| (surface.z, *index))
        .map(|(_, surface)| (surface.rect, surface.radius))
}

fn control_kind(kind: &ControlKind) -> f32 {
    match kind {
        ControlKind::Magnifier => KIND_MAGNIFIER,
        ControlKind::Dot => KIND_DOT,
        ControlKind::Caret => KIND_CARET,
        ControlKind::CloseButton => KIND_CLOSE,
        ControlKind::SettingsGear => KIND_GEAR,
        ControlKind::RowBackground | ControlKind::Toggle | ControlKind::Divider => KIND_ROUND_RECT,
        ControlKind::Checkmark => KIND_CHECK,
        ControlKind::Chevron => KIND_CHEVRON,
        ControlKind::SliderTrack => KIND_SLIDER_TRACK,
        ControlKind::SliderKnob => KIND_SLIDER_KNOB,
        ControlKind::ResetIcon => KIND_RESET_ICON,
        ControlKind::Pencil => KIND_PENCIL,
        ControlKind::EyeOff => KIND_EYE_OFF,
        ControlKind::FolderIcon => KIND_FOLDER,
        ControlKind::ChatGptLogo => KIND_CHATGPT_LOGO,
        ControlKind::SteamLogo => KIND_STEAM_LOGO,
        ControlKind::Trash => KIND_TRASH,
        ControlKind::Plus => KIND_PLUS,
        ControlKind::Minus => KIND_MINUS,
        ControlKind::Info => KIND_INFO,
        // These are container/semantic views rather than foreground ink.
        ControlKind::SearchPill
        | ControlKind::PageIndicator
        | ControlKind::SearchField
        | ControlKind::EditBadge => -1.0,
    }
}

fn ink_instance(view: &InkView) -> Option<ControlInstance> {
    let kind = control_kind(&view.kind);
    let clip = clip_to_packed(&view.clip);
    (kind >= 0.0).then_some(ControlInstance {
        center: [view.center.x, view.center.y],
        params: [view.extent, view.opacity, view.stroke, view.corner_radius],
        color: [view.color.r, view.color.g, view.color.b, view.color.a],
        kind: [kind, 0.0, 0.0, 0.0],
        clip_rect: clip.0,
        clip_radius: clip.1,
    })
}

/// Pack an optional ClipRegion into shader-facing (clip_rect, clip_radius) pairs.
/// Returns sentinel (width <= 0) for None.
fn clip_to_packed(clip: &Option<crate::ui_model::geometry::ClipRegion>) -> ([f32; 4], [f32; 4]) {
    match clip {
        Some(c) => (
            [c.rect.x, c.rect.y, c.rect.width, c.rect.height],
            [c.radius, 0.0, 0.0, 0.0],
        ),
        None => ([0.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 0.0]),
    }
}

fn glyph_quad(view: &GlyphView) -> GlyphQuad {
    let clip = clip_to_packed(&view.clip);
    GlyphQuad {
        x: view.rect.x,
        y: view.rect.y,
        w: view.rect.width,
        h: view.rect.height,
        u0: view.uv.u0,
        v0: view.uv.v0,
        u1: view.uv.u1,
        v1: view.uv.v1,
        color: [view.color.r, view.color.g, view.color.b, view.color.a],
        clip_rect: clip.0,
        clip_radius: view
            .presentation_pivot
            .map_or(clip.1, |pivot| [clip.1[0], pivot.x, pivot.y, 1.0]),
        motion: [0.0; 4],
    }
}

/// Labels and shadows keep stable owner IDs even while a dragged tile moves
/// to the end of its draw list. Only edit-mode labels follow that owner's
/// spring position and GPU motion; other text retains its previous geometry.
fn glyph_quad_with_owner(
    view: &GlyphView,
    wiggling_owners: &HashMap<&UiId, &TileView>,
) -> GlyphQuad {
    let mut quad = glyph_quad(view);
    if wiggling_owners.is_empty() {
        return quad;
    }
    let Some(home) = view.presentation_pivot else {
        return quad;
    };
    if let Some(owner) = wiggling_owners.get(&view.id).copied() {
        let center = owner.rect.center();
        quad.x += center.x - home.x;
        quad.y += center.y - home.y;
        quad.clip_radius[1..3].copy_from_slice(&[center.x, center.y]);
        quad.motion = owner.motion.shader_payload();
    }
    quad
}

fn tile_instance(view: &TileView, index: usize) -> TileInstance {
    TileInstance {
        x: view.rect.x,
        y: view.rect.y,
        size: view.rect.width,
        radius: view.radius,
        r: view.color.r,
        g: view.color.g,
        b: view.color.b,
        icon_index: if view.has_icon { index as f32 } else { -1.0 },
        extra: view.motion.shader_payload(),
    }
}

fn has_trailing_drag_tile(instances: &[TileInstance]) -> bool {
    instances.last().is_some_and(|instance| {
        instance.extra[3] as u32 & crate::ui_model::grid::TileAnim::FLAG_DRAG != 0
    })
}

fn icon_instance(view: &IconView) -> Option<IconInstance> {
    let IconSource::AtlasUv(uv) = view.source else {
        return None;
    };
    Some(IconInstance {
        x: view.rect.x,
        y: view.rect.y,
        size: view.rect.width,
        radius: view.rect.width * (19.0 / 84.0),
        u0: uv.u0,
        v0: uv.v0,
        u1: uv.u1,
        v1: uv.v1,
        extra: view.motion.shader_payload(),
        motion_pivot: view
            .motion_pivot
            .map_or([0.0; 4], |pivot| [pivot.x, pivot.y, 1.0, 0.0]),
    })
}

impl Renderer {
    /// Reflect one complete renderer-neutral frame model into persistent GPU
    /// resources. Exact lane comparisons skip unchanged uploads; packing into
    /// shader-facing structs remains an internal renderer responsibility.
    /// Compare only the model lanes composited below a completed-scene
    /// checkpoint. `for_menu` keeps the settings/modal lanes that render
    /// between the settings checkpoint and the context-menu checkpoint.
    #[cfg(test)]
    fn below_lanes_differ(a: &RenderModel, b: &RenderModel, for_menu: bool) -> bool {
        if a.tiles != b.tiles || a.icons != b.icons || a.text != b.text || a.controls != b.controls
        {
            return true;
        }
        if for_menu && (a.modal_tiles != b.modal_tiles || a.modal_icons != b.modal_icons) {
            return true;
        }
        let glass_keep = |layer: GlassLayer| match layer {
            GlassLayer::ContextMenu | GlassLayer::SettingsOverlay => false,
            GlassLayer::Settings | GlassLayer::Modal => for_menu,
            _ => true,
        };
        let ink_keep = |lane: InkLane| match lane {
            InkLane::ContextMenu => false,
            InkLane::Settings | InkLane::Modal => for_menu,
            _ => true,
        };
        let glyph_keep = |lane: GlyphLane| match lane {
            GlyphLane::ContextMenu | GlyphLane::Overlay => false,
            GlyphLane::Settings | GlyphLane::Modal => for_menu,
            _ => true,
        };
        if filtered_differs(
            a.glass.iter().filter(|batch| glass_keep(batch.layer)),
            b.glass.iter().filter(|batch| glass_keep(batch.layer)),
        ) {
            return true;
        }
        if filtered_differs(
            a.ink.iter().filter(|batch| ink_keep(batch.lane)),
            b.ink.iter().filter(|batch| ink_keep(batch.lane)),
        ) {
            return true;
        }
        filtered_differs(
            a.glyphs.iter().filter(|batch| glyph_keep(batch.lane)),
            b.glyphs.iter().filter(|batch| glyph_keep(batch.lane)),
        )
    }

    pub fn prepare(&mut self, model: &RenderModel) {
        self.counters.record_prepare();
        // Compare each lane once per frame instead of re-scanning the entire
        // model multiple times for epoch tracking and upload dirty checks.
        let grid_owners_changed = model.tiles != self.prepared_model.tiles;
        let icons_changed = model.icons != self.prepared_model.icons;
        let modal_owners_changed = model.modal_tiles != self.prepared_model.modal_tiles;
        let modal_icons_changed = model.modal_icons != self.prepared_model.modal_icons;
        let mut below_settings_changed = grid_owners_changed
            || icons_changed
            || model.text != self.prepared_model.text
            || model.controls != self.prepared_model.controls;
        let mut below_menu_changed =
            below_settings_changed || modal_owners_changed || modal_icons_changed;
        let modal_clip = modal_clip_from_model(model);
        self.modal_clip_rect = modal_clip.map(|(rect, _)| rect);
        self.modal_clip_radius = modal_clip.map_or(0.0, |(_, radius)| radius);
        // Context menu clip is computed independently so that, when both a
        // folder panel (Modal) and the menu (ContextMenu) are open, each
        // content pass scissored to its own glass surface rather than sharing
        // one rect (which could clip menu content to the folder bounds).
        let context_menu_batch = model
            .glass
            .iter()
            .find(|batch| batch.layer == GlassLayer::ContextMenu);
        let context_menu_top = context_menu_batch.and_then(|batch| {
            batch
                .surfaces
                .iter()
                .enumerate()
                .max_by_key(|(index, surface)| (surface.z, *index))
                .map(|(_, surface)| surface)
        });
        self.context_menu_clip_rect = context_menu_top.map(|surface| surface.rect);
        self.context_menu_clip_radius = context_menu_top.map_or(0.0, |surface| surface.radius);
        self.liquid_glass
            .set_context_menu_blur_radius(context_menu_top.and_then(|surface| surface.blur_radius));
        self.liquid_glass.set_context_menu_backdrop_replacement(
            context_menu_top.map_or(0.0, |surface| surface.backdrop_replacement),
        );
        let settings_panel = model
            .glass
            .iter()
            .find(|batch| batch.layer == GlassLayer::Settings);
        let settings_panel_top = settings_panel.and_then(|batch| {
            batch
                .surfaces
                .iter()
                .enumerate()
                .max_by_key(|(index, surface)| (surface.z, *index))
                .map(|(_, surface)| surface)
        });
        self.liquid_glass.set_settings_panel_blur_radius(
            settings_panel_top.and_then(|surface| surface.blur_radius),
        );
        self.liquid_glass.set_settings_panel_backdrop_replacement(
            settings_panel_top.map_or(0.0, |surface| surface.backdrop_replacement),
        );
        self.liquid_glass
            .set_settings_panel_completed_scene_enabled(
                settings_panel.is_some_and(|batch| !batch.surfaces.is_empty()),
            );

        let mut modal_glass_changed = false;
        let mut grid_wiggling_owners: Option<HashMap<&UiId, &TileView>> = None;
        if self.prepared_model.glass.len() != model.glass.len() {
            for old in &self.prepared_model.glass {
                if !model.glass.iter().any(|batch| batch.layer == old.layer) {
                    match old.layer {
                        GlassLayer::ContextMenu | GlassLayer::SettingsOverlay => {}
                        GlassLayer::Settings | GlassLayer::Modal => {
                            below_menu_changed = true;
                            modal_glass_changed = true;
                        }
                        _ => {
                            below_settings_changed = true;
                            below_menu_changed = true;
                        }
                    }
                }
            }
        }
        for batch in &model.glass {
            let batch_unchanged = self
                .prepared_model
                .glass
                .iter()
                .find(|old| old.layer == batch.layer)
                == Some(batch);
            if !batch_unchanged {
                match batch.layer {
                    GlassLayer::ContextMenu | GlassLayer::SettingsOverlay => {}
                    GlassLayer::Settings | GlassLayer::Modal => {
                        below_menu_changed = true;
                        modal_glass_changed = true;
                    }
                    _ => {
                        below_settings_changed = true;
                        below_menu_changed = true;
                    }
                }
            }
            let follows_grid_motion = matches!(
                batch.layer,
                GlassLayer::GridOverlay | GlassLayer::DragOverlay
            );
            if batch_unchanged && !(follows_grid_motion && grid_owners_changed) {
                self.counters.record_dirty_skip();
                continue;
            }
            match batch.layer {
                GlassLayer::GridOverlay => {
                    let tiles = model.tiles.as_deref().unwrap_or_default();
                    let owners =
                        grid_wiggling_owners.get_or_insert_with(|| wiggling_owner_map(tiles));
                    let shapes: Vec<_> = batch
                        .surfaces
                        .iter()
                        .map(|surface| grid_overlay_shape(surface, owners))
                        .collect();
                    self.liquid_glass
                        .set_grid_overlay_shapes(&self.device, &self.queue, &shapes);
                }
                GlassLayer::DragOverlay => {
                    let tiles = model.tiles.as_deref().unwrap_or_default();
                    let owners =
                        grid_wiggling_owners.get_or_insert_with(|| wiggling_owner_map(tiles));
                    let shapes: Vec<_> = batch
                        .surfaces
                        .iter()
                        .map(|surface| grid_overlay_shape(surface, owners))
                        .collect();
                    self.liquid_glass
                        .set_drag_overlay_shapes(&self.device, &self.queue, &shapes);
                }
                GlassLayer::BottomBar => {
                    let shapes: Vec<_> = batch.surfaces.iter().map(shape_for).collect();
                    self.liquid_glass
                        .set_bottom_bar_shapes(&self.device, &self.queue, &shapes);
                }
                GlassLayer::Overlay => {
                    let shapes: Vec<_> = batch.surfaces.iter().map(shape_for).collect();
                    self.liquid_glass
                        .set_overlay_shapes(&self.device, &self.queue, &shapes);
                }
                GlassLayer::SettingsOverlay => {
                    let shapes: Vec<_> = batch.surfaces.iter().map(shape_for).collect();
                    self.liquid_glass.set_settings_control_shapes(
                        &self.device,
                        &self.queue,
                        &shapes,
                    );
                }
                // Settings and Modal are resolved together below because
                // they share the same GPU shape buffer.
                GlassLayer::Modal | GlassLayer::Settings => {}
                GlassLayer::ContextMenu => {
                    let shapes: Vec<_> = batch.surfaces.iter().map(shape_for).collect();
                    self.liquid_glass
                        .set_context_menu_shapes(&self.device, &self.queue, &shapes);
                }
                GlassLayer::Base => {
                    let shapes: Vec<_> = batch.surfaces.iter().map(shape_for).collect();
                    self.liquid_glass
                        .set_base_shapes(&self.device, &self.queue, &shapes);
                    if let Some(frame) = batch
                        .surfaces
                        .iter()
                        .find(|surface| surface.behavior == GlassBehavior::FixedFrame)
                    {
                        let center = frame.rect.center();
                        self.frame_clip = (
                            center.x,
                            center.y,
                            frame.rect.width * 0.5,
                            frame.rect.height * 0.5,
                            frame.radius,
                        );
                    }
                    self.counters.record_full_scene_rebuild();
                }
            }
            self.prepared_model
                .set_glass_batch(batch.layer, batch.surfaces.clone());
        }
        if modal_glass_changed {
            let modal_shapes: Vec<_> = modal_surfaces_from_model(model)
                .iter()
                .map(shape_for)
                .collect();
            // Settings and folder panels share one GPU shape buffer for the
            // ordinary modal pass. Resolve its owner once here; uploading every
            // matching batch would let a later empty batch erase the active one.
            self.liquid_glass
                .set_modal_shapes(&self.device, &self.queue, &modal_shapes);
        }

        if grid_owners_changed {
            let tiles = model.tiles.as_deref().unwrap_or_default();
            let instances: Vec<_> = tiles
                .iter()
                .enumerate()
                .map(|(index, view)| tile_instance(view, index))
                .collect();
            self.top_level_dragged_tile_instance = has_trailing_drag_tile(&instances);
            set_instances(
                &self.device,
                &self.queue,
                &mut self.instance_buffer,
                &instances,
                &mut self.counters,
                Category::Tile,
            );
            self.badge_sources = super::badges::edit_badge_sources(&instances);
            self.prepare_edit_badges();
            self.prepared_model.tiles.clone_from(&model.tiles);
        } else {
            self.counters.record_dirty_skip();
        }
        if icons_changed {
            let icons = model.icons.as_deref().unwrap_or_default();
            let instances: Vec<_> = icons.iter().filter_map(icon_instance).collect();
            self.dragged_icon_instance_count = instances
                .iter()
                .rev()
                .take_while(|instance| (instance.extra[3] as u32 & 2) != 0)
                .count() as u32;
            set_instances(
                &self.device,
                &self.queue,
                &mut self.icon_instance_buffer,
                &instances,
                &mut self.counters,
                Category::Icon,
            );
            self.prepared_model.icons.clone_from(&model.icons);
        } else {
            self.counters.record_dirty_skip();
        }
        if modal_owners_changed {
            let views = model.modal_tiles.as_deref().unwrap_or_default();
            let instances: Vec<_> = views
                .iter()
                .enumerate()
                .map(|(index, view)| tile_instance(view, index))
                .collect();
            self.modal_dragged_tile_instance = has_trailing_drag_tile(&instances);
            self.prepare_modal_edit_badges(
                &instances,
                self.modal_clip_rect
                    .map(|rect| (rect, self.modal_clip_radius)),
            );
            set_instances(
                &self.device,
                &self.queue,
                &mut self.modal_tile_instance_buffer,
                &instances,
                &mut self.counters,
                Category::Tile,
            );
            self.prepared_model
                .modal_tiles
                .clone_from(&model.modal_tiles);
        }
        if modal_icons_changed {
            let instances: Vec<_> = model
                .modal_icons
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(icon_instance)
                .collect();
            self.modal_dragged_icon_instance = instances.last().is_some_and(|instance| {
                instance.extra[3] as u32 & crate::ui_model::grid::TileAnim::FLAG_DRAG != 0
            });
            set_instances(
                &self.device,
                &self.queue,
                &mut self.modal_icon_instance_buffer,
                &instances,
                &mut self.counters,
                Category::Icon,
            );
            self.prepared_model
                .modal_icons
                .clone_from(&model.modal_icons);
        }
        if model.context_menu_tiles != self.prepared_model.context_menu_tiles {
            let views = model.context_menu_tiles.as_deref().unwrap_or_default();
            let instances: Vec<_> = views
                .iter()
                .enumerate()
                .map(|(index, view)| tile_instance(view, index))
                .collect();
            set_instances(
                &self.device,
                &self.queue,
                &mut self.context_menu_tile_instance_buffer,
                &instances,
                &mut self.counters,
                Category::Tile,
            );
            self.prepared_model
                .context_menu_tiles
                .clone_from(&model.context_menu_tiles);
        }
        if model.context_menu_icons != self.prepared_model.context_menu_icons {
            let instances: Vec<_> = model
                .context_menu_icons
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(icon_instance)
                .collect();
            set_instances(
                &self.device,
                &self.queue,
                &mut self.context_menu_icon_instance_buffer,
                &instances,
                &mut self.counters,
                Category::Icon,
            );
            self.prepared_model
                .context_menu_icons
                .clone_from(&model.context_menu_icons);
        }

        if self.prepared_model.ink.len() != model.ink.len() {
            for old in &self.prepared_model.ink {
                if !model.ink.iter().any(|batch| batch.lane == old.lane) {
                    match old.lane {
                        InkLane::ContextMenu => {}
                        InkLane::Settings | InkLane::Modal => below_menu_changed = true,
                        _ => {
                            below_settings_changed = true;
                            below_menu_changed = true;
                        }
                    }
                }
            }
        }
        for batch in &model.ink {
            if self
                .prepared_model
                .ink
                .iter()
                .find(|old| old.lane == batch.lane)
                == Some(batch)
            {
                self.counters.record_dirty_skip();
                continue;
            }
            match batch.lane {
                InkLane::ContextMenu => {}
                InkLane::Settings | InkLane::Modal => below_menu_changed = true,
                _ => {
                    below_settings_changed = true;
                    below_menu_changed = true;
                }
            }
            let instances: Vec<_> = batch.views.iter().filter_map(ink_instance).collect();
            match batch.lane {
                InkLane::Backdrop => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.backdrop_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Control,
                ),
                InkLane::BottomControl => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.control_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Control,
                ),
                InkLane::Gear => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.gear_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Gear,
                ),
                InkLane::Settings => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.settings_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Settings,
                ),
                InkLane::EditBadge => {}
                InkLane::Modal => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.modal_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Settings,
                ),
                InkLane::ContextMenu => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.context_menu_instance_buffer,
                    &instances,
                    &mut self.counters,
                    Category::Settings,
                ),
            }
            self.prepared_model
                .set_ink_batch(batch.lane, batch.views.clone());
        }

        if self.prepared_model.glyphs.len() != model.glyphs.len() {
            for old in &self.prepared_model.glyphs {
                if !model.glyphs.iter().any(|batch| batch.lane == old.lane) {
                    match old.lane {
                        GlyphLane::ContextMenu | GlyphLane::Overlay => {}
                        GlyphLane::Settings | GlyphLane::Modal => below_menu_changed = true,
                        _ => {
                            below_settings_changed = true;
                            below_menu_changed = true;
                        }
                    }
                }
            }
        }
        let mut modal_wiggling_owners: Option<HashMap<&UiId, &TileView>> = None;
        let empty_owners: HashMap<&UiId, &TileView> = HashMap::new();
        for batch in &model.glyphs {
            let owners_changed = match batch.lane {
                GlyphLane::Grid => grid_owners_changed,
                GlyphLane::Modal => modal_owners_changed,
                _ => false,
            };
            let batch_unchanged = self
                .prepared_model
                .glyphs
                .iter()
                .find(|old| old.lane == batch.lane)
                == Some(batch);
            if !batch_unchanged {
                match batch.lane {
                    GlyphLane::ContextMenu | GlyphLane::Overlay => {}
                    GlyphLane::Settings | GlyphLane::Modal => below_menu_changed = true,
                    _ => {
                        below_settings_changed = true;
                        below_menu_changed = true;
                    }
                }
            }
            if !owners_changed && batch_unchanged {
                self.counters.record_dirty_skip();
                continue;
            }
            let wiggling_owners: &HashMap<&UiId, &TileView> = match batch.lane {
                GlyphLane::Grid => {
                    let tiles = model.tiles.as_deref().unwrap_or_default();
                    grid_wiggling_owners.get_or_insert_with(|| wiggling_owner_map(tiles))
                }
                GlyphLane::Modal => {
                    let tiles = model.modal_tiles.as_deref().unwrap_or_default();
                    modal_wiggling_owners.get_or_insert_with(|| wiggling_owner_map(tiles))
                }
                _ => &empty_owners,
            };
            let mut quads: Vec<_> = batch
                .views
                .iter()
                .map(|view| glyph_quad_with_owner(view, wiggling_owners))
                .collect();
            // Keep shadows before foreground glyphs within each group. The
            // trailing dragged label shares the existing icon overlay pass,
            // so folder-panel scissors cannot cut it off at an edge.
            let is_dragged = |quad: &GlyphQuad| {
                quad.motion[3] as u32 & crate::ui_model::grid::TileAnim::FLAG_DRAG != 0
            };
            let dragged_count = quads.iter().filter(|quad| is_dragged(quad)).count() as u32;
            if dragged_count > 0 {
                quads.sort_by_key(is_dragged);
            }
            match batch.lane {
                GlyphLane::Grid => self.dragged_text_instance_count = dragged_count,
                GlyphLane::Modal => self.modal_dragged_text_instance_count = dragged_count,
                _ => {}
            }
            match batch.lane {
                GlyphLane::Grid => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::TextLabel,
                ),
                GlyphLane::BottomControl => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.control_text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::ControlText,
                ),
                GlyphLane::Settings => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.settings_text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::SettingsText,
                ),
                GlyphLane::Modal => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.modal_text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::SettingsText,
                ),
                GlyphLane::ContextMenu => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.context_menu_text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::SettingsText,
                ),
                GlyphLane::Overlay => set_instances(
                    &self.device,
                    &self.queue,
                    &mut self.overlay_text_instance_buffer,
                    &quads,
                    &mut self.counters,
                    Category::ControlText,
                ),
            }
            self.prepared_model
                .set_glyph_batch(batch.lane, batch.views.clone());
        }
        if below_settings_changed {
            self.below_settings_epoch = self.below_settings_epoch.wrapping_add(1);
        }
        if below_menu_changed {
            self.below_menu_epoch = self.below_menu_epoch.wrapping_add(1);
        }
    }
}

fn set_instances<T: bytemuck::Pod>(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    buffer: &mut super::resources::InstanceBuffer<T>,
    instances: &[T],
    counters: &mut super::counters::BufferCounters,
    category: Category,
) {
    let outcome = buffer.set(device, queue, instances);
    if outcome.allocated {
        counters.record_growth(category);
    }
    if outcome.wrote {
        counters.record_write(category);
    }
}

#[cfg(test)]
fn filtered_differs<'a, T: PartialEq + 'a>(
    mut a: impl Iterator<Item = &'a T>,
    mut b: impl Iterator<Item = &'a T>,
) -> bool {
    loop {
        match (a.next(), b.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (None, None) => return false,
            _ => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_model::geometry::{Point, Rect, UvRect};
    use crate::ui_model::ids::UiId;
    use crate::ui_model::render_model::{Color, GlassMaterial, GlyphView, InkView};

    fn surface(id: &str, z: i16, cx: f32) -> GlassSurface {
        GlassSurface {
            id: UiId::launcher_item(id),
            rect: Rect::new(cx - 50.0, 20.0, 100.0, 80.0),
            radius: 18.0,
            material: GlassMaterial::Regular,
            behavior: GlassBehavior::Control,
            z,
            clip: None,
            activation: 0.0,
            blur_radius: None,
            backdrop_replacement: 0.0,
            tint: None,
        }
    }

    #[test]
    fn bottom_bar_changes_invalidate_both_completed_scene_caches() {
        let mut model = RenderModel::new();
        model.set_glass_batch(GlassLayer::BottomBar, vec![surface("capsule", 0, 100.0)]);
        let prepared = RenderModel::new();
        assert!(Renderer::below_lanes_differ(&model, &prepared, false));
        assert!(Renderer::below_lanes_differ(&model, &prepared, true));
        let mut moved = model.clone();
        moved.glass[0].surfaces[0].rect.x += 10.0;
        assert!(Renderer::below_lanes_differ(&moved, &model, false));
        assert!(Renderer::below_lanes_differ(&moved, &model, true));
    }

    #[test]
    fn modal_selection_uses_layer_not_feature_id() {
        let surfaces = [surface("arbitrary-modal", 10, 100.0)];
        let shape = highest_shape(&surfaces).expect("modal surface");
        assert_eq!(shape.center, [100.0, 60.0]);
    }

    #[test]
    fn non_modal_surfaces_are_not_submitted_to_modal_lane() {
        assert!(highest_shape(&[]).is_none());
    }

    #[test]
    fn settings_control_lane_stays_above_completed_scene_checkpoints() {
        let mut model = RenderModel::new();
        model.set_glass_batch(
            GlassLayer::SettingsOverlay,
            vec![surface("settings-toggle", 102, 640.0)],
        );
        let prepared = RenderModel::new();

        assert!(!Renderer::below_lanes_differ(&model, &prepared, false));
        assert!(!Renderer::below_lanes_differ(&model, &prepared, true));
    }

    #[test]
    fn empty_settings_batch_does_not_hide_folder_modal_clip() {
        let mut model = RenderModel::new();
        model.set_glass_batch(GlassLayer::Settings, Vec::new());
        let folder = surface("folder", 100, 320.0);
        model.set_glass_batch(GlassLayer::Modal, vec![folder.clone()]);

        assert_eq!(
            modal_clip_from_model(&model),
            Some((folder.rect, folder.radius))
        );
    }

    #[test]
    fn non_empty_settings_batch_owns_shared_modal_shapes_over_empty_modal() {
        let mut model = RenderModel::new();
        let settings = surface("settings", 90, 640.0);
        model.set_glass_batch(GlassLayer::Settings, vec![settings.clone()]);
        model.set_glass_batch(GlassLayer::Modal, Vec::new());

        assert_eq!(
            modal_surfaces_from_model(&model),
            std::slice::from_ref(&settings)
        );
        assert_eq!(
            modal_clip_from_model(&model),
            Some((settings.rect, settings.radius))
        );
    }

    #[test]
    fn highest_z_modal_wins() {
        let surfaces = [surface("low", 10, 100.0), surface("high", 20, 200.0)];
        assert_eq!(highest_shape(&surfaces).unwrap().center[0], 200.0);
    }

    #[test]
    fn later_same_z_modal_wins() {
        let surfaces = [surface("first", 10, 100.0), surface("later", 10, 200.0)];
        assert_eq!(highest_shape(&surfaces).unwrap().center[0], 200.0);
    }

    #[test]
    fn shape_mapping_preserves_subpixel_geometry_exactly() {
        let source = surface("subpixel", 10, 100.1);
        let shape = shape_for(&source);
        assert_eq!(shape.center[0], source.rect.center().x);
        assert_eq!(shape.center[1], source.rect.center().y);
        assert_eq!(shape.size, [source.rect.width, source.rect.height]);
        assert_eq!(shape.radius, source.radius);
    }

    #[test]
    fn shape_mapping_preserves_tint_override() {
        let mut source = surface("tinted", 10, 100.0);
        source.tint = Some(Color::rgba(1.0, 0.5, 0.25, 0.75));

        let shape = shape_for(&source);
        assert_eq!(shape.tint, [1.0, 0.5, 0.25, 0.75]);
    }

    #[test]
    fn dragged_folder_control_glass_keeps_the_tile_wiggle_phase() {
        let source = surface("folder", 22, 240.0);
        let tile = TileView {
            id: source.id.clone(),
            rect: Rect::new(10.0, 20.0, 84.0, 84.0),
            radius: 19.0,
            color: Color::rgba(0.0, 0.0, 0.0, 0.0),
            has_icon: false,
            motion: crate::ui_model::grid::TileAnim {
                phase: 1.75,
                lift: 24.0,
                scale: 1.15,
                flags: crate::ui_model::grid::TileAnim::FLAG_WIGGLE
                    | crate::ui_model::grid::TileAnim::FLAG_DRAG,
            },
            z: 0,
        };

        let tiles = [tile];
        let owners = wiggling_owner_map(&tiles);
        let shape = grid_overlay_shape(&source, &owners);
        assert_eq!(shape.shape_type, 6);
        assert_eq!(shape.motion, [240.0, 60.0, 1.75, 1.0]);
        assert_eq!(shape.tint, [0.0, 0.0, 0.0, -1.0]);
    }

    #[test]
    fn empty_model_clears_modal_lane() {
        assert!(highest_shape(&[]).is_none());
    }

    #[test]
    fn closed_folder_retains_scrolling_wiggle_geometry() {
        use crate::ui_model::grid::TileAnim;
        let mut source = surface("folder", 0, 240.0);
        source.behavior = GlassBehavior::Scrolling;
        let tile = TileView {
            id: source.id.clone(),
            rect: source.rect,
            radius: source.radius,
            color: Color::rgba(0.0, 0.0, 0.0, 0.0),
            has_icon: false,
            z: 0,
            motion: TileAnim {
                flags: TileAnim::FLAG_NO_FILL | TileAnim::FLAG_NO_BADGE | TileAnim::FLAG_WIGGLE,
                phase: 1.75,
                ..TileAnim::IDLE
            },
        };
        let tiles = [tile];
        let owners = wiggling_owner_map(&tiles);
        let shape = grid_overlay_shape(&source, &owners);
        assert!(shape.is_scrolling());
        assert_eq!(shape.shape_type, 5);
        assert_eq!(shape.motion[2], 1.75);
    }

    #[test]
    fn neutral_ink_is_packed_only_inside_renderer() {
        let view = InkView {
            id: UiId::bottom_control_close(),
            center: Point::new(12.25, 34.5),
            extent: 7.0,
            opacity: 0.8,
            scene_blur: 0.0,
            stroke: 1.4,
            corner_radius: 0.0,
            color: Color::rgba(1.0, 0.9, 0.8, 0.7),
            kind: ControlKind::CloseButton,
            z: 3,
            clip: None,
        };
        let packed = ink_instance(&view).unwrap();
        assert_eq!(packed.center, [12.25, 34.5]);
        assert_eq!(packed.params, [7.0, 0.8, 1.4, 0.0]);
        assert_eq!(packed.color, [1.0, 0.9, 0.8, 0.7]);
        assert_eq!(packed.kind[0], KIND_CLOSE);
    }

    #[test]
    fn neutral_glyph_preserves_geometry_uv_and_color() {
        let view = GlyphView {
            presentation_pivot: None,
            id: UiId::settings_panel(),
            rect: Rect::new(1.0, 2.0, 3.0, 4.0),
            uv: UvRect {
                u0: 0.1,
                v0: 0.2,
                u1: 0.3,
                v1: 0.4,
            },
            color: Color::rgba(0.5, 0.6, 0.7, 0.8),
            z: 2,
            clip: None,
        };
        let packed = glyph_quad(&view);
        assert_eq!(
            [packed.x, packed.y, packed.w, packed.h],
            [1.0, 2.0, 3.0, 4.0]
        );
        assert_eq!(
            [packed.u0, packed.v0, packed.u1, packed.v1],
            [0.1, 0.2, 0.3, 0.4]
        );
        assert_eq!(packed.color, [0.5, 0.6, 0.7, 0.8]);
        assert_eq!(packed.motion, [0.0; 4]);
    }

    #[test]
    fn label_and_shadow_keep_their_owner_through_reorder_drag_and_edit_exit() {
        use crate::ui_model::grid::TileAnim;
        for id in [
            UiId::launcher_item("app:label"),
            UiId::folder_child("folder", "label"),
        ] {
            let mut owner = TileView {
                id: id.clone(),
                rect: Rect::new(160.0, 110.0, 80.0, 80.0),
                radius: 18.0,
                color: Color::rgba(1.0, 1.0, 1.0, 1.0),
                has_icon: true,
                motion: TileAnim {
                    phase: 1.11,
                    lift: 12.0,
                    scale: 1.15,
                    flags: TileAnim::FLAG_WIGGLE | TileAnim::FLAG_DRAG,
                },
                z: 0,
            };
            let view = GlyphView {
                presentation_pivot: Some(crate::ui_model::geometry::Point::new(100.0, 60.0)),
                id,
                rect: Rect::new(85.0, 110.0, 12.0, 16.0),
                uv: UvRect {
                    u0: 0.1,
                    v0: 0.2,
                    u1: 0.3,
                    v1: 0.4,
                },
                color: Color::rgba(1.0, 1.0, 1.0, 1.0),
                z: 0,
                clip: None,
            };
            let mut unrelated = owner.clone();
            unrelated.id = UiId::launcher_item("other");
            unrelated.motion.phase = 5.0;
            let mut shadow = view.clone();
            shadow.rect.y += 2.0;
            shadow.color = Color::rgba(0.0, 0.0, 0.0, 0.4);
            for owners in [
                vec![owner.clone(), unrelated.clone()],
                vec![unrelated, owner.clone()],
            ] {
                let owner_map = wiggling_owner_map(&owners);
                let quad = glyph_quad_with_owner(&view, &owner_map);
                let shade = glyph_quad_with_owner(&shadow, &owner_map);
                assert_eq!([quad.x, quad.y], [185.0, 200.0]);
                assert_eq!(quad.clip_radius, [0.0, 200.0, 150.0, 1.0]);
                assert_eq!(quad.motion, owner.motion.shader_payload());
                assert_eq!(shade.motion, quad.motion);
                assert_eq!(shade.clip_radius, quad.clip_radius);
                assert_eq!(shade.y - quad.y, 2.0);
            }
            owner.motion = TileAnim::IDLE;
            let idle_owners = [owner];
            let idle_map = wiggling_owner_map(&idle_owners);
            let idle = glyph_quad_with_owner(&view, &idle_map);
            assert_eq!([idle.x, idle.y], [view.rect.x, view.rect.y]);
            assert_eq!(idle.motion, [0.0; 4]);
        }
    }

    #[test]
    fn top_level_drag_lane_requires_a_trailing_drag_tile() {
        let ordinary = TileInstance {
            x: 0.0,
            y: 0.0,
            size: 84.0,
            radius: 19.0,
            r: 0.2,
            g: 0.3,
            b: 0.4,
            icon_index: 0.0,
            extra: [0.0; 4],
        };
        let mut dragged = ordinary;
        dragged.extra[3] = crate::ui_model::grid::TileAnim::FLAG_DRAG as f32;

        assert!(!has_trailing_drag_tile(&[]));
        assert!(!has_trailing_drag_tile(&[ordinary]));
        assert!(has_trailing_drag_tile(&[ordinary, dragged]));
    }
}
